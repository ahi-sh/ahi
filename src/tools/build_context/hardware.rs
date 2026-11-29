use super::{Evidence, Path, Query, Value};
use serde::Serialize;
use serde_json::json;

#[derive(Default, Serialize)]
struct Configuration {
    top_modules: Vec<Value>,
    sources: Vec<Value>,
    include_directories: Vec<Value>,
    defines: Vec<Value>,
    parameter_overrides: Vec<Value>,
    unresolved: Vec<Value>,
}

fn setting(value: &str, origin: &str) -> Value {
    json!({"value":value,"from":origin})
}

fn collect(config: &mut Configuration, value: &str, origin: &str) {
    let entry = setting(value, origin);
    if value.contains('$') {
        config.unresolved.push(entry);
        return;
    }
    for (flag, destination) in [
        ("+incdir+", &mut config.include_directories),
        ("+define+", &mut config.defines),
        ("+parameter+", &mut config.parameter_overrides),
    ] {
        if let Some(values) = value.strip_prefix(flag) {
            destination.extend(values.split('+').map(|v| setting(v, origin)));
            return;
        }
    }
    if value.starts_with(['-', '+']) {
        config.unresolved.push(entry)
    } else {
        config.sources.push(entry)
    }
}

fn arguments(
    evidence: &Evidence<'_>,
    config: &mut Configuration,
    argv: &[String],
    tool: &str,
) -> Result<(), &'static str> {
    let mut args: std::collections::VecDeque<_> = argv
        .iter()
        .enumerate()
        .map(|(i, arg)| (arg.to_owned(), format!("argv[{}]", i + 1), 0usize))
        .collect();
    let mut captured_bytes = 0;
    let comments = regex::Regex::new(r"(?s)/\*.*?\*/").expect("static HDL comment pattern");
    while let Some((arg, origin, depth)) = args.pop_front() {
        if arg == "-f" || (arg == "-c" && tool == "iverilog") {
            if depth >= 16 {
                return Err("HDL file lists nested too deeply");
            }
            let filename = args.pop_front().ok_or("missing HDL command file")?.0;
            let contents = evidence.read(&filename)?;
            captured_bytes += contents.len();
            if captured_bytes > 16 * 1024 * 1024 {
                return Err("combined HDL files exceed 16 MiB");
            }
            let contents = comments.replace_all(&contents, |c: &regex::Captures<'_>| {
                "\n".repeat(c[0].bytes().filter(|&b| b == b'\n').count())
            });
            let mut tokens = Vec::new();
            for (line, text) in contents.lines().enumerate() {
                let text = text.split_once("//").map_or(text, |(code, _)| code).trim();
                if text.is_empty() || text.starts_with('#') {
                    continue;
                }
                let location = format!("{filename}:{}", line + 1);
                let values = if tool == "iverilog" && !text.starts_with('-') {
                    vec![text.to_string()]
                } else {
                    shlex::split(text).ok_or("invalid quoted HDL file list")?
                };
                tokens.extend(
                    values
                        .into_iter()
                        .map(|token| (token, location.clone(), depth + 1)),
                );
                if tokens.len() + args.len() > 8192 {
                    return Err("too many entries in HDL configuration");
                }
            }
            for token in tokens.into_iter().rev() {
                args.push_front(token);
            }
            continue;
        }
        if matches!(arg.as_str(), "-o" | "--Mdir" | "-t") {
            args.pop_front().ok_or("missing HDL option operand")?;
            continue;
        }
        if arg == "-s" || arg == "--top-module" || arg == "--top" {
            config.top_modules.push(setting(
                &args.pop_front().ok_or("missing top module")?.0,
                &origin,
            ));
            continue;
        }
        let option = ["-P", "-G", "-D", "-I"]
            .iter()
            .find_map(|prefix| arg.strip_prefix(prefix).map(|value| (*prefix, value)));
        if let Some((flag, value)) = option {
            let value = if value.is_empty() {
                args.pop_front().ok_or("missing HDL option operand")?.0
            } else {
                value.to_string()
            };
            let destination = match flag {
                "-D" => &mut config.defines,
                "-I" => &mut config.include_directories,
                _ => &mut config.parameter_overrides,
            };
            destination.push(setting(&value, &origin));
        } else if !arg.starts_with("-g") {
            collect(config, &arg, &origin);
        }
    }
    Ok(())
}

fn yosys(config: &mut Configuration, commands: &str, origin: &str) -> Result<(), &'static str> {
    for (line, text) in commands.lines().enumerate() {
        let location = format!("{origin}:{}", line + 1);
        for command in text
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with('#'))
        {
            let tokens = shlex::split(command).ok_or("invalid quoted Yosys command")?;
            match tokens.first().map(String::as_str) {
                Some("read_verilog") => {
                    for value in &tokens[1..] {
                        if let Some(dir) = value.strip_prefix("-I") {
                            config.include_directories.push(setting(dir, &location));
                        } else if let Some(name) = value.strip_prefix("-D") {
                            config.defines.push(setting(name, &location));
                        } else if value != "-sv" {
                            collect(config, value, &location);
                        }
                    }
                }
                Some(command)
                    if command == "hierarchy"
                        || command == "synth"
                        || command.starts_with("synth_") =>
                {
                    for pair in tokens.windows(2).filter(|p| p[0] == "-top") {
                        config.top_modules.push(setting(&pair[1], &location));
                    }
                }
                Some("chparam") if tokens.len() == 5 && tokens[1] == "-set" => {
                    config.parameter_overrides.push(setting(
                        &format!("{}.{}={}", tokens[4], tokens[2], tokens[3]),
                        &location,
                    ))
                }
                _ => config.unresolved.push(setting(command, &location)),
            }
        }
        if config.sources.len()
            + config.unresolved.len()
            + config.top_modules.len()
            + config.parameter_overrides.len()
            > 4096
        {
            return Err("too many Yosys project settings");
        }
    }
    Ok(())
}

pub(super) fn inspect(evidence: &Evidence<'_>, query: &Query) -> Result<Value, &'static str> {
    let Some((program, argv)) = query.argv.split_first() else {
        return Err("select the HDL tool invocation using argv");
    };
    let tool = Path::new(program)
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or("invalid HDL tool name")?;
    let mut config = Configuration::default();
    match tool {
        "iverilog" | "verilator" => arguments(evidence, &mut config, argv, tool)?,
        "yosys" => {
            let mut tokens=argv.iter();
            while let Some(arg)=tokens.next() {
                match arg.as_str() {
                    "-p" => yosys(&mut config,tokens.next().ok_or("missing Yosys command")?,"argv")?,
                    "-s" => {
                        let script=tokens.next().ok_or("missing Yosys script")?;
                        yosys(&mut config,&evidence.read(script)?,script)?;
                    }
                    "-Q" | "-q" => {}
                    _ => config.unresolved.push(setting(arg,"argv")),
                }
            }
        }
        _ => return Err("HDL configuration unavailable for this tool; supported invocations are iverilog, verilator and yosys"),
    }
    Ok(json!({"tool":program,"working_directory":evidence.directory,"configuration":config}))
}
