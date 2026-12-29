//! Standalone `ahi-ip` CLI backed by the pure `ahi-ip` crate.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use ahi_ip::{
    emit_target, generate_lockfile, resolve_manifest, starter_manifest, verify_lockfile,
    EmitOptions, EmitTarget, IpLockfile, ResolveOptions, LOCKFILE_NAME, MANIFEST_NAME,
};
use clap::{Args, Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "ahi-ip",
    version,
    about = "Manage Verilog/SystemVerilog IP cores (ahi.ip.toml, ahi.ip.lock, filelists, TCL).",
    arg_required_else_help = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Create a starter `ahi.ip.toml` manifest in the target directory.
    Init(InitArgs),
    /// Validate manifest, DAG, SystemVerilog global namespace, and optional lockfile.
    Check(CheckArgs),
    /// Print the resolved core dependency DAG and compilation file order.
    Tree(TreeArgs),
    /// Generate or update `ahi.ip.lock` with SHA-256 digests for all resolved files.
    Lock(LockArgs),
    /// Emit a deterministic build filelist, synthesis TCL script, or `compile_ip.json`.
    Emit(EmitArgs),
}

#[derive(Args)]
pub struct InitArgs {
    /// Directory in which to create `ahi.ip.toml` (defaults to `.`).
    #[arg(long, default_value = ".", value_name = "DIR")]
    pub path: PathBuf,
    /// Core package name (defaults to directory name).
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
    /// Optional top-level SystemVerilog module name.
    #[arg(long, value_name = "MODULE")]
    pub top: Option<String>,
    /// Overwrite an existing `ahi.ip.toml`.
    #[arg(long)]
    pub force: bool,
}

#[derive(Args)]
pub struct CheckArgs {
    /// Path to `ahi.ip.toml` or its directory.
    #[arg(long, default_value = MANIFEST_NAME, value_name = "PATH")]
    pub manifest: PathBuf,
    /// Enable one or more manifest features.
    #[arg(long = "feature", value_name = "NAME")]
    pub features: Vec<String>,
    /// Require `ahi.ip.lock` to exist and match every resolved file's SHA-256.
    #[arg(long)]
    pub locked: bool,
    /// Print machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args)]
pub struct TreeArgs {
    /// Path to `ahi.ip.toml` or its directory.
    #[arg(long, default_value = MANIFEST_NAME, value_name = "PATH")]
    pub manifest: PathBuf,
    /// Enable one or more manifest features.
    #[arg(long = "feature", value_name = "NAME")]
    pub features: Vec<String>,
    /// Include `sim_only` sources in the resolved file list.
    #[arg(long)]
    pub sim: bool,
    /// Include `formal` sources in the resolved file list.
    #[arg(long)]
    pub formal: bool,
    /// Print machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args)]
pub struct LockArgs {
    /// Path to `ahi.ip.toml` or its directory.
    #[arg(long, default_value = MANIFEST_NAME, value_name = "PATH")]
    pub manifest: PathBuf,
    /// Enable one or more manifest features.
    #[arg(long = "feature", value_name = "NAME")]
    pub features: Vec<String>,
    /// Output lockfile path (defaults to sibling `ahi.ip.lock`).
    #[arg(long, short = 'o', value_name = "FILE")]
    pub output: Option<PathBuf>,
}

#[derive(Args)]
pub struct EmitArgs {
    /// Target format: verilator-f, icarus-f, yosys-ys, vivado-tcl, quartus-tcl, compile-ip-json.
    #[arg(long, short = 't', value_name = "TARGET")]
    pub target: String,
    /// Path to `ahi.ip.toml` or its directory.
    #[arg(long, default_value = MANIFEST_NAME, value_name = "PATH")]
    pub manifest: PathBuf,
    /// Enable one or more manifest features.
    #[arg(long = "feature", value_name = "NAME")]
    pub features: Vec<String>,
    /// Include `sim_only` sources (excluded from synthesis targets automatically).
    #[arg(long)]
    pub sim: bool,
    /// Include `formal` sources (excluded from synthesis targets automatically).
    #[arg(long)]
    pub formal: bool,
    /// Emit absolute canonical paths instead of root-relative paths.
    #[arg(long)]
    pub absolute: bool,
    /// Write emitted output to a file instead of stdout.
    #[arg(long, short = 'o', value_name = "FILE")]
    pub output: Option<PathBuf>,
}

pub fn run_cli() -> ExitCode {
    let cli = Cli::parse();
    dispatch(&cli.command)
}

pub fn dispatch(command: &Command) -> ExitCode {
    match run(command) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}

fn run(command: &Command) -> Result<ExitCode, String> {
    match command {
        Command::Init(args) => run_init(args),
        Command::Check(args) => run_check(args),
        Command::Tree(args) => run_tree(args),
        Command::Lock(args) => run_lock(args),
        Command::Emit(args) => run_emit(args),
    }
}

fn run_init(args: &InitArgs) -> Result<ExitCode, String> {
    let target_file = args.path.join(MANIFEST_NAME);
    if target_file.exists() && !args.force {
        return Err(format!(
            "`{}` already exists (pass --force to overwrite)",
            target_file.display()
        ));
    }
    let inferred_name = args
        .path
        .canonicalize()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "my_core".to_owned())
        .to_ascii_lowercase()
        .replace(
            |c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "_",
        );
    let name = args.name.as_deref().unwrap_or(&inferred_name);
    let content = starter_manifest(name, args.top.as_deref());
    if let Some(parent) = target_file.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("cannot create directory: {e}"))?;
    }
    fs::write(&target_file, content).map_err(|e| format!("cannot write manifest: {e}"))?;
    println!("created {}", target_file.display());
    Ok(ExitCode::SUCCESS)
}

fn run_check(args: &CheckArgs) -> Result<ExitCode, String> {
    let graph = resolve_manifest(
        &args.manifest,
        &ResolveOptions {
            features: args.features.clone(),
            include_sim: false,
            include_formal: false,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?;
    let report = graph.check_report();

    let lock_path = graph.root_dir.join(LOCKFILE_NAME);
    let lock_report = if lock_path.is_file() {
        let lock = IpLockfile::load(&lock_path).map_err(|e| e.to_string())?;
        Some(verify_lockfile(&graph, &lock))
    } else if args.locked {
        return Err(format!(
            "--locked specified but `{}` does not exist; run `ahi-ip lock` first",
            lock_path.display()
        ));
    } else {
        None
    };

    let all_ok = report.ok && lock_report.as_ref().is_none_or(|l| l.ok);
    if args.json {
        let payload = serde_json::json!({
            "ok": all_ok,
            "check": report,
            "lockfile": lock_report,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).expect("serializing JSON")
        );
    } else {
        println!(
            "ahi-ip check: core={} cores={} files={} units={}",
            report.root_core, report.core_count, report.source_file_count, report.unit_count
        );
        for c in &report.collisions {
            eprintln!(
                "collision: {} `{}` defined in `{}` ({}:{}) and `{}` ({}:{})",
                c.kind.as_str(),
                c.name,
                c.first_core,
                c.first_file,
                c.first_line,
                c.second_core,
                c.second_file,
                c.second_line
            );
        }
        for w in &report.warnings {
            eprintln!("warning: {w}");
        }
        if let Some(lr) = &lock_report {
            if lr.ok {
                println!(
                    "lockfile ok: verified {} cores, {} files",
                    lr.verified_cores, lr.verified_files
                );
            } else {
                for d in &lr.drifts {
                    eprintln!(
                        "lockfile drift: core `{}`{}: {}",
                        d.core,
                        d.file
                            .as_deref()
                            .map(|f| format!(" ({f})"))
                            .unwrap_or_default(),
                        d.reason
                    );
                }
            }
        }
    }
    Ok(if all_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

fn run_tree(args: &TreeArgs) -> Result<ExitCode, String> {
    let graph = resolve_manifest(
        &args.manifest,
        &ResolveOptions {
            features: args.features.clone(),
            include_sim: args.sim,
            include_formal: args.formal,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&graph).expect("serializing JSON")
        );
        return Ok(ExitCode::SUCCESS);
    }
    println!(
        "{} (top: {})",
        graph.root_core,
        graph.top_module.as_deref().unwrap_or("<unspecified>")
    );
    for core in &graph.cores {
        let deps = if core.dependencies.is_empty() {
            String::new()
        } else {
            format!(" -> [{}]", core.dependencies.join(", "))
        };
        println!(
            "  - {} {} ({}, {} files){deps}",
            core.name,
            core.version,
            core.standard,
            core.files.len()
        );
    }
    println!("compilation order ({} files):", graph.ordered_sources.len());
    for (idx, f) in graph.ordered_sources.iter().enumerate() {
        println!(
            "  {:>3}. [{:?}] {} ({})",
            idx + 1,
            f.role,
            f.display_path,
            f.core
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn run_lock(args: &LockArgs) -> Result<ExitCode, String> {
    let graph = resolve_manifest(
        &args.manifest,
        &ResolveOptions {
            features: args.features.clone(),
            include_sim: false,
            include_formal: false,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?;
    let lock = generate_lockfile(&graph);
    let rendered = lock.to_toml_string().map_err(|e| e.to_string())?;
    let out_path = args
        .output
        .clone()
        .unwrap_or_else(|| graph.root_dir.join(LOCKFILE_NAME));
    write_file_checked(&out_path, &rendered)?;
    println!("wrote {} ({} cores)", out_path.display(), lock.cores.len());
    Ok(ExitCode::SUCCESS)
}

fn run_emit(args: &EmitArgs) -> Result<ExitCode, String> {
    let target = EmitTarget::parse(&args.target).ok_or_else(|| {
        format!(
            "unknown emit target `{}` (expected: verilator-f, icarus-f, yosys-ys, vivado-tcl, quartus-tcl, compile-ip-json)",
            args.target
        )
    })?;
    let graph = resolve_manifest(
        &args.manifest,
        &ResolveOptions {
            features: args.features.clone(),
            include_sim: args.sim,
            include_formal: args.formal,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?;
    let emitted = emit_target(
        &graph,
        target,
        &EmitOptions {
            target: Some(target),
            absolute_paths: args.absolute,
            fail_on_collisions: true,
        },
    )
    .map_err(|e| e.to_string())?;
    if let Some(out_path) = &args.output {
        write_file_checked(out_path, &emitted.content)?;
        eprintln!(
            "emitted {} ({} sources, {} constraints) -> {}",
            emitted.target.as_str(),
            emitted.file_count,
            emitted.constraint_count,
            out_path.display()
        );
    } else {
        print!("{}", emitted.content);
    }
    Ok(ExitCode::SUCCESS)
}

fn write_file_checked(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("cannot create directory: {e}"))?;
        }
    }
    fs::write(path, content).map_err(|e| format!("cannot write `{}`: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_init_lock_check_and_emit_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let code = run_init(&InitArgs {
            path: dir.path().to_path_buf(),
            name: Some("rf_core".into()),
            top: Some("rf_top".into()),
            force: false,
        })
        .unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        let manifest = dir.path().join(MANIFEST_NAME);
        assert!(manifest.is_file());

        fs::create_dir_all(dir.path().join("rtl")).unwrap();
        fs::write(
            dir.path().join("rtl/rf_top.sv"),
            "module rf_top(input logic clk); endmodule\n",
        )
        .unwrap();
        fs::write(
            &manifest,
            "[package]\nname = \"rf_core\"\nversion = \"0.1.0\"\ntop = \"rf_top\"\n[sources]\nrtl = [\"rtl/rf_top.sv\"]\n",
        )
        .unwrap();

        let lock_code = run_lock(&LockArgs {
            manifest: manifest.clone(),
            features: vec![],
            output: None,
        })
        .unwrap();
        assert_eq!(lock_code, ExitCode::SUCCESS);
        assert!(dir.path().join(LOCKFILE_NAME).is_file());

        let check_code = run_check(&CheckArgs {
            manifest: manifest.clone(),
            features: vec![],
            locked: true,
            json: true,
        })
        .unwrap();
        assert_eq!(check_code, ExitCode::SUCCESS);

        let emitted_f = dir.path().join("build/rf.f");
        let emit_code = run_emit(&EmitArgs {
            target: "verilator-f".into(),
            manifest: manifest.clone(),
            features: vec![],
            sim: false,
            formal: false,
            absolute: false,
            output: Some(emitted_f.clone()),
        })
        .unwrap();
        assert_eq!(emit_code, ExitCode::SUCCESS);
        assert!(fs::read_to_string(emitted_f)
            .unwrap()
            .contains("rtl/rf_top.sv"));
    }
}
