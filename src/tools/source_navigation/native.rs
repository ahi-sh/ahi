use super::{evidence_path, OutlineDeclaration, OutlineReport, Query, SourceLanguage, Workspace};
use crate::tools::compilation_database::{
    input_path, linked_objects, scoped_path, select_record, CompilationUnit,
};
use crate::tools::native_symbols::with_ast;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

mod link;
mod outline;
use link::{frontend_argv, link_command};

fn analyzer_for<'a>(
    workspace: &'a Workspace,
    scope: &'a str,
    query: &Query,
    cancel: &'a AtomicBool,
) -> Result<(Analyzer<'a>, &'a str), &'static str> {
    let directory = workspace.resolve(scope)?;
    let language = if query.language == SourceLanguage::Cpp {
        "c++"
    } else {
        "c"
    };
    Ok((
        Analyzer {
            workspace,
            scope,
            cancel,
            directory,
            language,
        },
        language,
    ))
}

pub(super) fn outline_file(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
    cancel: &AtomicBool,
) -> Result<OutlineReport, &'static str> {
    let (analyzer, _) = analyzer_for(workspace, scope, query, cancel)?;
    let config = query.config.as_deref().unwrap_or("compile_commands.json");
    let source = query
        .source
        .as_deref()
        .ok_or("C/C++ outline requires source")?;
    let unit = if query.config.is_some() {
        select_record(
            workspace,
            scope,
            config,
            Some(source),
            query.select.as_deref(),
            query.entry,
        )?
    } else {
        analyzer.source_unit(
            &analyzer.directory,
            Path::new(source),
            vec!["clang".into(), "-c".into(), source.into()],
        )?
    };
    let reported_source = analyzer.name(&unit)?;
    let (declarations, _) = analyzer.parse(unit, None)?;
    Ok(OutlineReport {
        path: evidence_path(scope, &reported_source),
        declarations,
        offset: None,
        next_offset: None,
        available_symbols: Vec::new(),
    })
}

pub(super) fn trace_entry(
    workspace: &Workspace,
    scope: &str,
    query: &Query,
    cancel: &AtomicBool,
) -> Result<Value, &'static str> {
    let (analyzer, _) = analyzer_for(workspace, scope, query, cancel)?;
    let config = query.config.as_deref().unwrap_or("compile_commands.json");
    analyzer.entry(config, query)
}

struct Analyzer<'a> {
    workspace: &'a Workspace,
    scope: &'a str,
    cancel: &'a AtomicBool,
    directory: PathBuf,
    language: &'a str,
}

impl Analyzer<'_> {
    fn name(&self, unit: &CompilationUnit) -> Result<String, &'static str> {
        Ok(unit
            .source
            .strip_prefix(&self.directory)
            .map_err(|_| "source lies outside selected scope")?
            .to_str()
            .ok_or("invalid source path")?
            .replace(std::path::MAIN_SEPARATOR, "/"))
    }

    fn source_unit(
        &self,
        cwd: &Path,
        source: &Path,
        argv: Vec<String>,
    ) -> Result<CompilationUnit, &'static str> {
        Ok(CompilationUnit {
            directory: cwd.to_owned(),
            source: scoped_path(self.workspace, &self.directory, &cwd.join(source))?,
            argv,
            entry: 0,
            output: None,
        })
    }

    fn parse(
        &self,
        mut unit: CompilationUnit,
        symbol: Option<&str>,
    ) -> Result<(Vec<OutlineDeclaration>, Vec<Value>), &'static str> {
        unit.argv = frontend_argv(&unit.argv)?;
        let source = self.name(&unit)?;
        let reported = evidence_path(self.scope, &source);
        let language = if symbol.is_some() {
            match Path::new(&source).extension().and_then(|s| s.to_str()) {
                Some("c") => "c",
                Some("C" | "cpp" | "cc" | "cxx" | "c++") => "c++",
                _ => self.language,
            }
        } else {
            self.language
        };
        with_ast(
            self.workspace,
            self.scope,
            &unit,
            language,
            self.cancel,
            |tree, files, stage| {
                let text = std::fs::read(stage.join(&source))
                    .map_err(|_| "cannot read staged translation unit")?;
                Ok(outline::declarations(
                    tree, &files, &text, &source, &reported, symbol,
                ))
            },
        )
    }

    fn entry(&self, config: &str, query: &Query) -> Result<Value, &'static str> {
        let mut steps = Vec::new();
        let from_database = query.argv.is_empty();
        let mut selected = if from_database {
            Some(select_record(
                self.workspace,
                self.scope,
                config,
                query.source.as_deref(),
                query.select.as_deref(),
                query.entry,
            )?)
        } else {
            None
        };
        let (argv, cwd) = selected
            .as_ref()
            .map_or((query.argv.clone(), self.directory.clone()), |u| {
                (u.argv.clone(), u.directory.clone())
            });
        let link = match link_command(&argv, &cwd) {
            Ok(link) => link,
            Err(reason) => return Ok(unresolved(steps, reason)),
        };
        if query
            .select
            .as_ref()
            .is_some_and(|name| input_path(&cwd, Path::new(name)) != link.output)
        {
            return Ok(unresolved(
                steps,
                "Selected executable differs from link invocation output",
            ));
        }
        let symbol = link.entry.as_deref().unwrap_or("main");
        steps.push(json!({"kind":"link","evidence":if from_database{"compilation record arguments"}else{"supplied link argv"},"output":link.output,"symbol":symbol}));
        if query.symbol.as_ref().is_some_and(|name| name != symbol) {
            return Ok(unresolved(
                steps,
                "Requested symbol differs from the configured entry symbol",
            ));
        }
        if link.inputs.is_empty() {
            return Ok(unresolved(
                steps,
                "No source files or objects in the explicit link invocation",
            ));
        }
        let narrowed = !from_database && (query.source.is_some() || query.entry.is_some());
        let mut objects = Vec::new();
        let mut units = Vec::new();
        let mut inputs: Vec<_> = link.inputs.iter().collect();
        if narrowed {
            let direct_source = query
                .source
                .as_ref()
                .map(|source| input_path(&self.directory, Path::new(source)));
            if let Some(input) = direct_source
                .as_ref()
                .filter(|source| link.inputs.contains(source) && query.entry.is_none())
            {
                inputs.retain(|candidate| *candidate == input);
            } else {
                let records = match linked_objects(
                    self.workspace,
                    self.scope,
                    config,
                    &link.inputs,
                    query.source.as_deref(),
                    query.entry,
                    self.cancel,
                ) {
                    Ok(records) => records,
                    Err("analysis cancelled") => return Err("analysis cancelled"),
                    Err(reason) => return Ok(unresolved(steps, reason)),
                };
                units.extend(records.into_iter().map(|unit| (unit, true)));
                inputs.clear();
            }
        }
        let input_paths: std::collections::HashSet<_> = link.inputs.iter().collect();
        for input in inputs {
            if self.cancel.load(Ordering::Relaxed) {
                return Err("analysis cancelled");
            }
            match input.extension().and_then(|s| s.to_str()) {
                Some("o" | "obj") => objects.push(input.clone()),
                Some("C" | "c" | "cc" | "cpp" | "cxx" | "c++") => {
                    let known = selected
                        .as_ref()
                        .is_some_and(|unit| input_path(&cwd, &unit.source) == *input);
                    let mut unit = match (known, &mut selected) {
                        (true, slot) => slot.take().ok_or("missing compilation record")?,
                        (false, _) => self.source_unit(&cwd, input, argv.clone())?,
                    };
                    unit.argv.retain(|arg| {
                        let path = input_path(&cwd, Path::new(arg));
                        !input_paths.contains(&path) || path == *input
                    });
                    units.push((unit, known));
                }
                _ => {
                    return Ok(unresolved(steps,"Unsupported library or linker input; its symbols cannot be attributed to a translation unit"));
                }
            }
        }
        if selected.is_some() {
            return Ok(unresolved(
                steps,
                "Compilation record source is absent from executable link operands",
            ));
        }
        if !objects.is_empty() {
            let records = match linked_objects(
                self.workspace,
                self.scope,
                config,
                &objects,
                None,
                None,
                self.cancel,
            ) {
                Ok(records) => records,
                Err("analysis cancelled") => return Err("analysis cancelled"),
                Err(reason) => return Ok(unresolved(steps, reason)),
            };
            units.extend(records.into_iter().map(|unit| (unit, true)));
        }
        let mut matches = Vec::new();
        let mut evidence = Vec::new();
        let examined = units.len();
        for (unit, record) in units {
            if self.cancel.load(Ordering::Relaxed) {
                return Err("analysis cancelled");
            }
            let source = self.name(&unit)?;
            let entry = unit.entry;
            let trace = if record {
                json!({"kind":"compilation_record","path":evidence_path(self.scope,config),"entry":entry,"source":evidence_path(self.scope,&source)})
            } else {
                json!({"kind":"link_source","path":evidence_path(self.scope,&source),"line":1})
            };
            let (_, definitions) = self.parse(unit, Some(symbol))?;
            if !definitions.is_empty() {
                evidence.push(trace);
            }
            matches.extend(
                definitions
                    .into_iter()
                    .map(|d| (d, source.clone(), record.then_some(entry))),
            );
        }
        evidence.extend(steps);
        if matches.len() != 1 {
            let mut report = unresolved(
                evidence,
                "No unique externally linked entry definition across selected translation units",
            );
            report["candidates"] =
                Value::Array(matches.into_iter().map(|(value, _, _)| value).collect());
            return Ok(report);
        }
        let Some((definition, source, record)) = matches.pop() else {
            return Ok(unresolved(
                evidence,
                "No unique externally linked entry definition across selected translation units",
            ));
        };
        if query
            .source
            .as_ref()
            .is_some_and(|wanted| wanted != &source)
            || query.entry.is_some_and(|wanted| record != Some(wanted))
        {
            return Ok(unresolved(evidence,"Selected source or database index does not contain the executable entry definition"));
        }
        evidence.push(definition);
        Ok(
            json!({"steps":evidence,"unresolved":[],"examined_units":examined,"search_scope":if narrowed{"selected translation unit"}else{"all explicit link inputs"}}),
        )
    }
}

fn unresolved(steps: Vec<Value>, reason: &str) -> Value {
    json!({"steps":steps,"unresolved":[{"reason":reason}]})
}
