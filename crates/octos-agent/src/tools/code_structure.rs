//! Code structure analysis tool using tree-sitter for AST parsing.
//!
//! Extracts functions, structs/classes, imports, and constants from source files.
//! Supports Rust, Python, JavaScript, and TypeScript.

use std::path::PathBuf;

use async_trait::async_trait;
use eyre::Result;
use serde::Deserialize;

use super::{Tool, ToolResult};

/// Tool that extracts code structure (symbols) from source files via AST parsing.
pub struct CodeStructureTool {
    working_dir: PathBuf,
}

impl CodeStructureTool {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            working_dir: cwd.into(),
        }
    }
}

#[derive(Deserialize)]
struct CodeStructureArgs {
    path: String,
    #[serde(default)]
    language: Option<String>,
}

#[async_trait]
impl Tool for CodeStructureTool {
    fn name(&self) -> &str {
        "code_structure"
    }

    fn description(&self) -> &str {
        "Analyze code structure: extract functions, structs/classes, imports, and constants from a source file using AST parsing. Supports Rust, Python, JavaScript, TypeScript."
    }

    fn tags(&self) -> &[&str] {
        &["code", "search"]
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the source file (relative to working directory)"
                },
                "language": {
                    "type": "string",
                    "enum": ["rust", "python", "javascript", "typescript"],
                    "description": "Language (auto-detected from extension if omitted)"
                }
            },
            "required": ["path"]
        })
    }

    async fn execute(&self, args: &serde_json::Value) -> Result<ToolResult> {
        let args: CodeStructureArgs = serde_json::from_value(args.clone())
            .map_err(|e| eyre::eyre!("invalid arguments: {e}"))?;

        let resolved = super::resolve_path(&self.working_dir, &args.path)?;

        // Reject files too large for parsing (1 MB limit)
        const MAX_PARSE_SIZE: u64 = 1_048_576;
        let meta = tokio::fs::metadata(&resolved)
            .await
            .map_err(|e| eyre::eyre!("failed to stat file '{}': {e}", args.path))?;
        if meta.len() > MAX_PARSE_SIZE {
            return Ok(ToolResult::fail(format!(
                "file too large for parsing: {} bytes (max 1 MB)",
                meta.len()
            )));
        }

        // Read file (O_NOFOLLOW atomically rejects symlinks)
        let content = match super::read_no_follow(&resolved).await {
            Ok(c) => c,
            Err(e) => return Ok(super::file_io_error(e, &args.path)),
        };

        let lang = args
            .language
            .as_deref()
            .or_else(|| detect_language(&args.path))
            .ok_or_else(|| {
                eyre::eyre!(
                    "cannot detect language for '{}'. Specify 'language' explicitly.",
                    args.path
                )
            })?
            .to_string();

        match parse_structure(&content, &lang) {
            Ok(structure) => Ok(ToolResult::ok(serde_json::to_string_pretty(&structure)?)),
            Err(e) => Ok(ToolResult::fail(format!("parse error: {e}"))),
        }
    }
}

/// Detect language from file extension.
fn detect_language(path: &str) -> Option<&str> {
    let ext = path.rsplit('.').next()?;
    match ext {
        "rs" => Some("rust"),
        "py" | "pyi" => Some("python"),
        "js" | "jsx" | "mjs" => Some("javascript"),
        "ts" => Some("typescript"),
        "tsx" => Some("tsx"),
        _ => None,
    }
}

#[derive(Default)]
struct SymbolBuckets {
    functions: Vec<serde_json::Value>,
    structs: Vec<serde_json::Value>,
    imports: Vec<serde_json::Value>,
    classes: Vec<serde_json::Value>,
    constants: Vec<serde_json::Value>,
}

impl SymbolBuckets {
    fn push_named(&mut self, bucket: &str, name: String, line: usize, kind: Option<&str>) {
        let mut obj = serde_json::json!({"name": name, "line": line});
        if let Some(k) = kind {
            obj["kind"] = serde_json::json!(k);
        }
        match bucket {
            "struct" => self.structs.push(obj),
            "class" => self.classes.push(obj),
            _ => self.constants.push(obj),
        }
    }

    fn collect(&mut self, node: tree_sitter::Node, source: &[u8], language: &str) {
        let kind = node.kind();
        let line = node.start_position().row + 1;

        match language {
            "rust" => match kind {
                "function_item" | "function_signature_item" => {
                    if let Some(name) = child_text(&node, "name", source) {
                        let params = child_text(&node, "parameters", source).unwrap_or_default();
                        let ret = child_by_kind(&node, "type")
                            .and_then(|n| node_text(&n, source))
                            .unwrap_or_default();
                        self.functions.push(serde_json::json!({
                            "name": name, "line": line, "params": params, "return": ret
                        }));
                    }
                }
                "struct_item" => {
                    if let Some(name) = child_text(&node, "name", source) {
                        let fields = collect_field_names(&node, source);
                        self.structs.push(serde_json::json!({
                            "name": name, "line": line, "fields": fields
                        }));
                    }
                }
                "enum_item" => {
                    if let Some(name) = child_text(&node, "name", source) {
                        self.push_named("struct", name, line, Some("enum"));
                    }
                }
                "use_declaration" => {
                    if let Some(text) = node_text(&node, source) {
                        self.imports.push(serde_json::json!(text));
                    }
                }
                "const_item" | "static_item" => {
                    if let Some(name) = child_text(&node, "name", source) {
                        self.push_named("const", name, line, None);
                    }
                }
                "impl_item" => {
                    if let Some(name) =
                        child_by_kind(&node, "type_identifier").and_then(|n| node_text(&n, source))
                    {
                        self.push_named("struct", name, line, Some("impl"));
                    }
                }
                _ => {}
            },
            "python" => match kind {
                "function_definition" => {
                    if let Some(name) = child_text(&node, "name", source) {
                        let params = child_text(&node, "parameters", source).unwrap_or_default();
                        self.functions.push(serde_json::json!({
                            "name": name, "line": line, "params": params
                        }));
                    }
                }
                "class_definition" => {
                    if let Some(name) = child_text(&node, "name", source) {
                        self.push_named("class", name, line, None);
                    }
                }
                "import_statement" | "import_from_statement" => {
                    if let Some(text) = node_text(&node, source) {
                        self.imports.push(serde_json::json!(text));
                    }
                }
                _ => {}
            },
            "javascript" | "typescript" | "tsx" => match kind {
                "function_declaration" | "method_definition" | "arrow_function" => {
                    // Arrow function name extraction: handles `const f = () => {}`
                    // via variable_declarator parent. Does not cover property
                    // assignments like `obj.method = () => {}`.
                    let name = child_text(&node, "name", source)
                        .or_else(|| {
                            node.parent()
                                .filter(|p| p.kind() == "variable_declarator")
                                .and_then(|p| child_text(&p, "name", source))
                        })
                        .unwrap_or_else(|| "<anonymous>".to_string());
                    let params = child_text(&node, "parameters", source)
                        .or_else(|| child_text(&node, "formal_parameters", source))
                        .unwrap_or_default();
                    self.functions.push(serde_json::json!({
                        "name": name, "line": line, "params": params
                    }));
                }
                "class_declaration" => {
                    if let Some(name) = child_text(&node, "name", source) {
                        self.push_named("class", name, line, None);
                    }
                }
                // TypeScript-specific: interfaces, type aliases, enums
                "interface_declaration" | "type_alias_declaration" | "enum_declaration" => {
                    if let Some(name) = child_text(&node, "name", source) {
                        let tag = match kind {
                            "interface_declaration" => "interface",
                            "type_alias_declaration" => "type",
                            _ => "enum",
                        };
                        self.push_named("struct", name, line, Some(tag));
                    }
                }
                "import_statement" => {
                    if let Some(text) = node_text(&node, source) {
                        self.imports.push(serde_json::json!(text));
                    }
                }
                _ => {}
            },
            _ => {}
        }

        // Recurse into children
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.collect(child, source, language);
        }
    }
}

/// Parse source code and extract structural information.
fn parse_structure(source: &str, language: &str) -> Result<serde_json::Value> {
    let mut parser = tree_sitter::Parser::new();

    let ts_language = match language {
        "rust" => tree_sitter_rust::LANGUAGE,
        "python" => tree_sitter_python::LANGUAGE,
        "javascript" => tree_sitter_javascript::LANGUAGE,
        "typescript" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX,
        other => eyre::bail!("unsupported language: {other}"),
    };

    parser
        .set_language(&ts_language.into())
        .map_err(|e| eyre::eyre!("failed to set language: {e}"))?;

    let tree = parser
        .parse(source, None)
        .ok_or_else(|| eyre::eyre!("failed to parse source"))?;

    let mut symbols = SymbolBuckets::default();
    symbols.collect(tree.root_node(), source.as_bytes(), language);

    Ok(serde_json::json!({
        "language": language,
        "functions": symbols.functions,
        "structs": symbols.structs,
        "imports": symbols.imports,
        "classes": symbols.classes,
        "constants": symbols.constants,
    }))
}

/// Get text of a named child field.
fn child_text(node: &tree_sitter::Node, field: &str, source: &[u8]) -> Option<String> {
    node.child_by_field_name(field)
        .and_then(|n| n.utf8_text(source).ok().map(String::from))
}

/// Get text of a node.
fn node_text(node: &tree_sitter::Node, source: &[u8]) -> Option<String> {
    node.utf8_text(source).ok().map(String::from)
}

/// Find first child with given kind.
fn child_by_kind<'a>(node: &tree_sitter::Node<'a>, kind: &str) -> Option<tree_sitter::Node<'a>> {
    let mut cursor = node.walk();
    node.children(&mut cursor).find(|c| c.kind() == kind)
}

/// Collect field names from a struct body.
fn collect_field_names(node: &tree_sitter::Node, source: &[u8]) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "field_declaration_list" {
            let mut inner = child.walk();
            for field_node in child.children(&mut inner) {
                if field_node.kind() == "field_declaration" {
                    if let Some(name) = child_text(&field_node, "name", source) {
                        fields.push(name);
                    }
                }
            }
        }
    }
    fields
}
