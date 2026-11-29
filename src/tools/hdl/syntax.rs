use crate::tools::code_search::SourceMatch;
use regex::Regex;
use std::collections::BTreeMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    LazyLock,
};

static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)//[^\n]*|/\*.*?(?:\*/|$)|"(?:\\.|[^"\\])*"|\\[^\s]+|[a-zA-Z_$][\w$]*|\S"#)
        .unwrap()
});
static VARIABLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$[A-Z][A-Z0-9_]*").unwrap());

pub(in crate::tools) struct Token<'a> {
    pub(in crate::tools) text: &'a str,
    pub(in crate::tools) start: usize,
    end: usize,
    pub(in crate::tools) close: Option<usize>,
}
pub(in crate::tools) struct Source<'a> {
    text: &'a str,
    pub(in crate::tools) tokens: Vec<Token<'a>>,
}
pub(in crate::tools) struct Instance<'a> {
    pub(in crate::tools) module: &'a str,
    pub(in crate::tools) name: &'a str,
    port_start: usize,
    pub(in crate::tools) end: usize,
}

impl<'a> Source<'a> {
    pub(in crate::tools) fn parse(text: &'a str) -> Result<Self, &'static str> {
        let mut tokens: Vec<Token> = Vec::new();
        let mut pending = Vec::new();
        for token in TOKENS.find_iter(text) {
            let part = token.as_str();
            if part.starts_with("//") || part.starts_with("/*") {
                continue;
            }
            if tokens.len() >= 250_000 {
                return Err("HDL token limit reached; narrow the source");
            }
            match part {
                "(" | "[" | "{" => pending.push((tokens.len(), part)),
                ")" | "]" | "}" => {
                    if let Some((open, kind)) = pending.pop() {
                        if matches!((kind, part), ("(", ")") | ("[", "]") | ("{", "}")) {
                            tokens[open].close = Some(tokens.len());
                        }
                    }
                }
                _ => {}
            }
            tokens.push(Token {
                text: part,
                start: token.start(),
                end: token.end(),
                close: None,
            });
        }
        Ok(Self { text, tokens })
    }
    pub(in crate::tools) fn at(&self, i: usize) -> &'a str {
        self.tokens.get(i).map_or("", |t| t.text)
    }
    pub(in crate::tools) fn identifier(&self, i: usize) -> bool {
        self.at(i)
            .starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '_' | '$' | '\\'))
    }
    pub(in crate::tools) fn instance(&self, i: usize) -> Option<Instance<'a>> {
        self.first_instance(i)
            .filter(|instance| self.at(instance.end) == ";")
    }
    pub(in crate::tools) fn first_instance(&self, i: usize) -> Option<Instance<'a>> {
        if !self.identifier(i)
            || matches!(
                self.at(i),
                "module"
                    | "macromodule"
                    | "if"
                    | "else"
                    | "function"
                    | "task"
                    | "void"
                    | "class"
                    | "int"
                    | "logic"
                    | "wire"
                    | "bit"
                    | "assert"
                    | "property"
            )
        {
            return None;
        }
        let mut name = i + 1;
        if self.at(name) == "#" && self.at(name + 1) == "(" {
            name = self.tokens.get(name + 1)?.close? + 1;
        }
        self.instance_at(self.at(i), name)
    }
    pub(in crate::tools) fn instance_at(
        &self,
        module: &'a str,
        name: usize,
    ) -> Option<Instance<'a>> {
        if !self.identifier(name) {
            return None;
        }
        let mut open = name + 1;
        while self.at(open) == "[" {
            open = self.tokens.get(open)?.close? + 1;
        }
        if self.at(open) != "(" {
            return None;
        }
        let close = self.tokens.get(open)?.close?;
        if !matches!(self.at(close + 1), "," | ";") {
            return None;
        }
        Some(Instance {
            module,
            name: self.at(name),
            port_start: open + 1,
            end: close + 1,
        })
    }
    fn connection(&self, start: usize) -> Option<(&'a str, &'a str, usize)> {
        if self.at(start) != "." {
            return None;
        }
        if self.at(start + 1) == "*" {
            return Some(("*", "", start + 2));
        }
        if !self.identifier(start + 1) {
            return None;
        }
        if self.at(start + 2) != "(" {
            return Some((self.at(start + 1), self.at(start + 1), start + 2));
        }
        let close = self.tokens.get(start + 2)?.close?;
        let value = self.text[self.tokens[start + 2].end..self.tokens[close].start].trim();
        Some((self.at(start + 1), value, close + 1))
    }
}

fn bind<'a>(pattern: &'a str, value: &'a str, captures: &mut BTreeMap<&'a str, &'a str>) -> bool {
    if VARIABLE
        .find(pattern)
        .is_some_and(|m| m.as_str() == pattern)
    {
        if let Some(prior) = captures.get(pattern) {
            return *prior == value;
        }
        captures.insert(pattern, value);
        true
    } else {
        pattern == value
    }
}

pub(in crate::tools) fn matches(
    files: &[(String, String)],
    pattern: &str,
    replacement: Option<&str>,
    limit: usize,
    cancel: &AtomicBool,
) -> Result<Vec<SourceMatch>, &'static str> {
    let pattern = Source::parse(pattern)?;
    let expected=pattern.instance(0).filter(|i|i.end+1==pattern.tokens.len()).ok_or("HDL pattern requires a module instance with one named connection, for example Child $INSTANCE(.clk($SIGNAL));")?;
    if pattern.at(1) == "#" {
        return Err("parameter constraints are unavailable for HDL structural patterns");
    }
    let (port, expression, next) = pattern
        .connection(expected.port_start)
        .ok_or("expected a named HDL port connection")?;
    if next + 1 != expected.end {
        return Err("HDL structural patterns support one named port constraint");
    }
    let mut results = Vec::new();
    for (file, (_, text)) in files.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("HDL search cancelled");
        }
        let source = Source::parse(text)?;
        let mut inside = false;
        for i in 0..source.tokens.len() {
            match source.at(i) {
                "module" | "macromodule" => inside = true,
                "endmodule" => inside = false,
                _ => {}
            }
            if !inside {
                continue;
            }
            let Some(actual) = source.instance(i) else {
                continue;
            };
            if replacement.is_some() && (source.at(i + 1) == "#" || source.at(i + 2) == "[") {
                continue;
            }
            let mut captures = BTreeMap::new();
            if !bind(expected.module, actual.module, &mut captures)
                || !bind(expected.name, actual.name, &mut captures)
            {
                continue;
            }
            let mut position = actual.port_start;
            while let Some((name, value, next)) = source.connection(position) {
                let mut found = captures.clone();
                if bind(port, name, &mut found)
                    && bind(expression, value, &mut found)
                    && (replacement.is_none()
                        || (position == actual.port_start && next + 1 == actual.end))
                {
                    let expanded = if let Some(template) = replacement {
                        let mut result = String::new();
                        let mut from = 0;
                        for field in VARIABLE.find_iter(template) {
                            let value = found
                                .get(field.as_str())
                                .ok_or("unknown HDL rewrite metavariable")?;
                            if result.len() + value.len() + template.len() > 65536 {
                                return Err("HDL rewrite exceeds the preview budget");
                            }
                            result.push_str(&template[from..field.start()]);
                            result.push_str(value);
                            from = field.end();
                        }
                        result.push_str(&template[from..]);
                        Some(result)
                    } else {
                        None
                    };
                    results.push(SourceMatch {
                        file,
                        start: source.tokens[i].start,
                        end: source.tokens[actual.end].end,
                        replacement: expanded,
                    });
                    if results.len() == limit {
                        return Ok(results);
                    }
                    break;
                }
                if source.at(next) != "," {
                    break;
                }
                position = next + 1;
            }
        }
    }
    Ok(results)
}
