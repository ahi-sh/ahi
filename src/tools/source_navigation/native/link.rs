use crate::tools::compilation_database::input_path;
use std::path::{Path, PathBuf};

pub(super) struct Link {
    pub(super) output: PathBuf,
    pub(super) inputs: Vec<PathBuf>,
    pub(super) entry: Option<String>,
}

fn entry_operand(arg: &str) -> Option<&str> {
    arg.strip_prefix("-Wl,-e,")
        .or_else(|| arg.strip_prefix("-Wl,--entry,"))
        .or_else(|| arg.strip_prefix("-Wl,--entry="))
        .or_else(|| arg.strip_prefix("--entry="))
}

pub(super) fn link_command(argv: &[String], cwd: &Path) -> Result<Link, &'static str> {
    let tool = argv
        .first()
        .and_then(|tool| Path::new(tool).file_name())
        .and_then(|tool| tool.to_str())
        .ok_or("No linker invocation supplied")?;
    let tool = tool.strip_suffix(".exe").unwrap_or(tool);
    let named =
        |name: &str| tool == name || tool.strip_suffix(name).is_some_and(|p| p.ends_with('-'));
    let linker = ["ld", "ld.lld", "lld"].into_iter().any(named);
    if !linker
        && !["clang", "clang++", "gcc", "g++", "cc", "c++"]
            .into_iter()
            .any(named)
    {
        return Err("Selected invocation is not a recognized compiler or linker");
    }
    let mut output = None;
    let mut inputs = Vec::new();
    let mut entry = None;
    let mut args = argv[1..].iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let name = match arg {
            "-c" | "-S" | "-E" | "-shared" | "-r" => {
                return Err("Object or shared-library selection does not establish an executable; supply the final link argv");
            }
            "-o" => {
                if output.is_some() {
                    return Err("Multiple link output operands");
                }
                let path = args.next().ok_or("missing link output")?;
                output = Some(input_path(cwd, Path::new(path)));
                continue;
            }
            "-e" | "--entry" => args.next().ok_or("missing entry name")?,
            "-I" | "-D" | "-U" | "-iquote" | "-isystem" | "-idirafter" | "-target" | "--target"
            | "-x" | "-MF" | "-MT" | "-MQ" => {
                args.next().ok_or("missing compiler argument")?;
                continue;
            }
            _ => {
                if let Some(name) = entry_operand(arg) {
                    name
                } else {
                    if arg.starts_with("-Wl,")
                        || arg.starts_with('@')
                        || arg.starts_with("-T")
                        || arg == "-Xlinker"
                    {
                        return Err("Linker script, response file, or linker option requires additional entry evidence");
                    }
                    if arg.starts_with('-') {
                        let supported_prefix =
                            ["-D", "-U", "-I", "-std=", "-O", "-g", "--target=", "-W"]
                                .iter()
                                .any(|prefix| arg.starts_with(prefix));
                        if !supported_prefix
                            && !matches!(
                                arg,
                                "-nostdlib"
                                    | "-nostartfiles"
                                    | "-ffreestanding"
                                    | "-MMD"
                                    | "-MP"
                                    | "-MD"
                            )
                        {
                            return Err("Unsupported executable link option");
                        }
                    } else {
                        inputs.push(input_path(cwd, Path::new(arg)));
                    }
                    continue;
                }
            }
        };
        if name.is_empty() || name.contains(',') || entry.replace(name.to_owned()).is_some() {
            return Err("Invalid or ambiguous linker entry symbol");
        }
    }
    if entry.is_none()
        && (linker
            || argv.iter().any(|arg| {
                matches!(
                    arg.as_str(),
                    "-nostdlib" | "-nostartfiles" | "-ffreestanding"
                )
            }))
    {
        return Err("Freestanding or raw linker invocation requires an explicit entry symbol");
    }
    Ok(Link {
        output: output.ok_or("Executable trace requires an explicit -o output")?,
        inputs,
        entry,
    })
}

pub(super) fn frontend_argv(argv: &[String]) -> Result<Vec<String>, &'static str> {
    let mut flags = Vec::new();
    let mut args = argv.iter();
    while let Some(arg) = args.next() {
        if matches!(arg.as_str(), "-e" | "--entry") {
            args.next().ok_or("missing linker entry")?;
            continue;
        }
        if entry_operand(arg).is_some() || matches!(arg.as_str(), "-nostartfiles" | "-nostdlib") {
            continue;
        }
        flags.push(arg.clone());
    }
    Ok(flags)
}
