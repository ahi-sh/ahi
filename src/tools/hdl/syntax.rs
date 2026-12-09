//! Built-in structural matcher for Verilog and SystemVerilog module
//! instantiations. A pattern is one instantiation statement whose named
//! parameter and port connections constrain the instances it matches.

use crate::tools::code_search::SourceMatch;
use regex::Regex;
use std::collections::BTreeMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    LazyLock,
};

static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        concat!(
            r#"(?s)//[^\n]*|/\*.*?(?:\*/|$)|"(?:\\.|[^"\\])*"|\\[^\s]+|`[a-zA-Z_]\w*|[a-zA-Z_$][\w$]*|"#,
            r"<<<=|>>>=|<<<|>>>|<<=|>>=|<<|>>|===|!==|==\?|!=\?|==|!=|<=|>=|",
            r"\|->|\|=>|<->|->>|->|=>|\*>|&&&|&&|\|\||\+\+|--|\*\*|~&|~\||~\^|\^~|",
            r"\+:|-:|::|##|:=|:/|[+*/%&^|-]=|\S"
        ),
    )
    .expect("valid static regex")
});
static VARIABLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$[A-Z][A-Z0-9_]*").expect("valid static regex"));

const ELLIPSIS: &str = "$$$";
const PATTERN: &str = "HDL pattern requires one module instance statement with named connections, for example Child $INSTANCE(.clk($SIGNAL));";
const SEARCH_STEPS: usize = 4096;

/// IEEE 1800-2017 reserved keywords, sorted for binary search.
const KEYWORDS: &[&str] = &[
    "accept_on",
    "alias",
    "always",
    "always_comb",
    "always_ff",
    "always_latch",
    "and",
    "assert",
    "assign",
    "assume",
    "automatic",
    "before",
    "begin",
    "bind",
    "bins",
    "binsof",
    "bit",
    "break",
    "buf",
    "bufif0",
    "bufif1",
    "byte",
    "case",
    "casex",
    "casez",
    "cell",
    "chandle",
    "checker",
    "class",
    "clocking",
    "cmos",
    "config",
    "const",
    "constraint",
    "context",
    "continue",
    "cover",
    "covergroup",
    "coverpoint",
    "cross",
    "deassign",
    "default",
    "defparam",
    "design",
    "disable",
    "dist",
    "do",
    "edge",
    "else",
    "end",
    "endcase",
    "endchecker",
    "endclass",
    "endclocking",
    "endconfig",
    "endfunction",
    "endgenerate",
    "endgroup",
    "endinterface",
    "endmodule",
    "endpackage",
    "endprimitive",
    "endprogram",
    "endproperty",
    "endsequence",
    "endspecify",
    "endtable",
    "endtask",
    "enum",
    "event",
    "eventually",
    "expect",
    "export",
    "extends",
    "extern",
    "final",
    "first_match",
    "for",
    "force",
    "foreach",
    "forever",
    "fork",
    "forkjoin",
    "function",
    "generate",
    "genvar",
    "global",
    "highz0",
    "highz1",
    "if",
    "iff",
    "ifnone",
    "ignore_bins",
    "illegal_bins",
    "implements",
    "implies",
    "import",
    "incdir",
    "include",
    "initial",
    "inout",
    "input",
    "inside",
    "instance",
    "int",
    "integer",
    "interconnect",
    "interface",
    "intersect",
    "join",
    "join_any",
    "join_none",
    "large",
    "let",
    "liblist",
    "library",
    "local",
    "localparam",
    "logic",
    "longint",
    "macromodule",
    "matches",
    "medium",
    "modport",
    "module",
    "nand",
    "negedge",
    "nettype",
    "new",
    "nexttime",
    "nmos",
    "nor",
    "noshowcancelled",
    "not",
    "notif0",
    "notif1",
    "null",
    "or",
    "output",
    "package",
    "packed",
    "parameter",
    "pmos",
    "posedge",
    "primitive",
    "priority",
    "program",
    "property",
    "protected",
    "pull0",
    "pull1",
    "pulldown",
    "pullup",
    "pulsestyle_ondetect",
    "pulsestyle_onevent",
    "pure",
    "rand",
    "randc",
    "randcase",
    "randsequence",
    "rcmos",
    "real",
    "realtime",
    "ref",
    "reg",
    "reject_on",
    "release",
    "repeat",
    "restrict",
    "return",
    "rnmos",
    "rpmos",
    "rtran",
    "rtranif0",
    "rtranif1",
    "s_always",
    "s_eventually",
    "s_nexttime",
    "s_until",
    "s_until_with",
    "scalared",
    "sequence",
    "shortint",
    "shortreal",
    "showcancelled",
    "signed",
    "small",
    "soft",
    "solve",
    "specify",
    "specparam",
    "static",
    "string",
    "strong",
    "strong0",
    "strong1",
    "struct",
    "super",
    "supply0",
    "supply1",
    "sync_accept_on",
    "sync_reject_on",
    "table",
    "tagged",
    "task",
    "this",
    "throughout",
    "time",
    "timeprecision",
    "timeunit",
    "tran",
    "tranif0",
    "tranif1",
    "tri",
    "tri0",
    "tri1",
    "triand",
    "trior",
    "trireg",
    "type",
    "typedef",
    "union",
    "unique",
    "unique0",
    "unsigned",
    "until",
    "until_with",
    "untyped",
    "use",
    "uwire",
    "var",
    "vectored",
    "virtual",
    "void",
    "wait",
    "wait_order",
    "wand",
    "weak",
    "weak0",
    "weak1",
    "while",
    "wildcard",
    "wire",
    "with",
    "within",
    "wor",
    "xnor",
    "xor",
];

fn is_keyword(word: &str) -> bool {
    KEYWORDS.binary_search(&word).is_ok()
}

fn is_variable(text: &str) -> bool {
    VARIABLE.find(text).is_some_and(|m| m.as_str() == text)
}

pub(in crate::tools) struct Token<'a> {
    text: &'a str,
    pub(in crate::tools) start: usize,
    end: usize,
    pub(in crate::tools) close: Option<usize>,
}

pub(in crate::tools) struct Source<'a> {
    text: &'a str,
    pub(in crate::tools) tokens: Vec<Token<'a>>,
}

/// One named connection: `.name(expression)`, the shorthand `.name`, or `.*`.
struct Connection<'a> {
    name: &'a str,
    /// The expression as written, for rewrites.
    raw: &'a str,
    /// The expression's tokens joined by single spaces, for comparison.
    key: String,
}

/// The named connections of one parenthesized list.
#[derive(Default)]
struct Connections<'a> {
    named: Vec<Connection<'a>>,
    /// Positional or otherwise unparsed entries were present.
    other: bool,
    /// The list contained `$$$`; meaningful in patterns only.
    ellipsis: bool,
}

pub(in crate::tools) struct Hierarchical<'a> {
    pub(in crate::tools) name: &'a str,
    pub(in crate::tools) start: usize,
    pub(in crate::tools) end: usize,
    array: bool,
    ports: Connections<'a>,
}

pub(in crate::tools) struct Statement<'a> {
    pub(in crate::tools) module: &'a str,
    /// `None` without a `#(...)` list.
    parameters: Option<Connections<'a>>,
    pub(in crate::tools) instances: Vec<Hierarchical<'a>>,
    /// Token indices of the module name and the closing semicolon.
    start: usize,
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

    pub(in crate::tools) fn name(&self, i: usize) -> bool {
        let text = self.at(i);
        text.starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '_' | '$' | '\\'))
            && text != ELLIPSIS
            && !is_keyword(text)
    }

    /// Skip conditional compilation directives, which may interleave a list.
    fn directives(&self, mut i: usize) -> usize {
        loop {
            match self.at(i) {
                "`ifdef" | "`ifndef" | "`elsif" => i += 2,
                "`else" | "`endif" => i += 1,
                _ => return i,
            }
        }
    }

    /// Parse the connections between the parentheses at `open` and `close`.
    fn connections(&self, open: usize, close: usize) -> Connections<'a> {
        let mut list = Connections::default();
        let mut i = self.directives(open + 1);
        while i < close {
            if self.at(i) == ELLIPSIS {
                list.ellipsis = true;
                i += 1;
            } else if self.at(i) == "." && self.at(i + 1) == "*" {
                list.named.push(Connection {
                    name: "*",
                    raw: "",
                    key: String::new(),
                });
                i += 2;
            } else if self.at(i) == "." && self.name(i + 1) {
                let name = self.at(i + 1);
                if self.at(i + 2) == "(" {
                    let Some(end) = self.tokens[i + 2].close else {
                        list.other = true;
                        break;
                    };
                    let raw = self.text[self.tokens[i + 2].end..self.tokens[end].start].trim();
                    let key = self.tokens[i + 3..end]
                        .iter()
                        .map(|t| t.text)
                        .collect::<Vec<_>>()
                        .join(" ");
                    list.named.push(Connection { name, raw, key });
                    i = end + 1;
                } else {
                    list.named.push(Connection {
                        name,
                        raw: name,
                        key: name.to_owned(),
                    });
                    i += 2;
                }
            } else {
                list.other = true;
                break;
            }
            i = self.directives(i);
            if self.at(i) == "," {
                i = self.directives(i + 1);
            } else if i != close {
                list.other = true;
                break;
            }
        }
        list
    }

    /// Parse the instantiation statement whose module name is token `i`.
    /// A function prototype such as `function my_t f(input a);` has the
    /// same shape, so the token before a module name must not introduce a
    /// return type or qualify a scope.
    pub(in crate::tools) fn statement(&self, i: usize) -> Option<Statement<'a>> {
        if !self.name(i)
            || matches!(
                self.at(i.wrapping_sub(1)),
                "function" | "automatic" | "static" | ":" | "::" | "."
            )
        {
            return None;
        }
        let mut next = i + 1;
        let mut parameters = None;
        if self.at(next) == "#" && self.at(next + 1) == "(" {
            let close = self.tokens[next + 1].close?;
            parameters = Some(self.connections(next + 1, close));
            next = close + 1;
        }
        let mut instances = Vec::new();
        loop {
            if !self.name(next) {
                return None;
            }
            let start = if instances.is_empty() { i } else { next };
            let name = self.at(next);
            next += 1;
            let mut array = false;
            while self.at(next) == "[" {
                array = true;
                next = self.tokens[next].close? + 1;
            }
            if self.at(next) != "(" {
                return None;
            }
            let close = self.tokens[next].close?;
            instances.push(Hierarchical {
                name,
                start,
                end: close + 1,
                array,
                ports: self.connections(next, close),
            });
            next = close + 1;
            match self.at(next) {
                "," => next += 1,
                ";" => break,
                _ => return None,
            }
        }
        Some(Statement {
            module: self.at(i),
            parameters,
            instances,
            start: i,
            end: next,
        })
    }
}

/// Metavariable bindings: the comparison key and the source text to emit.
type Captures<'p, 'a> = BTreeMap<&'p str, (String, &'a str)>;

fn bind<'p, 'a>(
    pattern: &'p str,
    pattern_key: &str,
    actual_key: &str,
    actual_raw: &'a str,
    captures: &mut Captures<'p, 'a>,
) -> bool {
    if is_variable(pattern) {
        if let Some((prior, _)) = captures.get(pattern) {
            return prior == actual_key;
        }
        captures.insert(pattern, (actual_key.to_owned(), actual_raw));
        true
    } else {
        pattern_key == actual_key
    }
}

/// Bind each constraint to a distinct connection, in any order. Returns
/// `Some(true)` when every constraint matched and `None` after too many
/// attempts.
fn assign<'p, 'a>(
    constraints: &[&Connection<'p>],
    actual: &'a [Connection<'a>],
    used: &mut Vec<bool>,
    captures: &mut Captures<'p, 'a>,
    steps: &mut usize,
) -> Option<bool> {
    let Some((constraint, rest)) = constraints.split_first() else {
        return Some(true);
    };
    for (index, connection) in actual.iter().enumerate() {
        if used[index] {
            continue;
        }
        *steps = steps.checked_sub(1)?;
        let mut attempt = captures.clone();
        if bind(
            constraint.name,
            constraint.name,
            connection.name,
            connection.name,
            &mut attempt,
        ) && bind(
            constraint.raw,
            &constraint.key,
            &connection.key,
            connection.raw,
            &mut attempt,
        ) {
            used[index] = true;
            if assign(rest, actual, used, &mut attempt, steps)? {
                *captures = attempt;
                return Some(true);
            }
            used[index] = false;
        }
    }
    Some(false)
}

struct Pattern<'p> {
    statement: Statement<'p>,
    /// Constraint order with literal names first, so metavariable ports
    /// backtrack least.
    parameters: Vec<usize>,
    ports: Vec<usize>,
}

fn ordered(list: &Connections<'_>) -> Vec<usize> {
    let mut order: Vec<usize> = (0..list.named.len()).collect();
    order.sort_by_key(|&i| is_variable(list.named[i].name));
    order
}

fn select<'c, 'p>(list: &'c Connections<'p>, order: &[usize]) -> Vec<&'c Connection<'p>> {
    order.iter().map(|&i| &list.named[i]).collect()
}

impl<'p> Pattern<'p> {
    fn parse(source: &'p Source<'p>) -> Result<Self, &'static str> {
        let statement = source
            .statement(0)
            .filter(|s| s.end + 1 == source.tokens.len())
            .ok_or(PATTERN)?;
        if statement.instances.len() != 1 {
            return Err("HDL patterns describe one instance per statement");
        }
        let instance = &statement.instances[0];
        if instance.array {
            return Err("instance array constraints are unavailable for HDL structural patterns");
        }
        if statement.parameters.as_ref().is_some_and(|p| p.other) {
            return Err("HDL parameter constraints must be named, for example #(.WIDTH($W))");
        }
        if instance.ports.other {
            return Err("HDL port constraints must be named connections, .* or $$$");
        }
        let parameters = statement
            .parameters
            .as_ref()
            .map(ordered)
            .unwrap_or_default();
        let ports = ordered(&instance.ports);
        Ok(Self {
            statement,
            parameters,
            ports,
        })
    }

    /// Match one statement. Returns the captures of the first matching
    /// instance and whether a rewrite may replace the whole statement.
    fn matches<'a>(
        &self,
        actual: &'a Statement<'a>,
    ) -> Result<Option<(Captures<'p, 'a>, bool)>, &'static str> {
        let mut captures = Captures::new();
        if !bind(
            self.statement.module,
            self.statement.module,
            actual.module,
            actual.module,
            &mut captures,
        ) {
            return Ok(None);
        }
        let mut steps = SEARCH_STEPS;
        let ambiguous = "HDL pattern is too ambiguous; name more connections literally";
        let complete_parameters = match (&self.statement.parameters, &actual.parameters) {
            (None, None) => true,
            (None, Some(list)) => list.named.is_empty() && !list.other,
            (Some(_), None) => return Ok(None),
            (Some(expected), Some(list)) => {
                let constraints = select(expected, &self.parameters);
                let mut used = vec![false; list.named.len()];
                if !assign(
                    &constraints,
                    &list.named,
                    &mut used,
                    &mut captures,
                    &mut steps,
                )
                .ok_or(ambiguous)?
                {
                    return Ok(None);
                }
                !list.other && used.iter().all(|&u| u)
            }
        };
        let expected = &self.statement.instances[0];
        let constraints = select(&expected.ports, &self.ports);
        for instance in &actual.instances {
            let mut found = captures.clone();
            if !bind(
                expected.name,
                expected.name,
                instance.name,
                instance.name,
                &mut found,
            ) {
                continue;
            }
            let mut used = vec![false; instance.ports.named.len()];
            if assign(
                &constraints,
                &instance.ports.named,
                &mut used,
                &mut found,
                &mut steps,
            )
            .ok_or(ambiguous)?
            {
                let complete = complete_parameters
                    && actual.instances.len() == 1
                    && !instance.array
                    && !instance.ports.other
                    && used.iter().all(|&u| u);
                return Ok(Some((found, complete)));
            }
        }
        Ok(None)
    }
}

fn expand(template: &str, captures: &Captures<'_, '_>) -> Result<String, &'static str> {
    let mut result = String::new();
    let mut from = 0;
    for field in VARIABLE.find_iter(template) {
        let (_, value) = captures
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
    Ok(result)
}

pub(in crate::tools) fn is_instance_pattern(pattern: &str) -> bool {
    Source::parse(pattern).is_ok_and(|source| Pattern::parse(&source).is_ok())
}

pub(in crate::tools) fn matches(
    files: &[(String, String)],
    pattern: &str,
    replacement: Option<&str>,
    limit: usize,
    cancel: &AtomicBool,
) -> Result<Vec<SourceMatch>, &'static str> {
    if replacement.is_some_and(|template| template.contains(ELLIPSIS)) {
        return Err("HDL replacement templates do not support $$$; name every connection");
    }
    let source = Source::parse(pattern)?;
    let pattern = Pattern::parse(&source)?;
    let mut results = Vec::new();
    for (file, (_, text)) in files.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("HDL search cancelled");
        }
        let source = Source::parse(text)?;
        let mut inside = false;
        let mut i = 0;
        while i < source.tokens.len() {
            match source.at(i) {
                "module" | "macromodule" => inside = true,
                "interface"
                    if source.at(i + 1) != "class" && source.at(i.wrapping_sub(1)) != "virtual" =>
                {
                    inside = true
                }
                "endmodule" | "endinterface" => inside = false,
                _ => {}
            }
            let Some(actual) = inside.then(|| source.statement(i)).flatten() else {
                i += 1;
                continue;
            };
            if let Some((captures, complete)) = pattern.matches(&actual)? {
                if replacement.is_none()
                    || (complete
                        && !source.tokens[actual.start..actual.end].iter().any(|token| {
                            matches!(
                                token.text,
                                "`ifdef" | "`ifndef" | "`elsif" | "`else" | "`endif"
                            )
                        }))
                {
                    results.push(SourceMatch {
                        file,
                        start: source.tokens[actual.start].start,
                        end: source.tokens[actual.end].end,
                        replacement: replacement
                            .map(|template| expand(template, &captures))
                            .transpose()?,
                    });
                    if results.len() == limit {
                        return Ok(results);
                    }
                }
            }
            i = actual.end + 1;
        }
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search(source: &str, pattern: &str) -> Vec<String> {
        let files = vec![("a.sv".to_owned(), source.to_owned())];
        matches(&files, pattern, None, 100, &AtomicBool::new(false))
            .unwrap()
            .into_iter()
            .map(|m| source[m.start..m.end].to_owned())
            .collect()
    }

    fn rewrite(source: &str, pattern: &str, replacement: &str) -> Vec<String> {
        let files = vec![("a.sv".to_owned(), source.to_owned())];
        matches(
            &files,
            pattern,
            Some(replacement),
            100,
            &AtomicBool::new(false),
        )
        .unwrap()
        .into_iter()
        .map(|m| m.replacement.unwrap())
        .collect()
    }

    fn module(body: &str) -> String {
        format!("module M;\n{body}\nendmodule\n")
    }

    #[test]
    fn keywords_are_sorted_for_binary_search() {
        assert!(KEYWORDS.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(is_keyword("return") && is_keyword("initial") && !is_keyword("Child"));
    }

    #[test]
    fn every_instance_of_a_statement_is_examined() {
        let source = module("  Child a(.clk(x)), b(.clk(y));");
        assert_eq!(
            search(&source, "Child $I(.clk(y));"),
            ["Child a(.clk(x)), b(.clk(y));"]
        );
        assert_eq!(search(&source, "Child $I(.clk(z));"), Vec::<String>::new());
    }

    #[test]
    fn conditional_compilation_inside_a_port_list_is_skipped() {
        let source = module("  Child u(.clk(c),\n`ifdef X\n    .rst(r),\n`endif\n    .d(q));");
        assert_eq!(search(&source, "Child $I(.d($D));").len(), 1);
        assert_eq!(search(&source, "Child $I(.rst($R));").len(), 1);
        let dangling = module("  Child u(.clk(c)\n`ifdef X\n    , .rst(r)\n`endif\n  );");
        assert_eq!(search(&dangling, "Child $I(.rst(r));").len(), 1);
    }

    #[test]
    fn previews_preserve_conditional_compilation() {
        let source = module("Child u(.clk(c)\n`ifdef RESET\n, .rst(r)\n`endif\n);");
        let pattern = "Child $I(.clk($C), .rst($R));";
        assert_eq!(search(&source, pattern).len(), 1);
        assert!(rewrite(&source, pattern, "Kid $I(.clk($C), .rst($R));").is_empty());
        let source = module("Child #(\n`ifdef WIDE\n.W(8)\n`endif\n) u();");
        let pattern = "Child #(.W($W)) $I();";
        assert_eq!(search(&source, pattern).len(), 1);
        assert!(rewrite(&source, pattern, "Kid #(.W($W)) $I();").is_empty());
    }

    #[test]
    fn connection_expressions_distinguish_adjacent_operators() {
        let source = module("Child a(.clk(x && y));\nChild b(.clk(x & &y));");
        assert_eq!(
            search(&source, "Child $I(.clk(x&&y));"),
            ["Child a(.clk(x && y));"]
        );
        assert_eq!(
            search(&source, "Child $I(.clk(x & &y));"),
            ["Child b(.clk(x & &y));"]
        );
    }

    #[test]
    fn expressions_compare_by_token() {
        let source = module(
            "  Child u(.clk(a + b));\n  Child v(.clk(a /* sum */ +\n b));\n  Child w(.clk(a+c));",
        );
        assert_eq!(search(&source, "Child $I(.clk(a+b));").len(), 2);
        assert_eq!(
            search(&source, "Child $I(.clk($S), .rst($S));"),
            Vec::<String>::new()
        );
        let same = module("  Child u(.clk(a + b), .rst(a+b));\n  Child v(.clk(a), .rst(b));");
        assert_eq!(
            search(&same, "Child $I(.clk($S), .rst($S));"),
            ["Child u(.clk(a + b), .rst(a+b));"]
        );
    }

    #[test]
    fn keywords_are_not_instances() {
        let source = module(concat!(
            "  initial foo(.x(y));\n",
            "  function f; return g(.x(y)); endfunction\n",
            "  always_comb bar(.x(y));\n",
            "  Real r(.x(y));"
        ));
        assert_eq!(search(&source, "$M $I(.x($Y));"), ["Real r(.x(y));"]);
    }

    #[test]
    fn function_prototypes_are_not_instances() {
        let source = module(concat!(
            "  function my_t compute(input logic a); endfunction\n",
            "  function automatic my_t compute2(input logic a); return 0; endfunction\n",
            "  function pkg::my_t compute3(); endfunction\n",
            "  extern function my_t#(8) compute4(input logic a);\n",
            "  Child u(.clk(c));"
        ));
        assert_eq!(search(&source, "$M $I();"), ["Child u(.clk(c));"]);
    }

    #[test]
    fn several_named_constraints_match_in_any_order() {
        let source = module("  Child u(.rst(r), .d(q), .clk(c));\n  Child v(.clk(c));");
        assert_eq!(
            search(&source, "Child $I(.clk($C), .rst($R));"),
            ["Child u(.rst(r), .d(q), .clk(c));"]
        );
        assert_eq!(
            search(&source, "Child $I(.$P(c));"),
            ["Child u(.rst(r), .d(q), .clk(c));", "Child v(.clk(c));"]
        );
        assert_eq!(
            search(&source, "Child $I(.$A(c), .$B(r));"),
            ["Child u(.rst(r), .d(q), .clk(c));"]
        );
        assert_eq!(
            search(&source, "Child $I(.clk(c), .clk($X));"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn unconstrained_patterns_match_any_instance() {
        let source =
            module("  Child u(.clk(c));\n  Child w(a, b);\n  Other o(.clk(c));\n  Child #(8) p();");
        assert_eq!(search(&source, "Child $I();").len(), 3);
        assert_eq!(search(&source, "Child $I($$$);").len(), 3);
        assert_eq!(
            search(&source, "Child $I(.clk($C), $$$);"),
            ["Child u(.clk(c));"]
        );
        assert_eq!(search(&source, "$M $I(.clk(c));").len(), 2);
    }

    #[test]
    fn wildcard_connections_are_literal() {
        let source = module("  Child u(.*);\n  Child v(.clk(c), .*);\n  Child w(.clk(c));");
        assert_eq!(search(&source, "Child $I(.*);").len(), 2);
    }

    #[test]
    fn named_parameter_constraints() {
        let source = module(concat!(
            "  Child #(.WIDTH(8), .DEPTH(2)) u(.clk(c));\n",
            "  Child v(.clk(c));\n",
            "  Child #(8) w(.clk(c));\n",
            "  Child #(.WIDTH(4)) x(.clk(c));"
        ));
        assert_eq!(
            search(&source, "Child #(.WIDTH($W)) $I(.clk($C));").len(),
            2
        );
        assert_eq!(
            search(&source, "Child #(.WIDTH(8)) $I(.clk($C));"),
            ["Child #(.WIDTH(8), .DEPTH(2)) u(.clk(c));"]
        );
        assert_eq!(search(&source, "Child #(.DEPTH($D)) $I();").len(), 1);
    }

    #[test]
    fn instances_inside_interfaces_and_outside_containers() {
        let source = "Child stray(.clk(c));\ninterface Bus; Child u(.clk(c)); endinterface\nmodule M; Child v(.clk(c)); endmodule\n";
        assert_eq!(search(source, "Child $I(.clk(c));").len(), 2);
    }

    #[test]
    fn rewrites_require_a_fully_described_single_instance() {
        let source = module(concat!(
            "  Child u(.rst(r), .clk(c));\n",
            "  Child v(.clk(c), .rst(r), .d(q));\n",
            "  Child a(.clk(c), .rst(r)), b(.clk(c), .rst(r));\n",
            "  Child #(.W(1)) p(.clk(c), .rst(r));\n",
            "  Child arr[1:0](.clk(c), .rst(r));"
        ));
        assert_eq!(
            rewrite(
                &source,
                "Child $I(.clk($C), .rst($R));",
                "Child $I(.clock($C), .reset($R));"
            ),
            ["Child u(.clock(c), .reset(r));"]
        );
        assert_eq!(
            rewrite(
                &source,
                "Child #(.W($W)) $I(.clk($C), .rst($R));",
                "Child #(.WIDTH($W)) $I(.clk($C), .rst($R));"
            ),
            ["Child #(.WIDTH(1)) p(.clk(c), .rst(r));"]
        );
        assert_eq!(
            rewrite(&source, "Child $I(.clk($C), $$$);", "Kid $I(.clk($C));"),
            Vec::<String>::new()
        );
        assert_eq!(
            rewrite(&module("  Child u(.*);"), "Child $I(.*);", "Kid $I(.*);"),
            ["Kid u(.*);"]
        );
    }

    #[test]
    fn pattern_errors_name_the_missing_capability() {
        let files = vec![("a.sv".to_owned(), module("  Child u(.clk(c));"))];
        let run = |pattern: &str, replacement: Option<&str>| {
            matches(&files, pattern, replacement, 100, &AtomicBool::new(false))
                .err()
                .unwrap()
        };
        assert!(run("Child #(8) $I();", None).contains("named"));
        assert!(run("Child $I(a, b);", None).contains("named"));
        assert!(run("Child $I[1:0]();", None).contains("array"));
        assert!(run("Child a(), b();", None).contains("one instance"));
        assert!(run("always @(posedge clk) q <= d;", None).contains("module instance"));
        assert!(run("Child $I(.clk($C));", Some("Child $I(.clk($D));")).contains("metavariable"));
        assert!(run("Child $I(.clk($C));", Some("Child $I($$$);")).contains("$$$"));
    }
}
