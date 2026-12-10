//! Comment- and string-aware SystemVerilog / Verilog top-level declaration and
//! dependency (`include` / `import`) scanner.
//!
//! Shared by both `inspect_hardware` and `ahi-ip`'s global-namespace collision
//! guard.

use serde::{Deserialize, Serialize};

/// Kind of top-level SystemVerilog design unit occupying the compilation-unit
/// or global namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SvUnitKind {
    Module,
    Package,
    Interface,
    Program,
    Checker,
}

impl SvUnitKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Module => "module",
            Self::Package => "package",
            Self::Interface => "interface",
            Self::Program => "program",
            Self::Checker => "checker",
        }
    }
}

/// One top-level design unit discovered in a Verilog/SystemVerilog source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SvUnit {
    pub kind: SvUnitKind,
    pub name: String,
    pub line: usize,
    pub parameters: Vec<String>,
}

/// Summary of declarations, includes, and package imports in one SV/Verilog file.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SvScanResult {
    pub units: Vec<SvUnit>,
    pub includes: Vec<String>,
    pub imports: Vec<String>,
}

#[derive(Debug, Clone)]
struct Token {
    text: String,
    line: usize,
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// Tokenize Verilog/SystemVerilog while stripping `//` and `/* ... */` comments
/// and preserving string literals and `` `include `` directives.
fn tokenize(source: &str) -> (Vec<Token>, Vec<String>) {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut includes = Vec::new();
    let mut i = 0usize;
    let mut line = 1usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Single-line comment
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    line += 1;
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        // String literal
        if b == b'"' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'"' {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'\n' {
                    line += 1;
                }
                i += 1;
            }
            i = (i + 1).min(bytes.len());
            tokens.push(Token {
                text: source[start..i].to_owned(),
                line,
            });
            continue;
        }
        // Preprocessor directive (`include, `define, etc.)
        if b == b'`' {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let directive = &source[start..i];
            if directive == "`include" {
                // Skip horizontal whitespace and extract "..." or <...>
                while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                    i += 1;
                }
                if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'<') {
                    let close = if bytes[i] == b'"' { b'"' } else { b'>' };
                    i += 1;
                    let inc_start = i;
                    while i < bytes.len() && bytes[i] != close && bytes[i] != b'\n' {
                        i += 1;
                    }
                    let inc = source[inc_start..i].trim();
                    if !inc.is_empty() {
                        includes.push(inc.to_owned());
                    }
                    if i < bytes.len() && bytes[i] == close {
                        i += 1;
                    }
                }
            } else {
                tokens.push(Token {
                    text: directive.to_owned(),
                    line,
                });
            }
            continue;
        }
        // Escaped identifier (\foo )
        if b == b'\\' {
            let start = i;
            i += 1;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            tokens.push(Token {
                text: source[start..i].to_owned(),
                line,
            });
            continue;
        }
        // Identifier or keyword
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            tokens.push(Token {
                text: source[start..i].to_owned(),
                line,
            });
            continue;
        }
        // Two-char punctuation (`::`, `#(` handled as `#` + `(`)
        if b == b':' && i + 1 < bytes.len() && bytes[i + 1] == b':' {
            tokens.push(Token {
                text: "::".to_owned(),
                line,
            });
            i += 2;
            continue;
        }
        // Single-char punctuation
        tokens.push(Token {
            text: (b as char).to_string(),
            line,
        });
        i += 1;
    }

    (tokens, includes)
}

fn is_valid_sv_ident(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    if s.starts_with('\\') {
        return s.len() > 1;
    }
    let bytes = s.as_bytes();
    is_ident_start(bytes[0]) && bytes[1..].iter().all(|&b| is_ident_char(b))
}

/// Scan a Verilog or SystemVerilog source file for top-level design units,
/// parameter names, `` `include `` headers, and `import pkg::...` references.
pub fn scan_sv_source(source: &str) -> SvScanResult {
    let (tokens, includes) = tokenize(source);
    let mut units = Vec::new();
    let mut imports = Vec::new();

    let mut i = 0usize;
    let mut nesting = 0usize;
    let mut in_extern = false;

    while i < tokens.len() {
        let tok = tokens[i].text.as_str();
        if tok == "extern" {
            in_extern = true;
            i += 1;
            continue;
        }
        if tok == ";" {
            in_extern = false;
            i += 1;
            continue;
        }

        // Package import statements: `import pkg::sym;` or `import pkg::*;`
        if tok == "import" {
            let mut j = i + 1;
            while j < tokens.len() && tokens[j].text != ";" {
                if j + 2 < tokens.len()
                    && tokens[j + 1].text == "::"
                    && is_valid_sv_ident(&tokens[j].text)
                {
                    let pkg = &tokens[j].text;
                    if !imports.contains(pkg) {
                        imports.push(pkg.clone());
                    }
                    j += 3;
                } else {
                    j += 1;
                }
            }
            i = j + 1;
            continue;
        }

        // End of design unit decrements nesting
        if matches!(
            tok,
            "endmodule" | "endpackage" | "endinterface" | "endprogram" | "endchecker"
        ) {
            nesting = nesting.saturating_sub(1);
            in_extern = false;
            i += 1;
            continue;
        }

        let unit_kind = match tok {
            "module" | "macromodule" => Some(SvUnitKind::Module),
            "package" => Some(SvUnitKind::Package),
            "interface" => {
                // Distinguish `interface class` or `virtual interface` from top-level `interface foo`.
                let prev = i.checked_sub(1).and_then(|p| tokens.get(p));
                let next = tokens.get(i + 1);
                if prev.is_some_and(|p| p.text == "virtual")
                    || next.is_some_and(|n| n.text == "class")
                {
                    None
                } else {
                    Some(SvUnitKind::Interface)
                }
            }
            "program" => Some(SvUnitKind::Program),
            "checker" => Some(SvUnitKind::Checker),
            _ => None,
        };

        if let Some(kind) = unit_kind {
            if in_extern {
                in_extern = false;
                i += 1;
                continue;
            }
            let decl_line = tokens[i].line;
            let mut name_idx = i + 1;
            // Skip optional lifetime qualifier (`automatic` | `static`)
            if tokens
                .get(name_idx)
                .is_some_and(|t| matches!(t.text.as_str(), "automatic" | "static"))
            {
                name_idx += 1;
            }
            if let Some(name_tok) = tokens.get(name_idx) {
                if is_valid_sv_ident(&name_tok.text)
                    && !matches!(
                        name_tok.text.as_str(),
                        "import" | "export" | "parameter" | "localparam"
                    )
                {
                    let mut parameters = Vec::new();
                    // Check for ANSI parameter list `#( ... )` immediately after name (or after `import ...;`).
                    let mut scan = name_idx + 1;
                    while scan < tokens.len() && tokens[scan].text == "import" {
                        while scan < tokens.len() && tokens[scan].text != ";" {
                            scan += 1;
                        }
                        scan += 1;
                    }
                    if tokens.get(scan).is_some_and(|t| t.text == "#")
                        && tokens.get(scan + 1).is_some_and(|t| t.text == "(")
                    {
                        parameters = extract_ansi_params(&tokens, scan + 2);
                    }
                    if nesting == 0 {
                        units.push(SvUnit {
                            kind,
                            name: name_tok.text.clone(),
                            line: decl_line,
                            parameters,
                        });
                    }
                    nesting += 1;
                    i = name_idx + 1;
                    continue;
                }
            }
        }
        i += 1;
    }

    SvScanResult {
        units,
        includes,
        imports,
    }
}

fn extract_ansi_params(tokens: &[Token], start: usize) -> Vec<String> {
    let mut params = Vec::new();
    let mut depth = 1usize;
    let mut i = start;
    let mut last_ident: Option<String> = None;
    let mut seen_eq = false;

    while i < tokens.len() && depth > 0 {
        let t = tokens[i].text.as_str();
        match t {
            "(" => depth += 1,
            ")" => {
                depth -= 1;
                if depth == 0 {
                    if let Some(name) = last_ident.take() {
                        params.push(name);
                    }
                    break;
                }
            }
            "," if depth == 1 => {
                if let Some(name) = last_ident.take() {
                    params.push(name);
                }
                seen_eq = false;
            }
            "=" if depth == 1 => {
                seen_eq = true;
            }
            _ if depth == 1
                && !seen_eq
                && is_valid_sv_ident(t)
                && !matches!(
                    t,
                    "parameter"
                        | "localparam"
                        | "type"
                        | "int"
                        | "integer"
                        | "logic"
                        | "bit"
                        | "reg"
                        | "wire"
                        | "signed"
                        | "unsigned"
                        | "string"
                        | "real"
                        | "shortint"
                        | "longint"
                        | "byte"
                ) =>
            {
                last_ident = Some(t.to_owned());
            }
            _ => {}
        }
        i += 1;
    }
    params
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_sv_modules_packages_interfaces_and_ignores_comments() {
        let src = r#"
// module commented_out(); endmodule
/* package also_commented; endpackage */
`include "dsp_defs.svh"
package dsp_pkg;
  typedef logic [15:0] sample_t;
endpackage

interface axis_if #(parameter int DATA_W = 32);
  logic tvalid;
endinterface

module fir_filter
  import dsp_pkg::*;
#(
  parameter int TAPS = 16,
  parameter int WIDTH = 16
) (
  input logic clk
);
endmodule
"#;
        let res = scan_sv_source(src);
        assert_eq!(res.includes, vec!["dsp_defs.svh"]);
        assert_eq!(res.imports, vec!["dsp_pkg"]);
        assert_eq!(res.units.len(), 3);
        assert_eq!(res.units[0].kind, SvUnitKind::Package);
        assert_eq!(res.units[0].name, "dsp_pkg");
        assert_eq!(res.units[1].kind, SvUnitKind::Interface);
        assert_eq!(res.units[1].name, "axis_if");
        assert_eq!(res.units[1].parameters, vec!["DATA_W"]);
        assert_eq!(res.units[2].kind, SvUnitKind::Module);
        assert_eq!(res.units[2].name, "fir_filter");
        assert_eq!(res.units[2].parameters, vec!["TAPS", "WIDTH"]);
    }
}
