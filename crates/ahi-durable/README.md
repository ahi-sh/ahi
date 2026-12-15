# ahi-durable

The store owns one JSONL file per session. It provides a read-only snapshot and an exclusive writer. It contains no policy, model client, terminal or session service. A stored request or approval never authorizes a tool.

## Recording a turn

1. Open the session by ID with `Store::hold`, or create a new one with `Store::create`. Keep the returned `HeldSession` until the owner stops work. A reader can use `Store::open` without taking the writer lock.
2. Check `submission(run_id)`, `pending_submission()` and `find_turn(run_id)`. Compare the saved prompt digest and settings before reusing any outcome. A pending request after writer loss requires inspection. Do not dispatch it again.
3. Use `submit_at` for the operator message and its `Submission`. The store verifies the prompt digest, run ID and active branch. It rejects a competing submission.
4. Use `append_at` for the ordered entries in each subsequent transaction. A caller can record a detached child task without moving the conversation cursor. The last assistant message and its `Turn` belong in the same append. Settlement must match the active run, prompt digest and branch. The turn carries the exact result returned by the caller.
5. Use `sync_data` before releasing dependent work. Transactions containing only text checkpoints may defer synchronization. After a write or sync failure, stop execution and reopen under a new writer lock. A failed write may have reached storage.

A recorded generation uses `Kind::ProviderAttempt { run_id, attempt }`. Append it on the current branch before provider dispatch. Its parent identifies the preceding input revision. The store accepts consecutive numbers starting at 1 for each active submission. A committed attempt indicates that the request could have been sent. It cannot establish receipt or billing. Do not include the attempt as a message in model history.

The lower-level entry API can also represent historical transcripts that predate submission metadata. It cannot reconstruct missing identities. Use `submit_at` for all new runtime admissions.

## Recovery format

Schema 2 retains a session header followed by flat entries. A transaction spans one or more consecutive entries. Each carries the same `_previous` and `_revision` values. These are the preceding committed sequence and the last sequence in the group. The operator line also carries `_submission`. The reader accepts a group only at its final sequence. For example, if entries 6 and 7 close a turn after revision 5, a file ending at entry 6 still exposes revision 5.

Every line ends in `_sha256`. The digest covers the preceding line's binary digest and the exact JSON bytes before the comma introducing the checksum. The initial digest is 32 zero bytes. This detects accidental changes and broken ordering. It cannot authenticate a file or detect removal of a whole suffix of transactions. Reformatting JSON invalidates the chain.

The reader finds newlines in bytes before decoding. It ignores a torn final line and any incomplete group containing it. Only a lock holder can truncate the incomplete tail. A bad complete line, checksum mismatch or unsupported schema stops recovery. Transactions are bounded to 128 MiB. The 64 MiB admission budget lets an active turn finish.

The writer uses an advisory file lock on Unix and verifies the file identity after acquisition and before writing. Windows uses [file sharing flags](https://doc.rust-lang.org/std/os/windows/fs/trait.OpenOptionsExt.html#tymethod.share_mode) to deny competing write opens. Other targets refuse writes. Creation and export use a private staged file and a no-overwrite hard link. Import and conversion lock the replacement before renaming it over the old file. Storage must support these operations. Directory synchronization is performed on Unix. Read-only views can observe a complete group before the writer receives sync confirmation. Only the writer can acknowledge durable completion.

Schema 1 files remain readable. The first append saves the original under `v1/` before conversion. Export copies only the complete prefix. Import rejects diverging histories. Keep archives private and preserve the new history after work resumes.

## Tool evidence

`ToolRecord` and `Ledger` describe effects separately from model content and human-facing `ToolPresentation`. Details over 512 KiB become an explicit omission marker. `unresolved_calls()` identifies a proposal by its entry sequence and ordinal. A command start updates that proposal. A missing result cannot establish whether the operation ran. No file format makes an external effect atomic with its result.

## Verification

```sh
cargo test --locked -p ahi-durable
cargo test --locked -p ahi --test mbt --test session --test exec
```

The workspace also includes offline process interruption and terminal recovery checks in the verify-live-harness skill.
