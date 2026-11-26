use super::*;

pub(super) fn collect<'src>(index: &mut Index<'src>, file: FileId, root: Node<'src>) {
    let mut collector = Collector { index, file };
    let path = collector.index.modules[file].path;
    let owner = collector.symbol(None, Kind::Module, path, root, "");
    let scope = collector.scope(None, owner);
    collector.index.modules[file].scope = Some(scope);
    collector.walk_children(scope, root);
}

struct Collector<'index, 'src> {
    index: &'index mut Index<'src>,
    file: FileId,
}

impl<'src> Collector<'_, 'src> {
    fn text(&self, node: Node<'src>) -> &'src str {
        &self.index.sources[self.file][node.byte_range()]
    }

    fn scope(&mut self, parent: Option<ScopeId>, owner: SymbolId) -> ScopeId {
        let id = self.index.scopes.len();
        let outer = parent.map(|scope| &self.index.scopes[scope]);
        self.index.scopes.push(Scope {
            parent,
            owner,
            var_scope: outer.map_or(id, |scope| scope.var_scope),
            receiver: outer.and_then(|scope| scope.receiver),
            bindings: HashMap::new(),
        });
        id
    }

    fn block(&mut self, scope: ScopeId) -> ScopeId {
        self.scope(Some(scope), self.index.scopes[scope].owner)
    }

    fn symbol(
        &mut self,
        parent: Option<SymbolId>,
        kind: Kind,
        name: &'src str,
        node: Node<'src>,
        signature: &str,
    ) -> SymbolId {
        let line = node.start_position().row + 1;
        let path = self.index.modules[self.file].path;
        let (id, qualname) = if let Some(parent) = parent {
            let enclosing = &self.index.symbols[parent].qualname;
            let qualname = if enclosing.is_empty() {
                name.to_owned()
            } else {
                format!("{enclosing}.{name}")
            };
            let mut id = format!("{path}::{qualname}");
            if !self.index.ids.insert(id.clone()) {
                id.push_str(&format!("@{line}"));
                if !self.index.ids.insert(id.clone()) {
                    id.push_str(&format!(":{}", node.start_position().column + 1));
                    self.index.ids.insert(id.clone());
                }
            }
            (id, qualname)
        } else {
            (path.to_owned(), String::new())
        };
        let mut declaration = node;
        while let Some(parent) = declaration.parent().filter(|parent| {
            matches!(
                parent.kind(),
                "export_statement"
                    | "variable_declarator"
                    | "lexical_declaration"
                    | "variable_declaration"
            )
        }) {
            declaration = parent;
        }
        let docstring = declaration
            .prev_named_sibling()
            .filter(|comment| comment.kind() == "comment")
            .and_then(|comment| self.text(comment).strip_prefix("/**")?.strip_suffix("*/"))
            .map(|doc| {
                doc.lines()
                    .map(|line| line.trim().trim_start_matches('*').trim())
                    .collect::<Vec<_>>()
                    .join("\n")
                    .trim()
                    .to_owned()
            })
            .unwrap_or_default();
        let symbol = self.index.symbols.len();
        let end = node.end_position();
        let value = node
            .child_by_field_name("value")
            .map_or(node, unparenthesized);
        let constructable = kind == Kind::Class
            || (matches!(value.kind(), "function_declaration" | "function_expression")
                && !has_token(value, "async"));
        self.index.symbols.push(Symbol {
            id,
            file: self.file,
            name,
            qualname,
            parent,
            kind,
            line,
            end_line: end.row + usize::from(end.column != 0 || end.row == 0),
            signature: signature.to_owned(),
            docstring,
            constructable,
            heritage: None,
            members: HashMap::new(),
            unknown_members: [false; 2],
        });
        symbol
    }

    fn bind(&mut self, scope: ScopeId, name: &'src str, binding: Binding<'src>) {
        self.index.scopes[scope]
            .bindings
            .entry(name)
            .and_modify(|existing| *existing = Binding::Unknown)
            .or_insert(binding);
    }

    fn known_symbol(&mut self, scope: ScopeId, name: &'src str, symbol: SymbolId) {
        self.bind(scope, name, Binding::Known(Resolved::Symbol(symbol)));
    }

    fn walk_children(&mut self, scope: ScopeId, node: Node<'src>) {
        for child in children(node) {
            self.walk(scope, child, Relationship::Reference);
        }
    }

    fn walk(&mut self, scope: ScopeId, node: Node<'src>, relation: Relationship) {
        let field = |name| node.child_by_field_name(name);
        match node.kind() {
            "comment" | "jsx_closing_element" | "with_statement" => {}
            "import_statement" => self.import(scope, node),
            "export_statement" => self.export(scope, node),
            "function_declaration" | "generator_function_declaration" | "class_declaration" => {
                let name = field("name").map_or("default", |name| self.text(name));
                let symbol = self.definition(scope, node, name, None);
                if let Some(name) = field("name") {
                    self.known_symbol(scope, self.text(name), symbol);
                }
            }
            "function_expression"
            | "generator_function"
            | "arrow_function"
            | "method_definition"
            | "class" => {
                if let Some(name) = field("name").filter(|name| name.kind() == "identifier") {
                    self.definition(scope, node, self.text(name), None);
                } else if node.kind() == "class" {
                    // An anonymous class with no binding still has an isolated this value.
                    let body_scope = self.block(scope);
                    self.index.scopes[body_scope].receiver = None;
                    self.walk_children(body_scope, node);
                } else {
                    self.function(scope, node, None, None);
                }
            }
            "variable_declarator" => self.variable(scope, node),
            "statement_block" | "switch_body" | "for_statement" | "class_static_block" => {
                let scope = self.block(scope);
                if node.kind() == "class_static_block" {
                    self.index.scopes[scope].var_scope = scope;
                }
                self.walk_children(scope, node);
            }
            "catch_clause" => {
                let scope = self.block(scope);
                if let Some(parameter) = field("parameter") {
                    self.pattern(scope, parameter, Pattern::Declare(scope));
                }
                if let Some(body) = field("body") {
                    self.walk(scope, body, Relationship::Reference);
                }
            }
            "for_in_statement" => {
                let scope = self.block(scope);
                if let Some(left) = field("left") {
                    let pattern = field("kind").map_or(Pattern::Write, |kind| {
                        let declaration = if kind.kind() == "var" {
                            self.index.scopes[scope].var_scope
                        } else {
                            scope
                        };
                        Pattern::Declare(declaration)
                    });
                    self.pattern(scope, left, pattern);
                }
                for child in children(node).filter(|child| Some(*child) != field("left")) {
                    self.walk(scope, child, Relationship::Reference);
                }
            }
            "assignment_expression" | "augmented_assignment_expression" | "update_expression" => {
                if let Some(left) = field("left").or_else(|| field("argument")) {
                    self.pattern(scope, left, Pattern::Write);
                }
                if let Some(right) = field("right") {
                    self.walk(scope, right, Relationship::Reference);
                }
            }
            "unary_expression" if has_token(node, "delete") => {
                if let Some(target) = field("argument") {
                    self.pattern(scope, target, Pattern::Write);
                }
            }
            "call_expression" | "new_expression" => {
                if let Some(callee) = field("function") {
                    self.walk(scope, callee, Relationship::Call);
                } else if let Some(class) = field("constructor") {
                    self.walk(scope, class, Relationship::Construct);
                }
                if let Some(args) = field("arguments") {
                    self.walk(scope, args, Relationship::Reference);
                }
            }
            "class_heritage" => {
                if let Some(base) = first_child(node) {
                    self.walk(scope, base, Relationship::Inherit);
                }
            }
            "parenthesized_expression" => {
                if let Some(value) = first_child(node) {
                    self.walk(scope, value, relation);
                }
            }
            "member_expression" | "subscript_expression" => {
                self.index
                    .sites
                    .push(Site::Expression(scope, node, relation));
                self.walk_children(scope, node);
            }
            "identifier" | "shorthand_property_identifier" => {
                self.index
                    .sites
                    .push(Site::Expression(scope, node, relation));
            }
            "jsx_opening_element" | "jsx_self_closing_element" => {
                for child in children(node) {
                    // Lowercase JSX tag names refer to host elements.
                    if Some(child) == field("name")
                        && child.kind() == "identifier"
                        && self
                            .text(child)
                            .chars()
                            .next()
                            .is_some_and(char::is_lowercase)
                    {
                        continue;
                    }
                    self.walk(scope, child, Relationship::Reference);
                }
            }
            _ => self.walk_children(scope, node),
        }
    }

    fn pattern(&mut self, scope: ScopeId, node: Node<'src>, operation: Pattern) {
        let field = |name| node.child_by_field_name(name);
        match node.kind() {
            "identifier" | "shorthand_property_identifier_pattern" => {
                let name = self.text(node);
                match operation {
                    Pattern::Declare(declaration) => self.bind(declaration, name, Binding::Unknown),
                    Pattern::Write => self.index.writes.push((scope, name)),
                }
            }
            "array_pattern"
            | "object_pattern"
            | "rest_pattern"
            | "parenthesized_expression"
            | "formal_parameters" => {
                for child in children(node) {
                    self.pattern(scope, child, operation);
                }
            }
            "assignment_pattern" | "object_assignment_pattern" | "pair_pattern" => {
                let binding = if node.kind() == "pair_pattern" {
                    field("value")
                } else {
                    field("left")
                };
                for child in children(node) {
                    if Some(child) == binding {
                        self.pattern(scope, child, operation);
                    } else {
                        self.walk(scope, child, Relationship::Reference);
                    }
                }
            }
            // The receiver and computed key are reads even when the property is written.
            "member_expression" | "subscript_expression" => {
                if matches!(operation, Pattern::Write) {
                    self.index.member_writes.push((scope, node));
                }
                self.walk_children(scope, node);
            }
            _ => {}
        }
    }

    fn variable(&mut self, scope: ScopeId, node: Node<'src>) {
        let Some(name) = node.child_by_field_name("name") else {
            return;
        };
        let declaration = node.parent();
        let declaration_scope =
            if declaration.is_some_and(|node| node.kind() == "variable_declaration") {
                self.index.scopes[scope].var_scope
            } else {
                scope
            };
        let value = node.child_by_field_name("value");
        if name.kind() != "identifier" {
            self.pattern(scope, name, Pattern::Declare(declaration_scope));
            if let Some(value) = value {
                self.walk(scope, value, Relationship::Reference);
            }
            return;
        }
        let name = self.text(name);
        if let Some(value) = value
            .map(unparenthesized)
            .filter(|node| is_definition(*node))
        {
            let symbol = self.definition(scope, value, name, Some(node));
            self.known_symbol(declaration_scope, name, symbol);
            return;
        }
        let is_const = declaration
            .and_then(|parent| parent.child_by_field_name("kind"))
            .is_some_and(|kind| kind.kind() == "const");
        let binding = if is_const {
            value.map_or(Binding::Unknown, |value| Binding::Alias(scope, value))
        } else {
            Binding::Unknown
        };
        self.bind(declaration_scope, name, binding);
        if let Some(value) = value {
            self.walk(scope, value, Relationship::Reference);
        }
    }

    fn definition(
        &mut self,
        scope: ScopeId,
        node: Node<'src>,
        name: &'src str,
        declarator: Option<Node<'src>>,
    ) -> SymbolId {
        let parent = self.index.scopes[scope].owner;
        let kind = if matches!(node.kind(), "class" | "class_declaration") {
            Kind::Class
        } else {
            Kind::Function
        };
        let signature = self.signature(node, declarator);
        let id = self.symbol(
            Some(parent),
            kind,
            name,
            declarator.unwrap_or(node),
            signature,
        );
        if kind == Kind::Class {
            self.class(scope, node, id);
        } else {
            self.function(scope, node, Some(id), None);
        }
        id
    }

    fn signature(&self, node: Node<'src>, declarator: Option<Node<'src>>) -> &'src str {
        let start = declarator.unwrap_or(node).start_byte();
        let end = node
            .child_by_field_name("body")
            .map_or(node.end_byte(), |body| body.start_byte());
        self.index.sources[self.file][start..end].trim()
    }

    fn function(
        &mut self,
        outer: ScopeId,
        node: Node<'src>,
        symbol: Option<SymbolId>,
        receiver: Option<Resolved>,
    ) {
        let owner = symbol.unwrap_or(self.index.scopes[outer].owner);
        let mut scope = self.scope(Some(outer), owner);
        if node.kind() != "arrow_function" {
            self.index.scopes[scope].receiver = receiver;
        }
        if let Some((name, symbol)) = node
            .child_by_field_name("name")
            .filter(|_| matches!(node.kind(), "function_expression" | "generator_function"))
            .zip(symbol)
        {
            self.known_symbol(scope, self.text(name), symbol);
            scope = self.block(scope);
        }
        if let Some(parameters) = node
            .child_by_field_name("parameters")
            .or_else(|| node.child_by_field_name("parameter"))
        {
            self.pattern(scope, parameters, Pattern::Declare(scope));
        }
        if let Some(body) = node.child_by_field_name("body") {
            let body_scope = self.block(scope);
            self.index.scopes[body_scope].var_scope = body_scope;
            self.walk(body_scope, body, Relationship::Reference);
        }
    }

    fn class(&mut self, outer: ScopeId, node: Node<'src>, class: SymbolId) {
        let scope = self.scope(Some(outer), class);
        // A class forces lexical name lookup to its own binding inside the body.
        if let Some(name) = node.child_by_field_name("name") {
            self.known_symbol(scope, self.text(name), class);
        }
        if let Some(base) = child_of_kind(node, "class_heritage").and_then(first_child) {
            self.index.symbols[class].heritage = Some((scope, base));
            self.walk(scope, base, Relationship::Inherit);
        }
        if let Some(body) = node.child_by_field_name("body") {
            for member in children(body) {
                let is_static =
                    has_token(member, "static") || member.kind() == "class_static_block";
                let receiver = if is_static {
                    Resolved::Symbol(class)
                } else {
                    Resolved::Instance(class)
                };
                let name = member
                    .child_by_field_name("name")
                    .or_else(|| member.child_by_field_name("property"));
                let simple_name = name.and_then(|name| self.member_name(name));
                if name.is_some_and(|name| name.kind() == "computed_property_name")
                    && simple_name.is_none()
                {
                    self.index.symbols[class].unknown_members[usize::from(is_static)] = true;
                }
                if let Some(name) = name.filter(|name| name.kind() == "computed_property_name") {
                    self.walk(scope, name, Relationship::Reference);
                }
                match member.kind() {
                    "method_definition" => {
                        let id = simple_name.map(|name| {
                            self.symbol(
                                Some(class),
                                Kind::Method,
                                name,
                                member,
                                self.signature(member, None),
                            )
                        });
                        if let Some(name) =
                            simple_name.filter(|name| *name != "constructor" || is_static)
                        {
                            let property_only =
                                has_token(member, "get") || has_token(member, "set");
                            self.member(
                                class,
                                is_static,
                                name,
                                if property_only { None } else { id },
                            );
                        }
                        self.function(scope, member, id, Some(receiver));
                    }
                    "field_definition" | "class_static_block" => {
                        let scope = self.block(scope);
                        self.index.scopes[scope].receiver = Some(receiver);
                        if let Some(name) = simple_name {
                            self.member(class, is_static, name, None);
                        }
                        if member.kind() == "class_static_block" {
                            self.walk(scope, member, Relationship::Reference);
                        } else if let Some(value) = member.child_by_field_name("value") {
                            self.walk(scope, value, Relationship::Reference);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn member_name(&self, node: Node<'src>) -> Option<&'src str> {
        match node.kind() {
            "property_identifier" | "private_property_identifier" => Some(self.text(node)),
            "string" => string_literal(self.text(node)),
            "computed_property_name" => first_child(node)
                .filter(|child| child.kind() == "string")
                .and_then(|child| string_literal(self.text(child))),
            _ => None,
        }
    }

    fn member(
        &mut self,
        class: SymbolId,
        is_static: bool,
        name: &'src str,
        symbol: Option<SymbolId>,
    ) {
        self.index.symbols[class]
            .members
            .entry((is_static, name))
            .and_modify(|existing| *existing = None)
            .or_insert(symbol);
    }

    fn import_path(&mut self, node: Node<'src>) -> Option<FileId> {
        let target = self
            .index
            .lookup_path(self.file, string_literal(self.text(node))?)?;
        if target != self.file {
            self.index
                .file_edges
                .entry((self.file, target))
                .or_default()
                .insert(node.start_position().row + 1);
        }
        Some(target)
    }

    fn import(&mut self, scope: ScopeId, node: Node<'src>) {
        let target = node
            .child_by_field_name("source")
            .and_then(|source| self.import_path(source));
        let line = node.start_position().row + 1;
        let Some(clause) = child_of_kind(node, "import_clause") else {
            if let Some(file) = target {
                self.index.sites.push(Site::Module(scope, file, line));
            }
            return;
        };
        for item in children(clause) {
            match item.kind() {
                "identifier" => self.import_binding(
                    scope,
                    item,
                    target.map(|file| Binding::Imported(file, "default")),
                    line,
                ),
                "namespace_import" => {
                    if let Some(name) = child_of_kind(item, "identifier") {
                        self.import_binding(
                            scope,
                            name,
                            target.map(|file| Binding::Known(Resolved::Namespace(file))),
                            line,
                        );
                    }
                }
                "named_imports" => {
                    for specifier in children(item).filter(|node| node.kind() == "import_specifier")
                    {
                        if let Some(name) = specifier.child_by_field_name("name") {
                            let alias = specifier.child_by_field_name("alias").unwrap_or(name);
                            let binding = target
                                .zip(self.import_name(name))
                                .map(|(file, name)| Binding::Imported(file, name));
                            self.import_binding(scope, alias, binding, line);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn import_binding(
        &mut self,
        scope: ScopeId,
        name: Node<'src>,
        binding: Option<Binding<'src>>,
        line: usize,
    ) {
        let name = self.text(name);
        self.bind(scope, name, binding.unwrap_or(Binding::Unknown));
        if binding.is_some() {
            self.index.sites.push(Site::Import(scope, name, line));
        }
    }

    fn import_name(&self, node: Node<'src>) -> Option<&'src str> {
        if node.kind() == "string" {
            string_literal(self.text(node))
        } else {
            Some(self.text(node))
        }
    }

    fn export(&mut self, scope: ScopeId, node: Node<'src>) {
        let source = node.child_by_field_name("source");
        let target = source.and_then(|source| self.import_path(source));
        if let Some(target) = target {
            self.index
                .sites
                .push(Site::Module(scope, target, node.start_position().row + 1));
        }
        let is_default = has_token(node, "default");
        if let Some(declaration) = node.child_by_field_name("declaration") {
            if let Some(name) = declaration.child_by_field_name("name") {
                let name = self.text(name);
                self.set_export(
                    if is_default { "default" } else { name },
                    Export::Local(name),
                );
            } else if !is_default {
                for declarator in
                    children(declaration).filter(|child| child.kind() == "variable_declarator")
                {
                    if let Some(name) = declarator
                        .child_by_field_name("name")
                        .filter(|node| node.kind() == "identifier")
                    {
                        let name = self.text(name);
                        self.set_export(name, Export::Local(name));
                    }
                }
            }
            self.walk(scope, declaration, Relationship::Reference);
        } else if let Some(value) = node.child_by_field_name("value") {
            let unwrapped = unparenthesized(value);
            let binding = if is_definition(unwrapped) {
                let name = unwrapped
                    .child_by_field_name("name")
                    .map_or("default", |name| self.text(name));
                Binding::Known(Resolved::Symbol(
                    self.definition(scope, unwrapped, name, None),
                ))
            } else {
                self.walk(scope, value, Relationship::Reference);
                Binding::Alias(scope, value)
            };
            self.set_export("default", Export::Value(binding));
        } else if let Some(clause) = child_of_kind(node, "export_clause") {
            for specifier in children(clause).filter(|node| node.kind() == "export_specifier") {
                if let Some(name) = specifier.child_by_field_name("name") {
                    let alias = specifier.child_by_field_name("alias").unwrap_or(name);
                    if let Some((name, alias)) = self.import_name(name).zip(self.import_name(alias))
                    {
                        let binding = match source {
                            Some(_) => Export::Value(
                                target
                                    .map_or(Binding::Unknown, |file| Binding::Imported(file, name)),
                            ),
                            None => Export::Local(name),
                        };
                        self.set_export(alias, binding);
                    }
                }
            }
        } else if let Some(namespace) = child_of_kind(node, "namespace_export")
            .and_then(first_child)
            .and_then(|name| self.import_name(name))
        {
            self.set_export(
                namespace,
                Export::Value(target.map_or(Binding::Unknown, |file| {
                    Binding::Known(Resolved::Namespace(file))
                })),
            );
        }
    }

    fn set_export(&mut self, name: &'src str, export: Export<'src>) {
        self.index.modules[self.file]
            .exports
            .entry(name)
            .and_modify(|existing| *existing = Export::Value(Binding::Unknown))
            .or_insert(export);
    }
}

#[derive(Clone, Copy)]
enum Pattern {
    Declare(ScopeId),
    Write,
}

fn is_definition(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "class" | "function_expression" | "generator_function" | "arrow_function"
    )
}

fn unparenthesized(mut node: Node<'_>) -> Node<'_> {
    while node.kind() == "parenthesized_expression" {
        let Some(inner) = first_child(node) else {
            break;
        };
        node = inner;
    }
    node
}
