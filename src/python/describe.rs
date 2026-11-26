use std::collections::BTreeMap;

use super::syntax::{Expr, render, render_items, string_value};

pub(super) fn signature(definition: Expr<'_>, name: &str) -> String {
    let prefix = match definition.kind() {
        "class_definition" => "class",
        _ if definition.tokens().any(|node| node.kind() == "async") => "async def",
        _ => "def",
    };
    let generics = definition
        .field("type_parameters")
        .map_or_else(String::new, render);
    let mut signature = format!("{prefix} {name}{generics}");
    if prefix == "class" {
        if let Some(args) = definition.field("superclasses") {
            let bases = render_items(definition.bases());
            let keywords = render_items(
                args.children()
                    .filter(|arg| matches!(arg.kind(), "keyword_argument" | "dictionary_splat")),
            );
            let args = [bases, keywords]
                .into_iter()
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join(", ");
            if !args.is_empty() {
                signature.push_str(&format!("({args})"));
            }
        }
    } else {
        if let Some(params) = definition.field("parameters") {
            signature.push_str(&render(params));
        }
        if let Some(returns) = definition.field("return_type") {
            signature.push_str(&format!(" -> {}", render(returns)));
        }
    }
    signature
}

fn body(node: Expr<'_>) -> Expr<'_> {
    node.field("body").unwrap_or(node)
}

pub(super) fn docstring(node: Expr<'_>) -> Option<String> {
    let statement = body(node).children().next()?;
    if statement.kind() != "expression_statement" {
        return None;
    }
    let value = string_value(statement.children().next()?)?;
    let mut expanded = String::new();
    let mut column = 0;
    for ch in value.chars() {
        match ch {
            '\t' => {
                let spaces = 8 - column % 8;
                expanded.push_str(&" ".repeat(spaces));
                column += spaces;
            }
            '\n' | '\r' => {
                expanded.push(ch);
                column = 0;
            }
            ch => {
                expanded.push(ch);
                column += 1;
            }
        }
    }
    let mut lines: Vec<_> = expanded.split('\n').collect();
    let margin = lines
        .iter()
        .skip(1)
        .filter(|line| !line.trim_start().is_empty())
        .map(|line| line.chars().take_while(|ch| ch.is_whitespace()).count())
        .min()
        .unwrap_or(0);
    lines[0] = lines[0].trim_start();
    for line in lines.iter_mut().skip(1) {
        *line = line
            .char_indices()
            .nth(margin)
            .map_or("", |(byte, _)| &line[byte..]);
    }
    let start = lines.iter().position(|line| !line.is_empty())?;
    let end = lines.iter().rposition(|line| !line.is_empty())?;
    Some(lines[start..=end].join("\n"))
}

pub(super) fn summary(node: Expr<'_>) -> String {
    let statements = body(node);
    if matches!(node.kind(), "module" | "class_definition") {
        let mut parts = Vec::new();
        if node.kind() == "class_definition" {
            let bases: Vec<_> = node.bases().map(brief).collect();
            if !bases.is_empty() {
                parts.push(format!("Extends {}.", bases.join(", ")));
            }
            let fields: Vec<_> = statements
                .children()
                .filter_map(|statement| {
                    let expr = statement.children().next()?;
                    (statement.kind() == "expression_statement"
                        && expr.kind() == "assignment"
                        && expr.field("type").is_some())
                    .then(|| expr.field("left"))
                    .flatten()
                })
                .take(5)
                .map(brief)
                .collect();
            if !fields.is_empty() {
                parts.push(format!("Declares fields {}.", fields.join(", ")));
            }
        }
        let members: Vec<_> = statements
            .children()
            .filter_map(Expr::definition)
            .filter_map(|child| child.field("name"))
            .map(Expr::identifier)
            .collect();
        if !members.is_empty() {
            let more = if members.len() > 4 {
                format!(" and {} more", members.len() - 4)
            } else {
                String::new()
            };
            parts.push(format!(
                "Defines {}{more}.",
                members[..members.len().min(4)].join(", ")
            ));
        }
        if !parts.is_empty() {
            return parts.join(" ");
        }
    }
    if statements
        .children()
        .all(|child| child.kind() == "pass_statement")
    {
        return "Empty body.".to_string();
    }
    let mut facts = BTreeMap::new();
    for statement in statements.children() {
        describe(statement, &mut facts, false);
    }
    let details: Vec<_> = ["Yields", "Writes", "Returns", "Calls", "Raises"]
        .into_iter()
        .filter_map(|verb| {
            facts
                .get(verb)
                .map(|values| format!("{verb} {}.", values.join(", ")))
        })
        .take(3)
        .collect();
    if details.is_empty() {
        "No behavior summary available.".to_string()
    } else {
        details.join(" ")
    }
}

fn describe(node: Expr<'_>, facts: &mut BTreeMap<&'static str, Vec<String>>, store: bool) {
    fn add(facts: &mut BTreeMap<&'static str, Vec<String>>, verb: &'static str, expr: Expr<'_>) {
        let values = facts.entry(verb).or_default();
        if values.len() < 3 {
            let formatted = brief(expr);
            if !values.contains(&formatted) {
                values.push(formatted);
            }
        }
    }
    if node.definition().is_some() || node.kind() == "lambda" {
        return;
    }
    let first = || node.children().next();
    match node.kind() {
        "return_statement" | "yield" | "raise_statement" => {
            if let Some(mut value) = first() {
                let verb = match node.kind() {
                    "return_statement" => "Returns",
                    "yield" => "Yields",
                    _ => {
                        value = value.unwrapped();
                        if value.kind() == "call" {
                            value = value.field("function").unwrap_or(value);
                        }
                        "Raises"
                    }
                };
                add(facts, verb, value);
            }
        }
        "call" => {
            if let Some(callee) = node.field("function") {
                add(facts, "Calls", callee);
            }
        }
        "attribute" if store => add(facts, "Writes", node),
        _ => {}
    }
    let mark = match node.kind() {
        "assignment" | "augmented_assignment" | "for_statement" | "for_in_clause" => {
            node.field("left")
        }
        "as_pattern" => node.pattern_alias(),
        _ => None,
    };
    let container = matches!(
        node.kind(),
        "tuple"
            | "list"
            | "parenthesized_expression"
            | "tuple_pattern"
            | "list_pattern"
            | "list_splat_pattern"
            | "list_splat"
            | "pattern_list"
            | "as_pattern_target"
    );
    if matches!(
        node.kind(),
        "list_comprehension"
            | "dictionary_comprehension"
            | "set_comprehension"
            | "generator_expression"
    ) && let Some(body) = node.field("body")
    {
        describe(body, facts, false);
        for child in node.children().filter(|child| *child != body) {
            describe(child, facts, false);
        }
    } else {
        for child in node.children() {
            describe(child, facts, mark == Some(child) || (store && container));
        }
    }
}

fn brief(expr: Expr<'_>) -> String {
    let rendered = render(expr);
    let text = rendered.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= 90 {
        text
    } else {
        text.chars().take(89).chain(['…']).collect()
    }
}
