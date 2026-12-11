use super::super::OutlineDeclaration;
use crate::tools::native_symbols::Node;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub(super) fn declarations(
    tree: &Node,
    files: &HashMap<PathBuf, String>,
    text: &[u8],
    source: &str,
    reported: &str,
    symbol: Option<&str>,
) -> (Vec<OutlineDeclaration>, Vec<Value>) {
    let mut starts = vec![0];
    starts.extend(
        text.iter()
            .enumerate()
            .filter(|(_, b)| **b == b'\n')
            .map(|(i, _)| i + 1),
    );
    let mut index = Outline {
        reported_source: reported,
        source,
        files,
        current: None,
        contexts: HashMap::new(),
        starts,
        declarations: Vec::new(),
        definitions: Vec::new(),
        symbol: symbol.unwrap_or(""),
    };
    index.collect(tree, None);
    (index.declarations, index.definitions)
}

struct Outline<'a> {
    source: &'a str,
    reported_source: &'a str,
    files: &'a HashMap<PathBuf, String>,
    current: Option<&'a str>,
    contexts: HashMap<String, String>,
    starts: Vec<usize>,
    declarations: Vec<OutlineDeclaration>,
    definitions: Vec<Value>,
    symbol: &'a str,
}

impl Outline<'_> {
    fn line(&mut self, location: &Value) -> Option<usize> {
        if let Some(file) = location["file"].as_str() {
            self.current = self.files.get(Path::new(file)).map(String::as_str);
        }
        if self.current != Some(self.source) {
            return None;
        }
        let offset = usize::try_from(location["offset"].as_u64()?).ok()?;
        Some(self.starts.partition_point(|start| *start <= offset))
    }

    fn collect(&mut self, node: &Node, parent: Option<&str>) {
        let named_line = self.line(&node.loc);
        let start = self.line(&node.range["begin"]);
        let end = self.line(&node.range["end"]);
        let kind = match node.kind.as_str() {
            "NamespaceDecl" => Some("namespace"),
            "RecordDecl" | "CXXRecordDecl" => Some("record"),
            "EnumDecl" => Some("enum"),
            "EnumConstantDecl" => Some("enumerator"),
            "FieldDecl" => Some("field"),
            "TypedefDecl" | "TypeAliasDecl" => Some("type"),
            "FunctionDecl" => Some("function"),
            "CXXMethodDecl" => Some("method"),
            "CXXConstructorDecl" => Some("constructor"),
            "CXXDestructorDecl" => Some("destructor"),
            _ => None,
        };
        let enclosing = node
            .parent_decl_context_id
            .as_ref()
            .and_then(|id| self.contexts.get(id))
            .cloned();
        let parent = enclosing.as_deref().or(parent);
        let qualified = kind
            .zip(node.name.as_ref())
            .filter(|_| !node.is_implicit)
            .map(|(_, name)| {
                parent
                    .map(|scope| format!("{scope}::{name}"))
                    .unwrap_or_else(|| name.clone())
            });
        if matches!(kind, Some("namespace" | "record" | "enum")) {
            if let (Some(id), Some(scope)) = (&node.id, &qualified) {
                self.contexts.insert(id.clone(), scope.clone());
            }
        }
        if let (Some(kind), Some(name), Some(line), Some(start), Some(end)) =
            (kind, &node.name, named_line, start, end)
        {
            if !node.is_implicit {
                if self.symbol.is_empty() {
                    self.declarations.push(OutlineDeclaration {
                        kind: kind.to_owned(),
                        name: name.clone(),
                        parent: parent.map(str::to_owned),
                        module: None,
                        path: self.reported_source.to_owned(),
                        start_line: start,
                        end_line: end,
                    });
                }
                if kind == "function"
                    && node.storage_class.as_deref() != Some("static")
                    && (node.mangled_name.as_deref() == Some(self.symbol)
                        || (self.symbol == "main" && name == "main" && parent.is_none()))
                    && node.inner.iter().any(|child| child.kind == "CompoundStmt")
                {
                    self.definitions.push(json!({"kind":"function","path":self.reported_source,"line":line,"name":name,"start_line":start,"end_line":end}));
                }
            }
        }
        for child in &node.inner {
            self.collect(child, qualified.as_deref().or(parent));
        }
    }
}
