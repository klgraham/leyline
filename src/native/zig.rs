use super::*;

type ScopeId = usize;

#[derive(Clone, Copy)]
enum Target {
    File(ScopeId),
    Container(ScopeId, SymbolId),
    Symbol(SymbolId),
}

#[derive(Clone, Copy)]
enum Binding<'a> {
    Known(Target),
    Alias(Node<'a>),
}

struct Scope<'a> {
    file: File<'a>,
    parent: Option<ScopeId>,
    owner: SymbolId,
    declarations: HashMap<&'a str, Option<(Binding<'a>, bool)>>,
}

#[derive(Default)]
struct Index<'a> {
    paths: HashMap<&'a str, ScopeId>,
    scopes: Vec<Scope<'a>>,
    bodies: HashMap<usize, ScopeId>,
    owners: HashMap<usize, SymbolId>,
    locals: HashMap<SymbolId, Locals<'a, Option<Node<'a>>>>,
}

pub(super) fn analyze<'a>(files: &[File<'a>], output: &mut Output<'a>, references: bool) {
    let mut index = Index::default();
    for &file in files {
        let scope = index.collect(file, file.root, file.owner, None, output);
        index.paths.insert(file.path, scope);
        if !references {
            continue;
        }
        let mut locals = Locals::default();
        collect_locals(file, file.root, &mut locals);
        index.locals.insert(file.owner, locals);
    }
    if !references {
        return;
    }
    for &file in files {
        index.walk(file.root, index.paths[file.path], file.owner, false, output);
    }
}

impl<'a> Index<'a> {
    fn collect(
        &mut self,
        file: File<'a>,
        body: Node<'a>,
        owner: SymbolId,
        parent: Option<ScopeId>,
        output: &mut Output<'a>,
    ) -> ScopeId {
        let scope = self.scopes.len();
        self.scopes.push(Scope {
            file,
            parent,
            owner,
            declarations: HashMap::new(),
        });
        self.bodies.insert(body.id(), scope);
        for node in children(body) {
            let binding = match node.kind() {
                "function_declaration" => {
                    let Some(name) = node.child_by_field_name("name") else {
                        continue;
                    };
                    let kind = if parent.is_some() {
                        "method"
                    } else {
                        "function"
                    };
                    let id = output.symbol(
                        file,
                        Some(owner),
                        node,
                        file.text(name),
                        kind,
                        node.child_by_field_name("body"),
                    );
                    self.owners.insert(node.id(), id);
                    (file.text(name), Some(Binding::Known(Target::Symbol(id))))
                }
                "variable_declaration" => {
                    let Some(name) = variable_name(node) else {
                        continue;
                    };
                    let value = initializer(node, name);
                    let binding = if let Some((value, kind)) =
                        value.and_then(|value| type_kind(value).map(|kind| (value, kind)))
                    {
                        let id = output.symbol(
                            file,
                            Some(owner),
                            node,
                            file.text(name),
                            kind,
                            token_node(value, "{"),
                        );
                        self.owners.insert(node.id(), id);
                        if value.kind() == "error_set_declaration" {
                            Some(Binding::Known(Target::Symbol(id)))
                        } else {
                            let nested = self.collect(file, value, id, Some(scope), output);
                            Some(Binding::Known(Target::Container(nested, id)))
                        }
                    } else if token(node, "const") {
                        value.map(Binding::Alias)
                    } else {
                        None
                    };
                    (file.text(name), binding)
                }
                "test_declaration" => {
                    let body = child(node, "block");
                    let name = children(node)
                        .find(|node| matches!(node.kind(), "identifier" | "string"))
                        .map(|name| file.text(name))
                        .map_or("test", |name| name.trim_matches('"'));
                    let id = output.symbol(file, Some(owner), node, name, "function", body);
                    self.owners.insert(node.id(), id);
                    continue;
                }
                _ => continue,
            };
            let (name, value) = binding;
            let declarations = &mut self.scopes[scope].declarations;
            if let Some(value) = value {
                unique(declarations, name, (value, token(node, "pub")));
            } else {
                declarations.insert(name, None);
            }
        }
        scope
    }
    fn resolve(&self, node: Node<'a>, scope: ScopeId) -> Option<Target> {
        self.expression(node, scope, &mut HashSet::new())
    }

    fn expression(
        &self,
        node: Node<'a>,
        mut scope: ScopeId,
        active: &mut HashSet<usize>,
    ) -> Option<Target> {
        let file = self.scopes[scope].file;
        match node.kind() {
            "identifier" => {
                let name = file.text(node);
                if let Some(binding) = self.locals[&file.owner].get(name, node) {
                    return self.alias(binding?, scope, active);
                }
                loop {
                    let namespace = &self.scopes[scope];
                    if let Some(binding) = namespace.declarations.get(name) {
                        let (binding, _) = (*binding)?;
                        return self.binding(binding, scope, active);
                    }
                    scope = namespace.parent?;
                }
            }
            "field_expression" => {
                let object = node.child_by_field_name("object")?;
                let member = file.text(node.child_by_field_name("member")?);
                let target = self.expression(object, scope, active)?;
                let target_scope = match target {
                    Target::File(scope) | Target::Container(scope, _) => scope,
                    Target::Symbol(_) => return None,
                };
                let namespace = &self.scopes[target_scope];
                let (binding, public) = namespace.declarations.get(member).copied().flatten()?;
                if namespace.file.owner != file.owner && !public {
                    return None;
                }
                self.binding(binding, target_scope, active)
            }
            "builtin_function" => self.import(file, node).map(Target::File),
            "grouped_expression" => self.expression(children(node).next()?, scope, active),
            _ => None,
        }
    }

    fn binding(
        &self,
        binding: Binding<'a>,
        scope: ScopeId,
        active: &mut HashSet<usize>,
    ) -> Option<Target> {
        match binding {
            Binding::Known(target) => Some(target),
            Binding::Alias(node) => self.alias(node, scope, active),
        }
    }

    fn alias(&self, node: Node<'a>, scope: ScopeId, active: &mut HashSet<usize>) -> Option<Target> {
        if active.len() >= 64 || !active.insert(node.id()) {
            return None;
        }
        let result = self.expression(node, scope, active);
        active.remove(&node.id());
        result
    }

    fn import(&self, file: File<'a>, node: Node<'a>) -> Option<ScopeId> {
        if file.text(child(node, "builtin_identifier")?) != "@import" {
            return None;
        }
        let string = child(child(node, "arguments")?, "string")?;
        let path = file.text(string).strip_prefix('"')?.strip_suffix('"')?;
        if !path.ends_with(".zig") {
            return None;
        }
        let target = relative_path(dir(file.path), path)?;
        self.paths.get(target.as_str()).copied()
    }

    fn walk(
        &self,
        node: Node<'a>,
        scope: ScopeId,
        owner: SymbolId,
        type_context: bool,
        output: &mut Output<'a>,
    ) {
        let scope = self.bodies.get(&node.id()).copied().unwrap_or(scope);
        let owner = self.owners.get(&node.id()).copied().unwrap_or(owner);
        if node.kind() == "builtin_function"
            && let Some(target) = self.import(self.scopes[scope].file, node)
        {
            output.import(owner, self.scopes[target].owner, line(node));
        }
        if node.kind() == "call_expression"
            && let Some(callee) = node.child_by_field_name("function")
            && let Some(Target::Symbol(target)) = self.resolve(callee, scope)
            && matches!(output.symbols[target].kind, "function" | "method")
        {
            output.link(owner, target, "calls", line(node));
        }
        if type_context && matches!(node.kind(), "identifier" | "field_expression") {
            let target = match self.resolve(node, scope) {
                Some(Target::Symbol(target) | Target::Container(_, target))
                    if !matches!(output.symbols[target].kind, "function" | "method") =>
                {
                    Some(target)
                }
                _ => None,
            };
            if let Some(target) = target {
                output.link(owner, target, "references", line(node));
            }
        }
        let ty = node.child_by_field_name("type").or_else(|| {
            (node.kind() == "struct_initializer")
                .then(|| children(node).next())
                .flatten()
        });
        for child in children(node) {
            let forwarded =
                type_context && !matches!(node.kind(), "field_expression" | "call_expression");
            self.walk(child, scope, owner, ty == Some(child) || forwarded, output);
        }
    }
}

fn variable_name(node: Node<'_>) -> Option<Node<'_>> {
    child(node, "identifier")
}

fn initializer<'a>(node: Node<'a>, name: Node<'a>) -> Option<Node<'a>> {
    let equal = node.children().find(|node| node.kind() == "=")?;
    children(node).find(|node| node.start_byte() >= equal.end_byte() && *node != name)
}

fn type_kind(node: Node<'_>) -> Option<&'static str> {
    match node.kind() {
        "struct_declaration" => Some("struct"),
        "enum_declaration" => Some("enum"),
        "union_declaration" => Some("union"),
        "opaque_declaration" | "error_set_declaration" => Some("type"),
        _ => None,
    }
}

fn collect_locals<'a>(file: File<'a>, node: Node<'a>, locals: &mut Locals<'a, Option<Node<'a>>>) {
    match node.kind() {
        "function_declaration" => {
            if let Some(body) = node.child_by_field_name("body") {
                for name in child(node, "parameters")
                    .into_iter()
                    .flat_map(children)
                    .filter_map(|node| node.child_by_field_name("name"))
                {
                    locals.bind(file.text(name), body.byte_range(), None);
                }
            }
        }
        "variable_declaration" if node.parent().is_some_and(|node| node.kind() == "block") => {
            if let Some(name) = variable_name(node) {
                let end = enclosing_end(node, &["block"]);
                let value = if token(node, "const") {
                    initializer(node, name)
                } else {
                    None
                };
                locals.bind(file.text(name), node.end_byte()..end, value);
            }
        }
        "payload" => {
            if let Some(parent) = node.parent() {
                let range = parent
                    .child_by_field_name("body")
                    .or_else(|| parent.child_by_field_name("alternative"))
                    .map_or(node.end_byte()..parent.end_byte(), |body| body.byte_range());
                for capture in children(node).filter(|node| node.kind() == "identifier") {
                    locals.bind(file.text(capture), range.clone(), None);
                }
            }
        }
        _ => {}
    }
    for child in children(node) {
        collect_locals(file, child, locals);
    }
}
