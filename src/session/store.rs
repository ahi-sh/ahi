//! Runtime integration tests for the durable session store (`ahi_durable::Store`).

use std::fs;

use serde_json::json;

use super::{
    active_messages, append_now, new_header, open_store, uuid, Kind, ReadSession, Role, Settings,
    Status, StoreError, StoredMessage, Summary, Turn, SESSION_BUDGET,
};
use crate::directories::Directories;

fn message(role: Role, text: &str) -> Kind {
    Kind::Message(StoredMessage {
        role,
        text: text.into(),
        tool: None,
        presentation: None,
    })
}

fn turn(run_id: &str, status: Status) -> Kind {
    Kind::Turn(Turn {
        run_id: run_id.into(),
        status,
        prompt_sha256: String::new(),
        result: json!({}),
    })
}

#[test]
fn a_session_is_a_tree_whose_active_path_skips_failed_branches() {
    let dir = crate::fixture_directory::create_unique_fixture_directory("session-store");
    let store = open_store(&Directories::single_root(dir.join("state")));
    let mut session = store
        .create(new_header("/w", "local", "m1", "off"))
        .unwrap();
    let first = append_now(
        &mut session,
        None,
        vec![
            message(Role::Operator, "q1"),
            message(Role::Assistant, "a1"),
            turn("r1", Status::Ok),
        ],
    )
    .unwrap()
    .last()
    .unwrap()
    .seq;
    assert_eq!(first, 3);
    append_now(
        &mut session,
        Some(3),
        vec![
            Kind::ModelChange {
                gateway: "local".into(),
                model: "m2".into(),
            },
            message(Role::Operator, "q2"),
            turn("r2", Status::Failed),
        ],
    )
    .unwrap();
    append_now(
        &mut session,
        Some(3),
        vec![
            Kind::ThinkingChange {
                level: "high".into(),
            },
            message(Role::Operator, "q3"),
            message(Role::Assistant, "a3"),
            turn("r3", Status::Ok),
        ],
    )
    .unwrap();
    let id = session.id().to_string();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(store.dir().join(format!("{id}.jsonl")))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    drop(session);
    let reopened = store.open(&id).unwrap();
    assert_eq!(reopened.entries().len(), 10);
    assert_eq!(reopened.tip(), Some(10));
    assert_eq!(reopened.active_parent(), Some(10));
    let texts: Vec<String> = active_messages(&reopened, None)
        .iter()
        .map(|m| m.text.clone())
        .collect();
    assert_eq!(
        texts,
        ["q1", "a1", "q3", "a3"],
        "the failed branch is skipped"
    );
    assert_eq!(
        reopened.settings(),
        Settings {
            gateway: "local".into(),
            model: "m2".into(),
            thinking: "high".into()
        },
        "settings follow every change in order, on whichever branch it was made"
    );
    assert_eq!(reopened.find_turn("r2").map(|e| e.seq), Some(6));
    assert_eq!(reopened.answer_of(10), Some("a3".into()));
    assert_eq!(
        reopened.answer_of(6),
        None,
        "no answer on the failed branch"
    );
    assert_eq!(reopened.entries_after(8).len(), 2);
    assert_eq!(reopened.entries_after(99).len(), 0);
    let summary = reopened.summary();
    assert_eq!((summary.entries, summary.turns), (10, 3));
    assert_eq!(summary.last_turn, Some(("r3".into(), Status::Ok)));
    assert_eq!(
        Summary::scan(&store.dir().join(format!("{id}.jsonl"))).unwrap(),
        summary,
        "the line scan agrees with the whole read"
    );
    assert!(summary.bytes > 0);
    assert!(!reopened.over_budget());

    // A torn last line is skipped, not an error; the lines before it hold.
    let path = store.dir().join(format!("{id}.jsonl"));
    let mut torn = fs::read_to_string(&path).unwrap();
    torn.push_str("{\"seq\":11,\"type\":\"mess");
    fs::write(&path, &torn).unwrap();
    assert_eq!(store.open(&id).unwrap().entries().len(), 10);
    // Holding the session cuts the torn line, so an append starts whole.
    let mut held = store.hold(&id).unwrap();
    assert!(matches!(store.hold(&id), Err(StoreError::Conflict(_))));
    append_now(&mut held, Some(10), vec![message(Role::Operator, "q4")]).unwrap();
    drop(held);
    let mended = store.open(&id).unwrap();
    assert_eq!(mended.entries().len(), 11);
    assert_eq!(mended.entries()[10].seq, 11);
    assert!(
        fs::read_to_string(&path)
            .unwrap()
            .lines()
            .all(|line| serde_json::from_str::<serde_json::Value>(line).is_ok()),
        "every line is whole"
    );
    // `store.open(&id)` returns a `ReadSession`, which cannot call `append_at` at compile time.
    let _read_only: ReadSession = store.open(&id).unwrap();
    // A whole bad line is corruption.
    let mut bad = fs::read_to_string(&path).unwrap();
    bad.push_str("{\"seq\":12}\n");
    fs::write(&path, bad).unwrap();
    assert!(matches!(store.open(&id), Err(StoreError::Corrupt(_))));

    assert!(matches!(
        store.open("../../etc/passwd"),
        Err(StoreError::NotFound(_))
    ));
    assert!(matches!(store.open(&uuid()), Err(StoreError::NotFound(_))));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn list_export_and_import_move_whole_files() {
    let dir = crate::fixture_directory::create_unique_fixture_directory("session-files");
    let store = open_store(&Directories::single_root(dir.join("state")));
    assert_eq!(
        store.list().unwrap(),
        (Vec::new(), Vec::new()),
        "no directory yet"
    );
    let mut a = store.create(new_header("/a", "g", "m", "off")).unwrap();
    append_now(
        &mut a,
        None,
        vec![message(Role::Operator, "q"), turn("r1", Status::Ok)],
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let b = store.create(new_header("/b", "g", "m", "off")).unwrap();
    fs::write(store.dir().join("notes.txt"), "ignored").unwrap();
    fs::write(store.dir().join("broken.jsonl"), "{}\n").unwrap();
    let (rows, skipped) = store.list().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].header.id, b.id(), "newest first");
    assert_eq!(rows[1].last_turn, Some(("r1".into(), Status::Ok)));
    assert_eq!(skipped.len(), 1);
    assert!(skipped[0].contains("broken.jsonl"));

    let out = dir.join("a.jsonl");
    store.export(a.id(), &out).unwrap();
    assert!(matches!(
        store.export(a.id(), &out),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(
        fs::read(&out).unwrap(),
        fs::read(store.dir().join(format!("{}.jsonl", a.id()))).unwrap()
    );

    // Import into another store: whole file, then an extended copy, then a fork.
    let other = open_store(&Directories::single_root(dir.join("other")));
    let (imported, added) = other.import(&out).unwrap();
    assert_eq!((imported.id(), added), (a.id(), 2));
    assert!(matches!(other.import(&out), Err(StoreError::Conflict(_))));
    drop(imported);
    let (again, added) = other.import(&out).unwrap();
    assert_eq!(added, 0, "nothing new");
    drop(again);
    append_now(
        &mut a,
        Some(2),
        vec![message(Role::Operator, "q2"), turn("r2", Status::Ok)],
    )
    .unwrap();
    let longer = dir.join("a2.jsonl");
    store.export(a.id(), &longer).unwrap();
    let (extended, added) = other.import(&longer).unwrap();
    assert_eq!((extended.entries().len(), added), (4, 2));
    drop(extended);
    let divergent = open_store(&Directories::single_root(dir.join("divergent")));
    let (mut forked, _) = divergent.import(&out).unwrap();
    append_now(
        &mut forked,
        Some(2),
        vec![message(Role::Operator, "elsewhere")],
    )
    .unwrap();
    let fork = dir.join("fork.jsonl");
    divergent.export(a.id(), &fork).unwrap();
    assert!(matches!(other.import(&fork), Err(StoreError::Conflict(_))));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_skill_load_round_trips_and_an_unknown_entry_keeps_its_place() {
    let dir = crate::fixture_directory::create_unique_fixture_directory("session-skill");
    let store = open_store(&Directories::single_root(dir.join("state")));
    let mut session = store.create(new_header("/w", "local", "m", "off")).unwrap();
    append_now(
        &mut session,
        None,
        vec![
            message(Role::Operator, "q1"),
            Kind::SkillLoad {
                name: "rust-review".into(),
                root: "repo".into(),
                file: None,
                sha256: "ab".repeat(32),
                bytes: 21,
            },
            Kind::SkillLoad {
                name: "rust-review".into(),
                root: "repo".into(),
                file: Some("checklist.md".into()),
                sha256: "cd".repeat(32),
                bytes: 9,
            },
            turn("r1", Status::Ok),
        ],
    )
    .unwrap();
    let id = session.id().to_string();
    let unknown = json!({"seq":5,"parent":4,"time":"t","type":"telemetry","watts":3});
    session
        .append_at(Some(4), "t".into(), vec![Kind::Unknown(unknown)])
        .unwrap();
    drop(session);
    let reopened = store.open(&id).unwrap();
    assert_eq!(reopened.entries().len(), 5);
    assert_eq!(
        reopened.entries()[1].kind,
        Kind::SkillLoad {
            name: "rust-review".into(),
            root: "repo".into(),
            file: None,
            sha256: "ab".repeat(32),
            bytes: 21,
        }
    );
    let Kind::Unknown(kept) = &reopened.entries()[4].kind else {
        panic!("the unknown entry is kept, not refused");
    };
    assert_eq!(kept["type"], "telemetry");
    assert_eq!(reopened.entries()[4].seq, 5);
    assert_eq!(
        reopened.entries()[4].to_json()["watts"],
        3,
        "written back whole"
    );
    assert_eq!(
        reopened.active_parent(),
        Some(4),
        "the turn is still the tip"
    );
    // It says nothing to the model, and the next turn hangs off it.
    assert_eq!(active_messages(&reopened, None).len(), 1);
    let mut held = store.hold(&id).unwrap();
    append_now(&mut held, Some(5), vec![message(Role::Operator, "q2")]).unwrap();
    assert_eq!(held.entries()[5].seq, 6);
    drop(held);
    let out = dir.join("out.jsonl");
    store.export(&id, &out).unwrap();
    assert!(fs::read_to_string(&out).unwrap().contains("\"watts\":3"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_session_at_its_budget_is_listed_but_takes_no_new_turn() {
    let dir = crate::fixture_directory::create_unique_fixture_directory("session-budget");
    let state = Directories::single_root(dir.join("state"));
    let store = open_store(&state);
    let mut session = store.create(new_header("/w", "local", "m", "off")).unwrap();
    // One message carrying the budget's worth of text.
    let filler = "x".repeat(SESSION_BUDGET as usize);
    append_now(
        &mut session,
        None,
        vec![message(Role::Operator, &filler), turn("r1", Status::Ok)],
    )
    .unwrap();
    assert!(session.over_budget());
    let id = session.id().to_string();
    drop(session);
    let (rows, skipped) = store.list().unwrap();
    assert!(skipped.is_empty(), "{skipped:?}");
    assert_eq!(rows[0].turns, 1);
    assert!(rows[0].bytes >= SESSION_BUDGET);
    let runtime = crate::agent::runtime::Runtime::open(&state);
    let err = runtime
        .execute(
            Some(&id),
            &crate::agent::backend::Selection {
                gateway: "local".into(),
                model: "m".into(),
            },
            crate::agent::runtime::TurnRequest {
                mode: Default::default(),
                reads: Vec::new(),
                task: None,
                profile: None,
                function: None,
                resolved: None,
                skills: Vec::new(),
                prompt: "more".into(),
                run_id: None,
                prompt_sha256: None,
                workdir: None,
                tools: None,
                timeout: None,
                thinking: None,
                unattended: true,
                origin: crate::agent::Origin::Exec,
                client: "test".into(),
            },
        )
        .err()
        .expect("session budget reached");
    assert_eq!(err.kind, "limit");
    assert!(
        err.message.contains("start a new session"),
        "{}",
        err.message
    );
    fs::remove_dir_all(dir).unwrap();
}
