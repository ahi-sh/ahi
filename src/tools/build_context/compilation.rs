use super::{option, Evidence, Path, Query, Value};
use crate::tools::compilation_database::{find_entry, input_path};
use serde_json::json;

pub(super) fn inspect(
    evidence: &Evidence<'_>,
    query: &Query,
    version: Option<&str>,
) -> Result<Value, &'static str> {
    let database = query.config.as_deref().unwrap_or("compile_commands.json");
    let source = query
        .source
        .as_deref()
        .ok_or("select a translation unit using source")?;
    let unit = find_entry(
        evidence.workspace,
        evidence.scope,
        database,
        source,
        query.select.as_deref(),
        query.entry,
    )?;
    let mut includes = Vec::new();
    let mut defines = Vec::new();
    let mut target = option(&unit.argv, "--target")
        .or_else(|| option(&unit.argv, "-target"))
        .map(str::to_owned);
    let mut standard = option(&unit.argv, "-std").map(str::to_owned);
    let executable = |token: &str| {
        Path::new(token)
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
    };
    let compiler = unit.argv.iter().find(|arg| {
        !matches!(
            executable(arg).as_str(),
            "ccache" | "sccache" | "distcc" | "icecc"
        )
    });
    let msvc = compiler.is_some_and(|arg| matches!(executable(arg).as_str(), "cl" | "clang-cl"));
    let mut tokens = unit.argv.iter().skip(1);
    while let Some(arg) = tokens.next() {
        for flag in [
            "-iquote",
            "-isystem",
            "-idirafter",
            "-I",
            "-D",
            "-U",
            "/I",
            "/D",
            "/U",
        ] {
            if flag.starts_with('/') && !msvc {
                continue;
            }
            let Some(tail) = arg.strip_prefix(flag) else {
                continue;
            };
            let value = if tail.is_empty() {
                tokens
                    .next()
                    .ok_or("missing operand in compilation command")?
                    .as_str()
            } else {
                tail
            };
            match flag {
                "-D" | "/D" => defines.push(value.to_string()),
                "-U" | "/U" => {
                    defines.retain(|d| d.split('=').next() != Some(value));
                }
                _ => includes.push((
                    flag.to_string(),
                    input_path(&unit.directory, Path::new(value)),
                )),
            }
            break;
        }
        if let Some(value) = arg.strip_prefix("/std:") {
            standard = Some(value.to_string())
        }
        if let Some(value) = arg.strip_prefix("/clang:--target=") {
            target = Some(value.to_string())
        }
    }
    includes.sort_by_key(|(kind, _)| match kind.as_str() {
        "-iquote" => 0,
        "-I" | "/I" => 1,
        "-isystem" => 2,
        _ => 3,
    });
    let compiler_default =
        version.and_then(|text| text.lines().find_map(|line| line.strip_prefix("Target: ")));
    let target_source = if target.is_some() {
        Some("compile command")
    } else if compiler_default.is_some() {
        Some("compiler version capture")
    } else {
        None
    };
    let target = target.as_deref().or(compiler_default);
    let mut answer = json!({"compile_database":database,"entry":unit.entry,"working_directory":unit.directory,"source":unit.source,"compiler":compiler,"invocation_program":unit.argv[0],"compile_argv":unit.argv,"output":unit.output,"target":target,"target_evidence":target_source,"standard":standard,"defines":defines,"ordered_explicit_includes":includes});
    if let Some(header) = query.header.as_deref() {
        let contents = evidence.read(source)?;
        let mut quoted = None;
        for line in contents.lines() {
            let Some(include) = line
                .trim_start()
                .strip_prefix('#')
                .and_then(|s| s.trim_start().strip_prefix("include"))
            else {
                continue;
            };
            let operand = include.trim_start();
            let is_quote = operand.starts_with('"');
            let Some(spelling) = operand
                .strip_prefix('"')
                .and_then(|v| v.split('"').next())
                .or_else(|| operand.strip_prefix('<').and_then(|v| v.split('>').next()))
            else {
                continue;
            };
            if spelling == header {
                quoted = Some(is_quote);
                break;
            }
        }
        let mut directories = Vec::new();
        if quoted == Some(true) {
            directories.push(unit.source.parent().ok_or("source has no parent")?);
        }
        directories.extend(
            includes
                .iter()
                .filter(|(flag, _)| flag != "-iquote" || quoted == Some(true))
                .map(|(_, p)| p.as_path()),
        );
        // Stop at the first uninspectable directory: a later match cannot establish compiler precedence.
        let mut candidate = None;
        if quoted.is_some() {
            for directory in directories {
                let header_path = directory.join(header);
                let Ok(operand) = evidence.operand(&header_path) else {
                    break;
                };
                if evidence.workspace.open_read(&operand).is_ok() {
                    candidate = Some(header_path);
                    break;
                }
            }
        }
        answer["scoped_header_candidate"] = json!(candidate);
        if let Some(depfile) = query.dependency_file.as_deref() {
            let contents = evidence
                .read(depfile)?
                .replace("\\\r\n", " ")
                .replace("\\\n", " ");
            let rule = contents
                .lines()
                .next()
                .ok_or("empty compiler dependency file")?;
            let separator = rule
                .match_indices(':')
                .find(|(i, _)| rule[i + 1..].starts_with(char::is_whitespace))
                .map(|(i, _)| i)
                .ok_or("expected a make dependency rule")?;
            let targets = shlex::split(&rule[..separator]).ok_or("invalid dependency targets")?;
            let deps = shlex::split(&rule[separator + 1..]).ok_or("invalid dependency paths")?;
            let resolved: Vec<_> = deps
                .iter()
                .map(|p| input_path(&unit.directory, Path::new(p)))
                .collect();
            if !resolved.contains(&unit.source)
                || unit.output.as_ref().is_some_and(|output| {
                    !targets
                        .iter()
                        .any(|p| input_path(&unit.directory, Path::new(p)) == *output)
                })
            {
                return Err(
                    "dependency file does not match the selected translation unit and output",
                );
            }
            let matches: Vec<_> = resolved.iter().filter(|p| p.ends_with(header)).collect();
            answer["dependency_matches"] = json!(matches);
            answer["matching_compiled_header"] = json!(match matches.as_slice() {
                [only] => Some(*only),
                _ => None,
            });
            answer["dependency_scope"]=json!("Translation unit dependencies include transitive headers. Use a compiler include trace to establish the direct include edge.");
            answer["dependency_evidence"] = json!(depfile);
            if let Some(trace) = &query.include_trace_file {
                let direct: std::collections::BTreeSet<_> = evidence
                    .read(trace)?
                    .lines()
                    .filter_map(|line| line.strip_prefix(". "))
                    .map(|name| input_path(&unit.directory, Path::new(name)))
                    .filter(|path| path.ends_with(header) && resolved.contains(path))
                    .collect();
                answer["resolved_direct_header"] = json!(if direct.len() == 1 {
                    direct.first()
                } else {
                    None
                });
                answer["direct_include_evidence"] = json!(trace);
            }
        } else {
            answer["missing_evidence"]=json!("Supply the selected compiler's dependency file to confirm its header resolution, including implicit system paths and other preprocessor options.");
        }
    }
    Ok(answer)
}
