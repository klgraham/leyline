use super::*;

// Source spans are byte ranges into the normalized text carried by the same SourceFile.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct GoFile {
    pub(super) location: Location,
    pub(super) package: Option<Range<usize>>,
    pub(super) declarations: Vec<Declaration>,
    pub(super) blocked: Vec<Range<usize>>,
    pub(super) imports: Vec<Import>,
    pub(super) references: Vec<Reference>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Declaration {
    pub(super) name: Range<usize>,
    pub(super) kind: Kind,
    pub(super) parent: Parent,
    pub(super) location: Location,
    pub(super) docstring: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) enum Parent {
    File,
    Interface(usize),
    Receiver(Option<Range<usize>>),
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Import {
    pub(super) path: Range<usize>,
    pub(super) alias: Option<Range<usize>>,
    pub(super) line: usize,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Reference {
    pub(super) owner: Option<usize>,
    pub(super) qualifier: Option<Range<usize>>,
    pub(super) name: Range<usize>,
    pub(super) line: usize,
    pub(super) kind: ReferenceKind,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) enum ReferenceKind {
    Call,
    Type,
    Value,
}

impl GoFile {
    pub(crate) fn extract(text: &str, root: Node<'_>) -> Self {
        let package = child(root, "package_clause")
            .and_then(|clause| child(clause, "package_identifier"))
            .map(|name| name.byte_range());
        let mut facts = Self {
            location: Location::new(root, Some(root)),
            package,
            declarations: Vec::new(),
            blocked: Vec::new(),
            imports: Vec::new(),
            references: Vec::new(),
        };
        if facts.package.is_none() {
            return facts;
        }
        let mut owners = HashMap::new();
        for node in children(root) {
            match node.kind() {
                "function_declaration" => {
                    if let Some(declaration) = declaration(
                        text,
                        node,
                        Kind::Function,
                        Parent::File,
                        node.child_by_field_name("body"),
                    ) {
                        owners.insert(node.id(), facts.declarations.len());
                        facts.declarations.push(declaration);
                    }
                }
                "method_declaration" => {
                    let parent =
                        Parent::Receiver(receiver_type(node).map(|name| name.byte_range()));
                    if let Some(declaration) = declaration(
                        text,
                        node,
                        Kind::Method,
                        parent,
                        node.child_by_field_name("body"),
                    ) {
                        owners.insert(node.id(), facts.declarations.len());
                        facts.declarations.push(declaration);
                    }
                }
                "type_declaration" => {
                    for node in children(node) {
                        let body = node.child_by_field_name("type");
                        let kind = match body.map(|body| body.kind()) {
                            Some("struct_type") => Kind::Struct,
                            Some("interface_type") => Kind::Interface,
                            _ => Kind::Type,
                        };
                        let signature_end = body.and_then(|body| token_node(body, "{"));
                        let Some(declaration) =
                            declaration(text, node, kind, Parent::File, signature_end)
                        else {
                            continue;
                        };
                        let owner = facts.declarations.len();
                        owners.insert(node.id(), owner);
                        facts.declarations.push(declaration);
                        if let Some(interface) = body.filter(|_| matches!(kind, Kind::Interface)) {
                            for method in
                                children(interface).filter(|node| node.kind() == "method_elem")
                            {
                                if let Some(declaration) = self::declaration(
                                    text,
                                    method,
                                    Kind::Method,
                                    Parent::Interface(owner),
                                    None,
                                ) {
                                    owners.insert(method.id(), facts.declarations.len());
                                    facts.declarations.push(declaration);
                                }
                            }
                        }
                    }
                }
                "const_declaration" | "var_declaration" => {
                    facts
                        .blocked
                        .extend(go_specs(node).flat_map(names).map(|name| name.byte_range()));
                }
                "import_declaration" => {
                    facts.imports.extend(import_specs(node).filter_map(|spec| {
                        let path = spec.child_by_field_name("path")?.byte_range();
                        // Keep the literal as a source span. Its syntax is checked before resolution.
                        Some(Import {
                            path,
                            alias: spec
                                .child_by_field_name("name")
                                .map(|name| name.byte_range()),
                            line: line(spec),
                        })
                    }));
                }
                _ => {}
            }
        }
        let mut locals = Locals::default();
        walk(root, (), |node, ()| collect_local(text, node, &mut locals));
        walk(root, None, |node, parent| {
            let owner = owners.get(&node.id()).copied().or(parent);
            collect_reference(text, node, owner, &locals, &mut facts.references);
            owner
        });
        facts
    }
}

fn declaration(
    text: &str,
    node: Node<'_>,
    kind: Kind,
    parent: Parent,
    body: Option<Node<'_>>,
) -> Option<Declaration> {
    Some(Declaration {
        name: node.child_by_field_name("name")?.byte_range(),
        kind,
        parent,
        location: Location::new(node, body),
        docstring: documentation(text, node, true),
    })
}

fn collect_reference(
    text: &str,
    node: Node<'_>,
    owner: Option<usize>,
    locals: &Locals<'_, ()>,
    references: &mut Vec<Reference>,
) {
    let target = match node.kind() {
        "call_expression" => node
            .child_by_field_name("function")
            .map(|callee| (ReferenceKind::Call, callee)),
        "type_identifier" | "qualified_type" => {
            let is_name = node.parent().is_some_and(|parent| {
                parent.kind() == "qualified_type"
                    || parent.child_by_field_name("name") == Some(node)
            });
            (!is_name).then_some((ReferenceKind::Type, node))
        }
        "selector_expression" => {
            let is_callee = node.parent().is_some_and(|parent| {
                parent.kind() == "call_expression"
                    && parent.child_by_field_name("function") == Some(node)
            });
            (!is_callee).then_some((ReferenceKind::Value, node))
        }
        _ => None,
    };
    if let Some((kind, target)) = target
        && let Some((qualifier, name)) = reference_name(text, target, locals)
    {
        references.push(Reference {
            owner,
            qualifier,
            name,
            line: line(node),
            kind,
        });
    }
}

fn reference_name(
    text: &str,
    mut node: Node<'_>,
    locals: &Locals<'_, ()>,
) -> Option<(Option<Range<usize>>, Range<usize>)> {
    while node.kind() == "parenthesized_expression" {
        node = children(node).next()?;
    }
    let (qualifier, name) = match node.kind() {
        "identifier" | "type_identifier" => (None, node),
        "selector_expression" => {
            let qualifier = node
                .child_by_field_name("operand")
                .filter(|node| node.kind() == "identifier")?;
            (Some(qualifier), node.child_by_field_name("field")?)
        }
        "qualified_type" => (
            Some(node.child_by_field_name("package")?),
            node.child_by_field_name("name")?,
        ),
        _ => return None,
    };
    let name = name.byte_range();
    if qualifier.is_some()
        && !text[name.clone()]
            .chars()
            .next()
            .is_some_and(char::is_uppercase)
    {
        return None;
    }
    if locals
        .get(&text[qualifier.unwrap_or(node).byte_range()], node)
        .is_some()
    {
        return None;
    }
    Some((qualifier.map(|node| node.byte_range()), name))
}

fn import_specs(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    children(child(node, "import_spec_list").unwrap_or(node))
        .filter(|node| node.kind() == "import_spec")
}

fn go_specs(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    children(child(node, "var_spec_list").unwrap_or(node))
        .filter(|node| matches!(node.kind(), "var_spec" | "const_spec"))
}

fn names(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..node.child_count() as u32)
        .filter(|&i| node.field_name_for_child(i) == Some("name"))
        .filter_map(|i| node.child(i))
        .filter(|name| matches!(name.kind(), "identifier" | "type_identifier"))
        .collect::<Vec<_>>()
        .into_iter()
}

fn receiver_type(method: Node<'_>) -> Option<Node<'_>> {
    let receiver = child(
        method.child_by_field_name("receiver")?,
        "parameter_declaration",
    )?;
    let mut ty = receiver.child_by_field_name("type")?;
    while matches!(ty.kind(), "pointer_type" | "generic_type") {
        ty = children(ty).next()?;
    }
    (ty.kind() == "type_identifier").then_some(ty)
}

fn collect_local<'a>(text: &'a str, node: Node<'a>, locals: &mut Locals<'a, ()>) {
    const SCOPES: &[&str] = &[
        "block",
        "if_statement",
        "for_statement",
        "expression_switch_statement",
        "type_switch_statement",
        "expression_case",
        "type_case",
        "communication_case",
        "default_case",
    ];
    let kind = node.kind();
    if matches!(
        kind,
        "function_declaration" | "method_declaration" | "func_literal"
    ) {
        if let Some(start) = node.child_by_field_name("body") {
            for field in ["receiver", "parameters", "result", "type_parameters"] {
                for parameter in node
                    .child_by_field_name(field)
                    .into_iter()
                    .flat_map(children)
                {
                    for name in names(parameter) {
                        let from = if field == "type_parameters" {
                            parameter.end_byte()
                        } else {
                            start.start_byte()
                        };
                        locals.bind(&text[name.byte_range()], from..start.end_byte(), ());
                    }
                }
            }
        }
    } else if matches!(kind, "var_spec" | "const_spec" | "type_spec" | "type_alias")
        && let Some(scope) = ancestor_in(node, SCOPES)
    {
        for name in names(node) {
            let start = if matches!(kind, "type_spec" | "type_alias") {
                name.end_byte()
            } else {
                node.end_byte()
            };
            locals.bind(&text[name.byte_range()], start..scope.end_byte(), ());
        }
    } else if kind == "type_switch_statement"
        && let Some(alias) = node.child_by_field_name("alias")
    {
        for arm in children(node).filter(|arm| matches!(arm.kind(), "type_case" | "default_case")) {
            if let Some(statements) = child(arm, "statement_list") {
                for name in children(alias).filter(|name| name.kind() == "identifier") {
                    locals.bind(&text[name.byte_range()], statements.byte_range(), ());
                }
            }
        }
    } else if matches!(
        kind,
        "short_var_declaration" | "range_clause" | "receive_statement"
    ) && token(node, ":=")
        && let Some(list) = node.child_by_field_name("left")
    {
        for name in children(list).filter(|node| node.kind() == "identifier") {
            locals.bind(
                &text[name.byte_range()],
                node.end_byte()..enclosing_end(node, SCOPES),
                (),
            );
        }
    }
}

// Generated Go often contains very long concatenations. Walk with a cursor so
// the nesting of a source expression is independent of the agent thread stack.
fn walk<'a, T: Copy>(root: Node<'a>, initial: T, mut visit: impl FnMut(Node<'a>, T) -> T) {
    let Node::Live(root) = root else {
        unreachable!("extract from parser")
    };
    let mut cursor = root.walk();
    let mut parents = vec![initial];
    loop {
        let node = cursor.node();
        let parent = *parents.last().expect("root state");
        let state = if node.is_named() {
            visit(Node::Live(node), parent)
        } else {
            parent
        };
        if cursor.goto_first_child() {
            parents.push(state);
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return;
            }
            parents.pop();
        }
    }
}

fn ancestor_in<'a>(mut node: Node<'a>, kinds: &[&str]) -> Option<Node<'a>> {
    while let Some(parent) = node.parent() {
        if kinds.contains(&parent.kind()) {
            return Some(parent);
        }
        node = parent;
    }
    None
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(super) enum Kind {
    Function,
    Method,
    Struct,
    Interface,
    Type,
}
impl Kind {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Method => "method",
            Self::Struct => "struct",
            Self::Interface => "interface",
            Self::Type => "type",
        }
    }
}
