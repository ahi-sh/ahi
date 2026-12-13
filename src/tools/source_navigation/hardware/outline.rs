use super::super::{OutlineDeclaration, OutlineReport};
use crate::tools::hdl::syntax::Source;

pub(super) fn outline(path: &str, text: &str) -> Result<OutlineReport, &'static str> {
    let source = Source::parse(text)?;
    let starts: Vec<_> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    let token_line =
        |index: usize| starts.partition_point(|&start| start <= source.tokens[index].start);
    let mut rows: Vec<OutlineDeclaration> = Vec::new();
    let mut module = None;
    let mut blocks: Vec<Option<(usize, &str)>> = Vec::new();
    let mut i = 0;
    while i < source.tokens.len() {
        let mut declaration = None;
        let line = token_line(i);
        let parent = blocks
            .iter()
            .rev()
            .flatten()
            .next()
            .map(|(_, name)| *name)
            .or_else(|| module.map(|(_, name)| name));
        match source.at(i) {
            "module" | "macromodule" if source.name(i + 1) => {
                let name = source.at(i + 1);
                declaration = Some(OutlineDeclaration {
                    kind: "module".to_owned(),
                    name: name.to_owned(),
                    parent: None,
                    module: None,
                    path: path.to_owned(),
                    start_line: line,
                    end_line: line,
                });
                module = Some((rows.len(), name));
            }
            "endmodule" => {
                if let Some((row, _)) = module.take() {
                    rows[row].end_line = line;
                }
                blocks.clear();
            }
            "begin" if module.is_some() => {
                let named = source.at(i + 1) == ":" && source.name(i + 2);
                blocks.push(named.then_some((rows.len(), source.at(i + 2))));
                if named {
                    declaration = Some(OutlineDeclaration {
                        kind: "block".to_owned(),
                        name: source.at(i + 2).to_owned(),
                        parent: parent.map(str::to_owned),
                        module: None,
                        path: path.to_owned(),
                        start_line: line,
                        end_line: line,
                    });
                }
            }
            "end" => {
                if let Some(Some((row, _))) = blocks.pop() {
                    rows[row].end_line = line;
                }
            }
            "input" | "inout" | "output" if module.is_some() => {
                let mut item = i + 1;
                let mut first_line = line;
                loop {
                    let mut name = None;
                    let mut initializer = false;
                    while item < source.tokens.len() {
                        match source.at(item) {
                            "[" | "{" | "(" => {
                                if let Some(end) = source.tokens[item].close {
                                    item = end;
                                }
                            }
                            ")" | "," | ";" => break,
                            "=" => initializer = true,
                            _ if !initializer && source.name(item) => name = Some(item),
                            _ => {}
                        }
                        item += 1;
                    }
                    if let Some(name) = name {
                        rows.push(OutlineDeclaration {
                            kind: "port".to_owned(),
                            name: source.at(name).to_owned(),
                            parent: parent.map(str::to_owned),
                            module: None,
                            path: path.to_owned(),
                            start_line: first_line,
                            end_line: token_line(item.saturating_sub(1)),
                        });
                    }
                    if source.at(item) != "," || !source.name(item + 1) {
                        break;
                    }
                    item += 1;
                    first_line = token_line(item);
                }
                i = item.saturating_sub(1);
            }
            _ if module.is_some() => {
                if let Some(statement) = source.statement(i) {
                    for instance in statement.instances {
                        rows.push(OutlineDeclaration {
                            kind: "instance".to_owned(),
                            name: instance.name.to_owned(),
                            parent: parent.map(str::to_owned),
                            module: Some(statement.module.to_owned()),
                            path: path.to_owned(),
                            start_line: token_line(instance.start),
                            end_line: token_line(instance.end),
                        });
                    }
                    i = statement.end;
                }
            }
            _ => {}
        }
        if let Some(row) = declaration {
            rows.push(row);
        }
        i += 1;
    }
    Ok(OutlineReport {
        path: path.to_owned(),
        declarations: rows,
        offset: None,
        next_offset: None,
        available_symbols: Vec::new(),
    })
}
