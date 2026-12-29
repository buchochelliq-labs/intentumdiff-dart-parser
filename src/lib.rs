//! Dart parser plugin — full-parse mode.
//!
//! Handles `.dart` files.
//! Uses tree-sitter-dart directly (no Python grammar package needed).

use intentumdiff_plugin_sdk::ts_convert::{convert_ts_direct, TsDirectHooks};
use intentumdiff_plugin_sdk::tree::{SemanticNode, SemanticNodeBuilder};

wit_bindgen::generate!({
    path: "wit/plugin.wit",
    world: "parser-plugin",
});

use crate::exports::intentdiff::plugin::parser::ExamplePair;
use crate::exports::intentdiff::plugin::parser::Guest;
use crate::exports::intentdiff::plugin::parser::LanguageInfoRecord;
use crate::exports::intentdiff::plugin::parser::ParserMode;

const PLUGIN_METADATA: &str = include_str!("../plugin_metadata.info");

fn language_info_for(ids: Vec<String>) -> Vec<LanguageInfoRecord> {
    let metadata = intentumdiff_plugin_sdk::metadata::parse_plugin_metadata(PLUGIN_METADATA);
    ids.into_iter()
        .map(|language_id| {
            let info = metadata.language_or_default(&language_id);
            LanguageInfoRecord {
                language_id: info.language_id,
                language_name: info.language_name,
                language_short_name: info.language_short_name,
                monaco_language: info.monaco_language,
                default_filename: info.default_filename,
                language_file_extensions: info.language_file_extensions,
                author: metadata.author().to_string(),
                plugin_version: metadata.plugin_version().to_string(),
                last_updated: metadata.last_updated().to_string(),
            }
        })
        .collect()
}
struct DartParser;

const TRIVIA: &[&str] = &["comment", "documentation_comment", "whitespace"];

const SEMANTIC_TYPES: &[&str] = &[
    // Root
    "program",
    // Type declarations
    "class_definition",
    "mixin_declaration",
    "extension_declaration",
    "extension_type_declaration",
    "enum_declaration",
    // Members
    "function_signature",
    "constructor_signature",
    "method_signature",
    "getter_signature",
    "setter_signature",
    "function_body",
    // Variables
    "variable_declaration",
    "initialized_variable_definition",
    "late_initialized_variable_definition",
    "static_final_declaration",
    // Imports / library
    "import_or_export",
    "library_name",
    "part_directive",
    // Statements
    "local_variable_declaration",
    "expression_statement",
    "if_statement",
    "for_statement",
    "while_statement",
    "do_statement",
    "switch_statement",
    "switch_case",
    "default_case",
    "try_statement",
    "catch_clause",
    "finally_clause",
    "return_statement",
    "throw_expression",
    "assert_statement",
    "break_statement",
    "continue_statement",
    "yield_statement",
    "rethrow_statement",
    // Expressions
    "assignment_expression",
    "method_invocation",
    "function_expression",
    "function_expression_body",
    "cascade_section",
    "conditional_expression",
    "string_literal",
    // Real tree-sitter-dart literal kinds (issue #21 kind drift: the grammar emits
    // decimal_integer_literal etc., NOT integer_literal — a changed number pruned from the
    // tree made `return x + 1` -> `return x + 2` hash tree-identical and the edit invisible)
    "string_literal_double_quotes",
    "string_literal_single_quotes",
    "string_literal_double_quotes_multiple",
    "string_literal_single_quotes_multiple",
    "raw_string_literal_double_quotes",
    "raw_string_literal_single_quotes",
    // `$name` / `${expr}` inside a string: the parser's evidence that the string interpolates,
    // so "Hello, " + name -> "Hello, $name!" can be named as an interpolation rewrite.
    "template_substitution",
    "decimal_integer_literal",
    "hex_integer_literal",
    "decimal_floating_point_literal",
    "list_literal",
    "set_or_map_literal",
    "record_literal",
    "symbol_literal",
    "true",
    "false",
    "integer_literal",
    "boolean_literal",
    "null_literal",
    "identifier",
    "type_identifier",
];

fn is_semantic(node_type: &str) -> bool {
    SEMANTIC_TYPES.contains(&node_type)
}

fn is_class_like(node_type: &str) -> bool {
    matches!(
        node_type,
        "class_definition"
            | "class_declaration"
            | "mixin_declaration"
            | "extension_declaration"
            | "extension_type_declaration"
            | "enum_declaration"
    )
}

fn is_method_like(node_type: &str) -> bool {
    matches!(
        node_type,
        "function_signature"
            | "constructor_signature"
            | "constant_constructor_signature"
            | "factory_constructor_signature"
            | "redirecting_factory_constructor_signature"
            | "operator_signature"
            | "method_signature"
            | "getter_signature"
            | "setter_signature"
    )
}

/// The name that a member of a class declares. The grammar puts the signature of a method under up
/// to three nodes without a name of their own, so every method was labelled `method_signature`,
/// and removing one method was reported as moves of the others.
fn declared_name(node: tree_sitter::Node<'_>, source: &[u8]) -> Option<String> {
    let text = |n: tree_sitter::Node<'_>| n.utf8_text(source).ok().map(str::to_string);
    let children: Vec<_> = (0..node.named_child_count()).filter_map(|i| node.named_child(i)).collect();
    match node.kind() {
        "class_member" | "method_signature" | "declaration" | "initialized_identifier_list"
        | "static_final_declaration_list" => children.into_iter().find_map(|child| declared_name(child, source)),
        // `A.named` and `A.of` are two constructors of `A`.
        "constructor_signature"
        | "constant_constructor_signature"
        | "factory_constructor_signature"
        | "redirecting_factory_constructor_signature" => {
            let parts: Vec<_> = children.into_iter().take_while(|n| n.kind() == "identifier").filter_map(text).collect();
            (!parts.is_empty()).then(|| parts.join("."))
        }
        "operator_signature" => {
            let whole = text(node)?;
            let sign = whole.split_once("operator")?.1.split_once('(')?.0.trim();
            (!sign.is_empty()).then(|| format!("operator {sign}"))
        }
        "function_signature" | "getter_signature" | "setter_signature" | "initialized_identifier"
        | "static_final_declaration" => {
            children.into_iter().find(|n| n.kind() == "identifier").and_then(text)
        }
        _ => None,
    }
}

fn label_for_ts(node: tree_sitter::Node<'_>, source: &[u8]) -> String {
    if let Some(name) = declared_name(node, source) {
        return name;
    }
    let kind = node.kind();
    let txt = |n: tree_sitter::Node<'_>| n.utf8_text(source).unwrap_or("").to_string();
    if node.child_count() == 0 {
        return node.utf8_text(source).unwrap_or("").to_string();
    }
    match kind {
        // String literals label with their source content so edits to them are visible to
        // the matcher — with the generic kind-name label, "Hello, " + name -> "Hello, $name!"
        // move-paired without any label delta and the edit vanished (issue #21).
        "string_literal"
        | "string_literal_double_quotes"
        | "string_literal_single_quotes"
        | "string_literal_double_quotes_multiple"
        | "string_literal_single_quotes_multiple"
        | "raw_string_literal_double_quotes"
        | "raw_string_literal_single_quotes"
        | "template_substitution"
        | "list_literal"
        | "set_or_map_literal"
        | "record_literal" => {
            return node
                .utf8_text(source)
                .unwrap_or("")
                .chars()
                .take(120)
                .collect();
        }
        "class_definition"
        | "mixin_declaration"
        | "extension_declaration"
        | "extension_type_declaration"
        | "enum_declaration" => {
            for i in 0..node.child_count() {
                let c = node.child(i).unwrap();
                if c.kind() == "identifier" || c.kind() == "type_identifier" {
                    return txt(c);
                }
            }
        }
        "function_signature"
        | "constructor_signature"
        | "method_signature"
        | "getter_signature"
        | "setter_signature" => {
            for i in 0..node.child_count() {
                let c = node.child(i).unwrap();
                if c.kind() == "identifier" || c.kind() == "simple_identifier" {
                    return txt(c);
                }
            }
            for i in 0..node.child_count() {
                let c = node.child(i).unwrap();
                if c.kind() == "type_identifier" {
                    return txt(c);
                }
            }
        }
        "variable_declaration"
        | "initialized_variable_definition"
        | "late_initialized_variable_definition" => {
            for i in 0..node.child_count() {
                let c = node.child(i).unwrap();
                if c.kind() == "identifier" || c.kind() == "simple_identifier" {
                    return txt(c);
                }
            }
        }
        "import_or_export" => {
            for i in 0..node.child_count() {
                let c = node.child(i).unwrap();
                if c.kind() == "string_literal" || c.kind() == "uri" {
                    return txt(c);
                }
            }
        }
        _ => {}
    }
    for i in 0..node.child_count() {
        let c = node.child(i).unwrap();
        if c.kind() == "identifier" || c.kind() == "simple_identifier" {
            return txt(c);
        }
    }
    kind.to_string()
}

fn convert_ts(
    node: tree_sitter::Node<'_>,
    source: &[u8],
    id_prefix: &str,
    parent_class: Option<&str>,
) -> Option<SemanticNode> {
    convert_ts_direct(
        node,
        source,
        id_prefix,
        parent_class,
        &TsDirectHooks {
            is_trivia: &|kind| TRIVIA.contains(&kind),
            class_label: &|n, s| is_class_like(n.kind()).then(|| label_for_ts(n, s)),
            keep_childless: &|n| is_semantic(n.kind()),
            unwrap_single: &|_, _| false,
            label: &|n, s| label_for_ts(n, s),
            is_method_like: &|n| is_method_like(n.kind()),
        },
    )
}

/// The grammar puts each member of a class in a `class_member`, and its signature in a
/// `method_signature` around the real one. Neither says anything of its own, and a rename was
/// reported once for each. So the parts of a member stand in the body of the class, and a method
/// has one signature. That is the outer one: `static` stands in it.
fn without_wrappers(mut node: SemanticNode) -> Vec<SemanticNode> {
    if node.node_type == "class_member" {
        return node.children.into_iter().flat_map(without_wrappers).collect();
    }
    if node.node_type == "method_signature" && node.children.len() == 1 && is_method_like(&node.children[0].node_type) {
        node.children = std::mem::take(&mut node.children[0].children);
    }
    vec![node]
}

/// Issue #46/#72: tree-sitter-dart emits (X_signature)(function_body) as SIBLINGS, so a
/// body edit could pair into an unchanged neighbour and vanish (the trivial-body matrix's
/// dart finding), and definition-level facts could not see returns. Wrap each signature
/// and its immediately-following function_body into ONE `function_definition` node
/// (label + parent_type from the signature) so matching treats the pair as one entity.
fn merge_signature_bodies(node: SemanticNode) -> SemanticNode {
    let mut merged: Vec<SemanticNode> = Vec::with_capacity(node.children.len());
    let mut pending: Option<SemanticNode> = None;
    for child in node.children.into_iter().flat_map(without_wrappers).map(merge_signature_bodies) {
        if let Some(signature) = pending.take() {
            if child.node_type == "function_body" {
                let mut builder = SemanticNodeBuilder::new(
                    &format!("{}_def", signature.id),
                    "function_definition",
                    &signature.label,
                    signature.position.start_line,
                    signature.position.start_col,
                    child.position.end_line,
                    child.position.end_col,
                    "",
                );
                if let Some(parent_type) = signature.parent_type.as_deref() {
                    builder = builder.parent_type(parent_type);
                }
                merged.push(builder.children(vec![signature, child]).build());
                continue;
            }
            merged.push(signature);
        }
        if is_method_like(&child.node_type) {
            pending = Some(child);
        } else {
            merged.push(child);
        }
    }
    if let Some(signature) = pending {
        merged.push(signature);
    }
    SemanticNode {
        children: merged,
        ..node
    }
}

/// Deepest tree-sitter tree the recursive CST conversion will walk. Some inputs nest one
/// level per character or line (`[[[[`, `((((`), and a few thousand levels overflow the
/// stack, which in the Wasm sandbox is a trap rather than an error. In the sandbox the stack
/// holds about 900 levels, so this leaves half of it free.
const MAX_TREE_DEPTH: usize = 400;

/// Deepest JSON nesting of the output: two levels for each node of the deepest tree. The engine
/// reads far deeper ones and cuts them itself (core #428). Before that it read 128 levels, and a
/// file nested deeper was refused either way.
const MAX_OUTPUT_JSON_DEPTH: usize = 2 * MAX_TREE_DEPTH + 2;

/// The same limit for a file with syntax errors, where deep nesting is mostly the grammar's
/// recovery and not something the author wrote. It is the depth every JSON reader takes, and
/// the depth the SDK's hostile-input check reads.
const MAX_BROKEN_JSON_DEPTH: usize = 128;

fn error_envelope(message: &str) -> String {
    serde_json::json!({ "error": message }).to_string()
}

/// Depth of the tree-sitter tree, measured without recursion.
fn tree_depth(root: tree_sitter::Node<'_>) -> usize {
    let mut cursor = root.walk();
    let (mut depth, mut max) = (1usize, 1usize);
    loop {
        if cursor.goto_first_child() {
            depth += 1;
            max = max.max(depth);
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return max;
            }
            depth -= 1;
        }
    }
}

/// Nesting depth of serialised JSON (strings skipped).
fn json_depth(text: &str) -> usize {
    let (mut depth, mut max, mut in_string, mut escaped) = (0usize, 0usize, false, false);
    for byte in text.bytes() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'[' | b'{' => {
                    depth += 1;
                    max = max.max(depth);
                }
                b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    max
}

fn bounded_output(json: String, has_errors: bool) -> String {
    let limit = if has_errors { MAX_BROKEN_JSON_DEPTH } else { MAX_OUTPUT_JSON_DEPTH };
    let depth = json_depth(&json);
    if depth > limit {
        return error_envelope(&format!(
            "Dart semantic tree nests {depth} JSON levels deep (limit {limit})"
        ));
    }
    json
}

/// The tree for empty or whitespace-only input: the grammar's root with no children. The
/// SDK conformance suite requires a real tree here, not an error envelope.
fn empty_root(root: tree_sitter::Node<'_>) -> SemanticNode {
    let (start, end) = (root.start_position(), root.end_position());
    SemanticNodeBuilder::new(
        "0",
        root.kind(),
        root.kind(),
        start.row as u32,
        start.column as u32,
        end.row as u32,
        end.column as u32,
        "",
    )
    .build()
}

fn process_impl(source: &str) -> String {
    let mut parser = tree_sitter::Parser::new();
    let lang = tree_sitter_dart::LANGUAGE.into();
    if parser.set_language(&lang).is_err() {
        return r#"{"error":"Failed to load Dart grammar"}"#.to_string();
    }
    let tree = match parser.parse(source, None) {
        Some(t) => t,
        None => return r#"{"error":"Parse failed"}"#.to_string(),
    };
    let root = tree.root_node();
    let depth = tree_depth(root);
    if depth > MAX_TREE_DEPTH {
        return error_envelope(&format!("Dart syntax tree nests {depth} levels deep (limit {MAX_TREE_DEPTH})"));
    }
    match convert_ts(root, source.as_bytes(), "0", None).map(merge_signature_bodies) {
        Some(n) => serde_json::to_string(&n).map(|json| bounded_output(json, root.has_error())).unwrap_or_else(|e| error_envelope(&e.to_string())),
        None if source.trim().is_empty() => serde_json::to_string(&empty_root(root))
            .unwrap_or_else(|e| format!(r#"{{"error":"{}"}}"#, e)),
        None => r#"{"error":"Empty semantic tree"}"#.to_string(),
    }
}
impl Guest for DartParser {
    fn get_parser_mode() -> ParserMode {
        ParserMode::FullParse
    }
    fn grammar_id() -> String {
        "dart".to_string()
    }
    fn detect_language(filename: String, _content: String) -> String {
        if filename.to_lowercase().ends_with(".dart") {
            return "dart".to_string();
        }
        String::new()
    }
    fn preprocess_source(source: String) -> String {
        source
    }
    fn example(_language: String) -> ExamplePair {
        ExamplePair {
            old: "void greet(String name) {\n  print(\"Hello, \" + name);\n}\n\nint add(int a, int b) {\n  return a + b;\n}\n".to_string(),
            new: "void greet(String name) {\n  print(\"Hello, $name!\");\n}\n\nint add(int x, int y) => x + y;\n\nint multiply(int x, int y) => x * y;\n".to_string(),
        }
    }
    fn process(input: String, _language: String, _filename: String) -> String {
        process_impl(&input)
    }
    fn trivia_node_types() -> Vec<String> {
        TRIVIA.iter().map(|s| s.to_string()).collect()
    }
    fn language_ids() -> Vec<String> {
        vec!["dart".to_string()]
    }
    fn language_info() -> Vec<LanguageInfoRecord> {
        language_info_for(Self::language_ids())
    }
    fn priority() -> i32 {
        0
    }
}

#[cfg(test)]
mod body_visibility_tests {
    // Guards issue #21: the dart converter must keep function bodies — the raw grammar
    // produces (function_signature)(function_body (block (return_statement ...))) as
    // siblings, and every kind is semantic. The invisibility of dart body edits observed
    // end-to-end is NOT the converter (this pins that) — it lives in the Python
    // transitional layer.
    #[test]
    fn converted_tree_keeps_function_body_and_statements() {
        let source = "int f(int x) {
  return x + 2;
}
";
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&tree_sitter_dart::LANGUAGE.into()).unwrap();
        let tree = parser.parse(source, None).unwrap();
        let semantic = super::convert_ts(tree.root_node(), source.as_bytes(), "0", None)
            .expect("semantic tree");
        let json = serde_json::to_string(&semantic).unwrap();
        assert!(json.contains("function_body"), "body pruned: {json}");
        assert!(json.contains("return_statement"), "statements pruned: {json}");
        assert!(
            json.contains("decimal_integer_literal") && json.contains("\"2\""),
            "literal (the actual edited content) pruned: {json}"
        );
    }

    // An interpolated string keeps its `$name` / `${expr}` substitutions as children, so the
    // host can tell an interpolation from a plain string that merely contains a `$`.
    #[test]
    fn interpolated_strings_keep_their_substitutions() {
        let source = "void f(String name) {\n  print(\"Hello, $name and ${name.length}!\");\n  print('cost: \\$5');\n}\n";
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&tree_sitter_dart::LANGUAGE.into()).unwrap();
        let tree = parser.parse(source, None).unwrap();
        let semantic = super::convert_ts(tree.root_node(), source.as_bytes(), "0", None)
            .expect("semantic tree");
        let json = serde_json::to_string(&semantic).unwrap();
        assert!(json.contains("\"label\":\"$name\""), "simple substitution missing: {json}");
        assert!(json.contains("\"label\":\"${name.length}\""), "braced substitution missing: {json}");
        assert_eq!(json.matches("template_substitution").count(), 2, "escaped `\\$` is not one: {json}");
    }

    // Issue #46/#72: the signature and its body merge into ONE definition entity so a
    // body edit cannot pair into an unchanged neighbour and vanish.
    #[test]
    fn signature_and_body_merge_into_a_definition() {
        let source = "int f(int x) {
  return x + 2;
}
";
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&tree_sitter_dart::LANGUAGE.into()).unwrap();
        let tree = parser.parse(source, None).unwrap();
        let semantic = super::merge_signature_bodies(
            super::convert_ts(tree.root_node(), source.as_bytes(), "0", None).expect("tree"),
        );
        let json = serde_json::to_string(&semantic).unwrap();
        assert!(json.contains("function_definition"), "no merged definition: {json}");
        let def = semantic
            .children
            .iter()
            .find(|c| c.node_type == "function_definition")
            .expect("definition child");
        assert_eq!(def.label, "f");
        assert_eq!(def.children.len(), 2, "signature + body children");
        assert_eq!(def.children[0].node_type, "function_signature");
        assert_eq!(def.children[1].node_type, "function_body");
    }
}

export!(DartParser);

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn compliance_process(source: &str) -> String {
        DartParser::process(source.to_string(), "dart".to_string(), String::new())
    }

    fn compliance_detect(filename: &str, content: &str) -> String {
        DartParser::detect_language(filename.to_string(), content.to_string())
    }

    intentumdiff_plugin_sdk::plugin_compliance_tests! {
        process: compliance_process,
        detect_fn: compliance_detect,
        detect_cases: [
            ("code.dart", "", "dart"),
            ("notes.unrecognised-extension", "", ""),
        ],
        grammar_id: "dart",
        language_ids: ["dart"],
        samples: [
            &DartParser::example("dart".to_string()).old,
            &DartParser::example("dart".to_string()).new,
        ],
        exported_grammar_id: DartParser::grammar_id,
        exported_language_ids: DartParser::language_ids,
    }
    use crate::exports::intentdiff::plugin::parser::Guest;
    use intentumdiff_plugin_sdk::testing as t;

    #[test]
    fn grammar_id_nonempty() {
        assert!(!DartParser::grammar_id().is_empty());
    }

    #[test]
    fn language_ids_contain_grammar_id() {
        let gid = DartParser::grammar_id();
        let ids = DartParser::language_ids();
        assert!(
            ids.contains(&gid),
            "language_ids {:?} must contain {:?}",
            ids,
            gid
        );
    }

    #[test]
    fn detect_language_known_ext() {
        let r = DartParser::detect_language("test.dart".to_string(), "".to_string());
        assert_eq!(r.as_str(), "dart");
    }

    #[test]
    fn detect_language_unknown_ext() {
        let r =
            DartParser::detect_language("test.xyz_notareal_ext_9z8y".to_string(), "".to_string());
        assert_eq!(r.as_str(), "");
    }

    #[test]
    fn process_impl_empty_returns_valid_json() {
        let out = process_impl("");
        t::assert_valid_json(&out, "process(empty)");
    }

    #[test]
    fn process_impl_whitespace_returns_valid_json() {
        let out = process_impl("   \n  ");
        t::assert_valid_json(&out, "process(whitespace)");
    }
}

#[cfg(test)]
mod member_name_tests {
    use super::*;

    #[test]
    fn every_member_is_labelled_with_its_name() {
        let source = "class A extends B {\n  A.named(this.x) : y = 1;\n  factory A.of() => A();\n  const A();\n  \
            static int get size => 1;\n  set size(int v) { x = v; }\n  int f(int a) { return a; }\n  \
            bool operator ==(Object o) => true;\n  int operator [](int i) => 1;\n  final int x;\n  static const c = 1;\n}\n";
        let tree: SemanticNode = serde_json::from_str(&process_impl(source)).expect("tree");
        fn collect<'a>(node: &'a SemanticNode, kind: &str, out: &mut Vec<&'a SemanticNode>) {
            if node.node_type == kind {
                out.push(node);
            }
            node.children.iter().for_each(|child| collect(child, kind, out));
        }
        let of = |kind: &str| {
            let mut out = Vec::new();
            collect(&tree, kind, &mut out);
            out
        };
        let labels = |kind: &str| of(kind).into_iter().map(|node| node.label.as_str()).collect::<Vec<_>>();
        let members: Vec<_> = of("class_body")[0].children.iter().map(|node| node.label.as_str()).collect();
        assert_eq!(members, ["A.named", "A.of", "A", "size", "size", "f", "operator ==", "operator []", "x", "c"]);
        assert_eq!(labels("function_definition"), ["A.of", "size", "size", "f", "operator ==", "operator []"]);
        assert!(of("function_definition").iter().all(|node| node.parent_type.as_deref() == Some("A")));
    }
}

#[cfg(test)]
mod depth_limit_tests {
    use super::*;

    fn error_of(out: &str) -> Option<String> {
        // A tree can nest deeper than serde_json reads by default; an envelope never does.
        if !out.starts_with("{\"error\"") {
            return None;
        }
        let v: serde_json::Value = serde_json::from_str(out).expect("valid JSON");
        v.get("error").and_then(|e| e.as_str()).map(str::to_string)
    }

    #[test]
    fn deeply_nested_input_is_an_error_not_a_stack_overflow() {
        for input in ["[".repeat(5_000), "(".repeat(5_000), "{".repeat(5_000), "- ".repeat(5_000), "x\n".repeat(5_000)] {
            let out = process_impl(&input);
            serde_json::from_str::<serde_json::Value>(&out).expect("valid JSON");
        }
        for (open, close) in [("[", "]"), ("(", ")"), ("{", "}")] {
            let balanced = format!("{}{}", open.repeat(5_000), close.repeat(5_000));
            let out = process_impl(&balanced);
            assert!(json_depth(&out) <= MAX_OUTPUT_JSON_DEPTH, "{open}: depth {}", json_depth(&out));
            if let Some(message) = error_of(&out) {
                assert!(!message.is_empty());
            }
        }
    }

    #[test]
    fn long_chains_and_sums_are_read() {
        for (shape, expression) in [
            ("sum", vec!["1"; 151].join(" + ")),
            ("calls", format!("{}1{}", "f(".repeat(70), ")".repeat(70))),
        ] {
            let source = format!("var x = {};\n", expression);
            let out = process_impl(&source);
            assert_eq!(error_of(&out), None, "{shape}");
            assert!(json_depth(&out) > 128, "{shape}: depth {}", json_depth(&out));
        }
    }

    #[test]
    fn a_broken_file_keeps_the_depth_every_reader_takes() {
        let input = format!("{}{}", "(".repeat(256), ")".repeat(256));
        let out = process_impl(&input);
        assert!(json_depth(&out) <= MAX_BROKEN_JSON_DEPTH, "depth {}", json_depth(&out));
    }

    #[test]
    fn a_tree_past_the_limit_is_an_error() {
        let source = format!("var x = {};\n", vec!["1"; 2 * MAX_TREE_DEPTH].join(" + "));
        let out = process_impl(&source);
        assert!(error_of(&out).is_some_and(|message| !message.is_empty()));
    }

    #[test]
    fn output_the_host_cannot_read_is_an_error_envelope() {
        let input = format!("{}{}", "[{".repeat(128), "}]".repeat(128));
        let out = process_impl(&input);
        assert!(json_depth(&out) <= MAX_OUTPUT_JSON_DEPTH, "depth {}", json_depth(&out));
    }

    #[test]
    fn json_depth_skips_strings() {
        assert_eq!(json_depth(r#"{"a":["[[[{"]}"#), 2);
        assert_eq!(json_depth(r#"{"a":"\"[["}"#), 1);
    }
}
