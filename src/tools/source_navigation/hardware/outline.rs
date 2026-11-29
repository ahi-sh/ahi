use crate::tools::hdl::syntax::Source;
use serde_json::{json, Value};

pub(super) fn outline(path: &str, text: &str) -> Result<Value, &'static str> {
    let source = Source::parse(text)?;
    let starts: Vec<_> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    let token_line =
        |index: usize| starts.partition_point(|&start| start <= source.tokens[index].start);
    let mut rows: Vec<Value> = Vec::new();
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
            "module" | "macromodule" if source.identifier(i + 1) => {
                let name = source.at(i + 1);
                declaration = Some(
                    json!({"kind":"module","name":name,"parent":null,"start_line":line,"end_line":line}),
                );
                module = Some((rows.len(), name));
            }
            "endmodule" => {
                if let Some((row, _)) = module.take() {
                    rows[row]["end_line"] = json!(line);
                }
                blocks.clear();
            }
            "begin" if module.is_some() => {
                let named = source.at(i + 1) == ":" && source.identifier(i + 2);
                blocks.push(named.then_some((rows.len(), source.at(i + 2))));
                if named {
                    declaration = Some(
                        json!({"kind":"block","name":source.at(i+2),"parent":parent,"start_line":line,"end_line":line}),
                    );
                }
            }
            "end" => {
                if let Some(Some((row, _))) = blocks.pop() {
                    rows[row]["end_line"] = json!(line);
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
                            _ if !initializer && source.identifier(item) => name = Some(item),
                            _ => {}
                        }
                        item += 1;
                    }
                    if let Some(name) = name {
                        rows.push(json!({"kind":"port","name":source.at(name),"parent":parent,"path":path,"start_line":first_line,"end_line":token_line(item.saturating_sub(1))}));
                    }
                    if source.at(item) != ","
                        || !source.identifier(item + 1)
                        || matches!(source.at(item + 1), "input" | "output" | "inout" | "ref")
                    {
                        break;
                    }
                    item += 1;
                    first_line = token_line(item);
                }
                i = item.saturating_sub(1);
            }
            _ if module.is_some() => {
                if let Some(mut instance) = source.first_instance(i) {
                    let mut first_line = line;
                    loop {
                        rows.push(json!({"kind":"instance","name":instance.name,"module":instance.module,"parent":parent,"path":path,"start_line":first_line,"end_line":token_line(instance.end)}));
                        i = instance.end;
                        if source.at(i) != "," {
                            break;
                        }
                        let Some(next) = source.instance_at(instance.module, i + 1) else {
                            break;
                        };
                        first_line = token_line(i + 1);
                        instance = next;
                    }
                }
            }
            _ => {}
        }
        if let Some(mut row) = declaration {
            row["path"] = json!(path);
            rows.push(row);
        }
        i += 1;
    }
    Ok(json!({"declarations":rows}))
}
