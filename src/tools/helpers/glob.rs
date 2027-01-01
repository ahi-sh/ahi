//! Deterministic glob matching for file names and workspace-relative paths.
//!
//! Syntax: `*` matches within one path component, `**` matches across
//! components, `?` matches one character, `[abc]` and `[a-z]` match a class,
//! `[!abc]` negates it, and `\` escapes the next character. A pattern that
//! contains `/` is anchored to the path it is matched against; a pattern
//! without `/` matches the final component at any depth, as `fd` and
//! `.gitignore` do.

use regex::Regex;

#[derive(Debug, Clone)]
enum Matcher {
    /// Exact literal match (all metacharacters absent or escaped).
    Exact(String),
    /// Single leading `*` followed by a literal suffix (e.g. `*.rs`).
    Suffix(String),
    /// Literal prefix followed by a single trailing `*` (e.g. `test_*`).
    Prefix(String),
    /// General glob compiled to a regex.
    Regex(Regex),
}

impl PartialEq for Matcher {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Exact(a), Self::Exact(b))
            | (Self::Suffix(a), Self::Suffix(b))
            | (Self::Prefix(a), Self::Prefix(b)) => a == b,
            (Self::Regex(a), Self::Regex(b)) => a.as_str() == b.as_str(),
            _ => false,
        }
    }
}

impl Eq for Matcher {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tools) struct Glob {
    matcher: Matcher,
    anchored: bool,
}

impl Glob {
    /// `None` when the pattern is empty, longer than 256 bytes, or malformed.
    pub(in crate::tools) fn new(pattern: &str) -> Option<Self> {
        if pattern.is_empty() || pattern.len() > 256 {
            return None;
        }
        let anchored = pattern.contains('/');
        let source = pattern.trim_start_matches('/');
        let matcher = if let Some(fast) = try_fast_matcher(source) {
            fast
        } else {
            Matcher::Regex(Regex::new(&format!("^{}$", translate(source)?)).ok()?)
        };
        Some(Self { matcher, anchored })
    }

    /// Match a `/`-separated relative path. Unanchored patterns test the
    /// final component only.
    pub(in crate::tools) fn matches(&self, relative: &str) -> bool {
        let target = if self.anchored {
            relative
        } else {
            relative.rsplit('/').next().unwrap_or(relative)
        };
        match &self.matcher {
            Matcher::Exact(lit) => target == lit,
            Matcher::Suffix(suffix) => target
                .strip_suffix(suffix.as_str())
                .is_some_and(|head| !self.anchored || !head.contains('/')),
            Matcher::Prefix(prefix) => target
                .strip_prefix(prefix.as_str())
                .is_some_and(|tail| !self.anchored || !tail.contains('/')),
            Matcher::Regex(regex) => regex.is_match(target),
        }
    }
}

/// Recognize common literal, `*.ext`, and `prefix*` globs without invoking the
/// regex engine. Returns `None` for malformed patterns (so `translate` still
/// rejects them) and for patterns needing general glob semantics.
fn try_fast_matcher(source: &str) -> Option<Matcher> {
    let mut literal = String::with_capacity(source.len());
    let mut chars = source.chars().peekable();
    let mut leading_star = false;
    let mut trailing_star = false;
    let mut saw_content = false;

    while let Some(ch) = chars.next() {
        match ch {
            '*' => {
                // `**` or multiple `*` falls back to regex.
                if chars.peek() == Some(&'*') {
                    return None;
                }
                if !saw_content && !leading_star {
                    leading_star = true;
                } else if chars.peek().is_none() && !leading_star && !trailing_star {
                    trailing_star = true;
                } else {
                    return None;
                }
            }
            '?' | '[' => return None,
            '\\' => {
                let next = chars.next()?;
                literal.push(next);
                saw_content = true;
            }
            other => {
                literal.push(other);
                saw_content = true;
            }
        }
    }

    if leading_star {
        Some(Matcher::Suffix(literal))
    } else if trailing_star {
        Some(Matcher::Prefix(literal))
    } else {
        Some(Matcher::Exact(literal))
    }
}

fn translate(pattern: &str) -> Option<String> {
    let mut out = String::with_capacity(pattern.len() * 2);
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if chars.get(i + 1) == Some(&'*') {
                    // `**/` matches zero or more whole components; a bare
                    // `**` matches anything including `/`.
                    if chars.get(i + 2) == Some(&'/') {
                        out.push_str("(?:[^/]*/)*");
                        i += 3;
                    } else {
                        out.push_str(".*");
                        i += 2;
                    }
                } else {
                    out.push_str("[^/]*");
                    i += 1;
                }
            }
            '?' => {
                out.push_str("[^/]");
                i += 1;
            }
            '[' => {
                let close = chars[i + 1..].iter().position(|c| *c == ']')? + i + 1;
                let mut class = String::from("[");
                let mut j = i + 1;
                if chars.get(j) == Some(&'!') {
                    class.push('^');
                    j += 1;
                }
                for c in &chars[j..close] {
                    match c {
                        '\\' | '^' | '[' | ']' => {
                            class.push('\\');
                            class.push(*c);
                        }
                        other => class.push(*other),
                    }
                }
                class.push(']');
                out.push_str(&class);
                i = close + 1;
            }
            '\\' => {
                let next = *chars.get(i + 1)?;
                out.push_str(&regex::escape(&next.to_string()));
                i += 2;
            }
            other => {
                out.push_str(&regex::escape(&other.to_string()));
                i += 1;
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_at_any_depth_and_paths_are_anchored() {
        let rs = Glob::new("*.rs").unwrap();
        assert!(rs.matches("main.rs"));
        assert!(rs.matches("src/deep/main.rs"));
        assert!(!rs.matches("src/main.rs.bak"));
        let under_src = Glob::new("src/**/*.rs").unwrap();
        assert!(under_src.matches("src/main.rs"));
        assert!(under_src.matches("src/a/b/c.rs"));
        assert!(!under_src.matches("tests/main.rs"));
        let one_level = Glob::new("src/*.rs").unwrap();
        assert!(one_level.matches("src/main.rs"));
        assert!(!one_level.matches("src/a/main.rs"));
        let question = Glob::new("f?.txt").unwrap();
        assert!(question.matches("f1.txt"));
        assert!(!question.matches("f10.txt"));
        let class = Glob::new("[a-c]*.md").unwrap();
        assert!(class.matches("b.md"));
        assert!(!class.matches("d.md"));
        let negated = Glob::new("[!.]*").unwrap();
        assert!(negated.matches("visible"));
        assert!(!negated.matches(".hidden"));
        let escaped = Glob::new("a\\*b").unwrap();
        assert!(escaped.matches("a*b"));
        assert!(!escaped.matches("axb"));
        let dot = Glob::new("a.b").unwrap();
        assert!(!dot.matches("axb"));
        // Anchored suffix/prefix fast paths must not cross `/`.
        let root_rs = Glob::new("/*.rs").unwrap();
        assert!(root_rs.matches("main.rs"));
        assert!(!root_rs.matches("src/main.rs"));
        let docs_prefix = Glob::new("/docs/foo*").unwrap();
        assert!(docs_prefix.matches("docs/foobar"));
        assert!(!docs_prefix.matches("docs/foo/bar"));
        let bare_prefix = Glob::new("test_*").unwrap();
        assert!(bare_prefix.matches("src/test_one.rs"));
        assert!(!bare_prefix.matches("src/my_test_one.rs"));
        let exact = Glob::new("target").unwrap();
        assert!(exact.matches("a/b/target"));
        assert!(!exact.matches("a/b/target2"));
    }

    #[test]
    fn malformed_and_oversized_patterns_are_refused() {
        assert!(Glob::new("").is_none());
        assert!(Glob::new("[abc").is_none());
        assert!(Glob::new("trailing\\").is_none());
        assert!(Glob::new(&"a".repeat(257)).is_none());
    }
}
