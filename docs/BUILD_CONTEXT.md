# Inspect a selected build

`inspect_build_context` reads evidence from the directory granted by the active mode. Set `path` to the inspection directory. Source paths, configurations and captures are relative to it. The result records the executing machine, inspection directory and checkout revision at inspection time. The tool reads up to 16 MiB per capture and returns up to 64 KiB. It reads a detached, loose, or packed Git reference only when the inspection directory contains the required metadata. A subdirectory or linked worktree can report a null revision. Supply a scoped `revision_file` captured with `git rev-parse --verify HEAD` to include that separately identified revision.

Build evidence belongs to a particular invocation. Collect it with the normal build command under an existing command grant. The inspection itself starts no compiler, build script or shell. An old capture can describe an earlier checkout. For service-backed chat the service machine supplies the workspace and evidence. To inspect another machine, select its existing ahi connector and its own checkout directory. The same tool call then reports the service machine's hostname and paths. A compilation target such as `arm-none-eabi` identifies the compiler's output architecture.

## C and C++

Select a translation unit in `compile_commands.json`. If two entries build the same source, select the exact object output or the zero-based database index. The response preserves the compiler argument array and separates the quote, ordinary and system include search classes. It can report paths mentioned by the compiler without opening those paths outside the granted directory.

```json
{"language":"c","source":"src/main.c","config":"compile_commands.json","select":"obj/device/main.o","header":"platform.h","dependency_file":"obj/device/main.d","include_trace_file":"obj/device/main.includes"}
```

Generate the dependency file with `-MMD -MF obj/device/main.d` and capture the compiler's `-H` output from the same invocation. The tool checks that the dependency rule names the selected source and output. Dependency matches include transitive headers. `resolved_direct_header` requires a direct include in the trace and a matching dependency. The scoped candidate uses explicit search paths and the include spelling in the source. Missing generated headers, implicit compiler search directories and conditional directives can change that candidate. Prefer compilation databases with an `arguments` array to preserve argument boundaries on every platform. [Clang compilation database](https://clang.llvm.org/docs/JSONCompilationDatabase.html)

## Python

For a standalone script or `python -m` invocation, capture the runtime that actually starts the code. A project manifest is optional. The selected script can record the following observation after importing the module under investigation.

```python
import json
import os
import sys

import device

print(json.dumps({
    "argv": sys.orig_argv, "source": sys.argv[0],
    "executable": sys.executable, "version": sys.version,
    "cwd": os.getcwd(), "prefix": sys.prefix, "base_prefix": sys.base_prefix,
    "search_path": sys.path, "modules": {"device": device.__file__},
}))
```

Save the observation as `runtime.json` and inspect `{"language":"python","source":"scripts/task.py","select":"device","config":"runtime.json"}`. Python places the script directory at the start of a typical direct script invocation. An ordinary `-m` invocation starts with the working directory. The captured search path preserves interpreter flags and environment changes. The tool rejects a capture from another working directory, supplied source or supplied argument array. [Python module search path](https://docs.python.org/3/library/sys_path_init.html)

## Rust

Build the selected package and target with `--message-format=json` and save stdout. Use the same toolchain to capture `rustc -vV`. Capture Cargo verbose stderr with `-vv` and pass it as `compiler_trace_file`. A fresh compiler invocation supplies the actual target or establishes that the compiler used its host default. A cached build can lack a compiler invocation. For example, supply `{"language":"rust","select":"controller","config":"artifacts.jsonl","tool_version_file":"rust.version","argv":["cargo","build","--bin","controller","--target","thumbv7em-none-eabi","--features","device","--message-format=json"]}`. Each matching compiler artifact records its package, source path, kind, profile, effective features and outputs. Use `source` to resolve an ambiguous name. The compiler host and explicit compilation target appear separately. Cargo configuration can select an implicit target absent from the argument array. [Cargo build messages](https://doc.rust-lang.org/cargo/reference/external-tools.html)

## HDL

Use an ordered Icarus Verilog or Verilator invocation, or a Yosys script selected with `-s` or `-p`. For example, `{"language":"systemverilog","argv":["iverilog","-g2012","-s","system","-Psystem.WIDTH=32","-f","files.f"],"tool_version_file":"iverilog.version"}` reports the top, ordered source list, include directories, definitions and parameter overrides. Settings carry an argument position or a file and line. Unknown settings and dynamic file-list expressions appear under `unresolved`. Run elaboration or simulation separately to confirm the final parameter. [Icarus command files](https://steveicarus.github.io/iverilog/usage/command_files.html)

Run the local acceptance fixture with `cargo test --locked --all-features --test exec verify_build_context_against_selected_toolchains -- --ignored`. It uses Clang, uv, Cargo, Icarus Verilog, Verilator and Yosys in a disposable workspace and serves the model responses over loopback.

## Select an SSH target for one command

The operator defines connection details in `ssh-targets.json` in ahi's configuration directory, alongside `models.json`. In a service-backed chat, this file and the SSH client belong to the machine running the turn. Each name identifies one login and checkout. Use a POSIX-compatible login shell. Configure the SSH identity and known host key through the executing account's OpenSSH configuration. The client uses batch authentication and strict host key checking. Omit the port to use 22.

```json
{
  "firmware": {
    "host": "build.example.org",
    "user": "builder",
    "port": 22,
    "directory": "/srv/checkouts/controller"
  }
}
```

In Policy mode, an `ahi.tools.yaml` rule grants an argument prefix on one saved target. A named custom mode can declare the same selector. Scope the rule to the build commands and working directories the project needs. The built-in modes do not declare named SSH targets.

```yaml
version: 1
rules:
  - id: firmware-test
    action: command
    match:
      ssh_target: firmware
      argv: [make, test]
    effect: approve
```

The model can now send one call to `run_command`.

```json
{"target":"firmware","argv":["make","test"]}
```

An optional `path` selects a subdirectory of the saved checkout. The policy checks the target, relative directory, and argument tokens before starting OpenSSH. The target list in the schema includes only configured names permitted by the active policy. A local command rule grants local execution. An SSH rule grants execution on its named target. Session approvals also record the connection details, so changing the saved endpoint requires a fresh approval for a rule with `ask: true`.

The client preserves argument boundaries, including empty strings and paths containing spaces or apostrophes. A successful connection returns the program's output and exit status. OpenSSH uses exit code 255 for connection or authentication failure. A timeout or cancellation terminates the local SSH client. A remote child that detaches can survive disconnection. The starting directory and argv policy govern the invocation. The remote account's permissions govern subsequent access.

To inspect compiler evidence on that host, install the same ahi version there and authorize the prefix `[ahi, tools, inspect-build-context]` in a separate SSH rule. Pass the usual inspection query as one argument. The remote process reports its observed hostname, working directory, checkout revision and compiler evidence.

```json
{"target":"firmware","argv":["ahi","tools","inspect-build-context","{\"language\":\"c\",\"source\":\"src/main.c\",\"select\":\"obj/device/main.o\",\"header\":\"platform.h\",\"dependency_file\":\"obj/device/main.d\",\"include_trace_file\":\"obj/device/main.includes\"}"]}
```

## Read build and test diagnostics

Request structured output for one authorized local command by adding `diagnostics` to its arguments.

```json
{"argv":["make","test"],"diagnostics":{}}
```

The report includes the executing host, working directory, requested command and exit status. A printed compiler command can be recorded as a possible source of a diagnostic. A failing test after a successful compile remains attributed to the requested build command when the output lacks evidence of the failing subprocess.

A failure can include a compiler code and related spans, a traceback, a test name, a linker symbol, or a simulation time and instance path. Paths in diagnostics are reported as the producing command supplied them. Interpret relative paths under the reported `cwd`. For unfamiliar output, inspect the exit status and failure excerpt. Each run builds a fresh report. Correct the failure and rerun the same approved argument vector in the same directory to verify recovery.

The default capture retains the beginning and end of each abbreviated stream. For complete logs, set `AHI_COMMAND_DIAGNOSTIC_LOGS=1` on the ahi process running the turn before starting the command. `raw_output` gives the paths of owner-only stdout and stderr files in that host's ahi cache. Raw files retain original bytes, including credentials printed by the program. Masking applies to structured diagnostics and command records. Session history can contain the original tool request. Supply credentials through the command environment or the build host’s credential store.

### Run the same check over SSH

Add a saved SSH target to the same `run_command` call. The top-level `target` selects an endpoint. The optional `diagnostics.target` records the build target or HDL top.

```json
{"target":"firmware","path":"board","argv":["make","test"],"diagnostics":{"target":"controller"}}
```

The SSH target needs a POSIX host with `/usr/bin/python3`. The adapter starts the approved argv and reports its actual hostname, working directory and child exit status. A remote build can exit 255. A failed SSH connection has no confirmed build status. The model sees the remote program's diagnostics. Full raw logs, when enabled, reside on the SSH client host. On an interruption, ahi reports the remote status as unconfirmed. If any child output arrived, opt-in capture retains those partial streams and identifies them as incomplete.

To make local source locations available, add a `source_mapping` to the saved target in `ssh-targets.json`. Set its local directory to the absolute workspace root and list up to 32 source paths relative to the checkout. The adapter compares regular files up to 2 MiB using SHA-256.

```json
{"local_directory":"/work/controller","files":["board/src/main.c","board/src/io.c"]}
```

The result offers a `verified_local_path` only for a listed regular file whose SHA-256 digest matches on the remote host immediately before and after the command and in the local checkout at inspection time. Missing files, changed contents and unverified paths keep their original remote locations.
