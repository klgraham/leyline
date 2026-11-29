use super::{Description, File, Location, Node, Output, SymbolId, children, token_node};
use std::borrow::Cow;

pub(super) fn ruby<'a>(
    file: File<'a>,
    node: Node<'a>,
    mut parent: SymbolId,
    mut singleton: Option<&'a str>,
    output: &mut Output<'a>,
) {
    let field = |name| node.child_by_field_name(name);
    let kind = match node.kind() {
        "class" => Some("class"),
        "module" => Some("module"),
        "method" | "singleton_method" | "alias" => Some("method"),
        "assignment" => Some("constant"),
        _ => None,
    };
    if node.kind() == "singleton_class" {
        if let Some(body) = field("body") {
            ruby(
                file,
                body,
                parent,
                field("value").map(|n| file.text(n)),
                output,
            );
        }
        return;
    }
    let declaration = kind.and_then(|kind| {
        let name = if kind == "constant" {
            field("left").filter(|left| matches!(left.kind(), "constant" | "scope_resolution"))
        } else {
            field("name").filter(|name| name.kind() != "global_variable")
        }?;
        Some((kind, name))
    });
    if let Some((kind, name)) = declaration {
        let receiver = match node.kind() {
            "singleton_method" => field("object").map(|object| file.text(object)),
            "method" | "alias" => singleton,
            _ => None,
        };
        let spelling = file.text(name);
        let (name, segment) = match name.kind() {
            "scope_resolution" => (
                name.child_by_field_name("name")
                    .map_or(spelling, |leaf| file.text(leaf)),
                Some(spelling),
            ),
            "simple_symbol" => (spelling.strip_prefix(':').unwrap_or(spelling), None),
            _ => (spelling, None),
        };
        let qualified = receiver.map(|receiver| format!("{receiver}.{name}"));
        let signature_end = token_node(node, "=")
            .or_else(|| field("body"))
            .or_else(|| token_node(node, "end"));
        let location = Location::new(node, signature_end);
        parent = output.define(
            file.path,
            Some(parent),
            Description {
                name,
                segment: qualified.as_deref().or(segment),
                kind,
                location: &location,
                signature: file.text[location.signature.clone()].trim(),
                docstring: Cow::Borrowed(""),
            },
        );
        singleton = None;
    }
    for child in children(node) {
        ruby(file, child, parent, singleton, output);
    }
}

pub(super) fn typescript<'a>(
    file: File<'a>,
    node: Node<'a>,
    parent: SymbolId,
    output: &mut Output<'a>,
) {
    let field = |name| node.child_by_field_name(name);
    let kind = match node.kind() {
        "function_declaration" | "generator_function_declaration" | "function_signature" => {
            Some("function")
        }
        "class_declaration" | "abstract_class_declaration" => Some("class"),
        "method_definition" | "method_signature" | "abstract_method_signature" => Some("method"),
        "property_signature" | "public_field_definition" => Some("field"),
        "interface_declaration" => Some("interface"),
        "internal_module" | "module" => Some("namespace"),
        "type_alias_declaration" => Some("type"),
        "enum_declaration" => Some("enum"),
        "enum_assignment" => Some("variant"),
        "variable_declarator" => {
            if let Some(name) = field("name").filter(|name| name.kind() == "identifier") {
                let value = field("value");
                let kind = match value.map(Node::kind) {
                    Some("arrow_function" | "function_expression" | "generator_function") => {
                        "function"
                    }
                    Some("class") => "class",
                    _ => "variable",
                };
                let body = value.and_then(|value| value.child_by_field_name("body"));
                let owner = output.symbol(
                    file,
                    Some(parent),
                    node,
                    file.text(name),
                    kind,
                    body.or_else(|| token_node(node, "=")),
                );
                if let Some(body) = body {
                    typescript(file, body, owner, output);
                }
            }
            return;
        }
        "enum_body" => {
            for (index, child) in node.children().enumerate() {
                if node.field_name_for_child(index as u32) == Some("name") {
                    output.symbol(file, Some(parent), child, file.text(child), "variant", None);
                } else if child.kind() == "enum_assignment" {
                    typescript(file, child, parent, output);
                }
            }
            return;
        }
        "class" | "arrow_function" | "function_expression" | "generator_function" | "object" => {
            return;
        }
        _ => None,
    };
    if let Some((kind, name)) = kind.and_then(|kind| field("name").map(|name| (kind, name))) {
        let body = field("body");
        let owner = output.symbol(file, Some(parent), node, file.text(name), kind, body);
        if let Some(members) = body.or_else(|| {
            field("value").filter(|value| kind == "type" && value.kind() == "object_type")
        }) {
            typescript(file, members, owner, output);
        }
        return;
    }
    for child in children(node) {
        typescript(file, child, parent, output);
    }
}
