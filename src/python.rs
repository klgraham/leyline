mod describe;
mod syntax;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Value, json};

use crate::{Graph, SourceFile};
use syntax::{Expr, Import};

type ScopeId = usize;
type Links = BTreeMap<(ScopeId, ScopeId, &'static str), BTreeSet<usize>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Module,
    Class,
    Method,
    Function,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Module => "module",
            Self::Class => "class",
            Self::Method => "method",
            Self::Function => "function",
        }
    }
}

struct Scope<'a> {
    parent: Option<ScopeId>,
    key: String,
    qualname: String,
    name: Cow<'a, str>,
    path: &'a str,
    kind: Kind,
    node: Expr<'a>,
    names: BTreeMap<String, Vec<Binding<'a>>>,
    fields: BTreeMap<String, Vec<Binding<'a>>>,
}

enum Binding<'a> {
    Definition(ScopeId),
    Instance(ScopeId),
    Import {
        module: String,
        member: Option<String>,
    },
    Expression {
        scope: ScopeId,
        value: Expr<'a>,
        annotation: bool,
    },
    Unknown,
}

#[derive(Clone)]
enum Resolved {
    Definition(ScopeId),
    Instance(ScopeId),
    Module(String),
}

enum Context<'a> {
    Scope(ScopeId),
    Local {
        parent: &'a Context<'a>,
        names: BTreeSet<String>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LookupKind {
    Binding,
    Field,
    Inherited,
}

type Lookup<'a> = (ScopeId, &'a str, LookupKind);

struct Index<'a> {
    modules: BTreeMap<String, &'a str>,
    scopes: Vec<Scope<'a>>,
    roots: BTreeMap<&'a str, ScopeId>,
    definitions: BTreeMap<(ScopeId, usize), ScopeId>,
    keys: BTreeSet<String>,
}

pub(crate) fn suite_error(text: &str, tree: &tree_sitter::Tree) -> Option<String> {
    syntax::suite_error(Expr::new(tree.root_node(), text))
}

pub fn analyze(files: &BTreeMap<String, SourceFile>, roots: &[String], graph: &mut Graph) {
    let python_files: BTreeMap<_, _> = files
        .iter()
        .filter(|(path, _)| path.ends_with(".py"))
        .map(|(path, file)| (path.as_str(), file))
        .collect();
    let (module_names, modules) = module_index(python_files.keys().copied(), roots);
    let mut index = Index {
        modules,
        scopes: Vec::new(),
        roots: BTreeMap::new(),
        definitions: BTreeMap::new(),
        keys: BTreeSet::new(),
    };
    let mut file_edges = BTreeMap::new();
    for (path, file) in python_files {
        let module = module_names.get(path).map(String::as_str);
        let package = package_name(path, module);
        let syntax = file
            .tree
            .as_ref()
            .filter(|tree| !tree.root_node().has_error())
            .map(|tree| Expr::new(tree.root_node(), &file.text));
        let parse_error = file
            .error
            .as_deref()
            .or(syntax.is_none().then_some("Invalid Python syntax"));
        let mut definitions = Vec::new();
        if let Some(syntax) = syntax.filter(|_| parse_error.is_none()) {
            for statement in syntax.children() {
                if let Some(definition) = statement.definition()
                    && let Some(name) = definition.field("name")
                {
                    definitions.push(json!({
                        "name": name.identifier(),
                        "kind": if definition.kind() == "class_definition" { "class" } else { "function" },
                        "line": definition.line(),
                    }));
                }
            }
            collect_file_edges(syntax, path, package, &index.modules, &mut file_edges);
            index.add_file(path, syntax, package);
        }
        graph.nodes.push(json!({
            "id": path, "module": module, "definitions": definitions, "parse_error": parse_error,
        }));
    }

    graph.edges.extend(
        file_edges
            .into_iter()
            .map(|((source, target), lines)| {
                json!({"importer": source, "dependency": target, "lines": lines})
            }),
    );
    graph
        .symbols
        .extend(index.scopes.iter().map(|scope| index.symbol(scope)));

    let mut links = Links::new();
    for root in index.roots.values().copied() {
        let references = References {
            index: &index,
            links: &mut links,
            owner: root,
        };
        references.visit(index.scopes[root].node, &Context::Scope(root), "references");
    }
    let mut edges: Vec<_> = links
        .into_iter()
        .map(|((source, target, kind), lines)| {
            (
                &index.scopes[source].key,
                &index.scopes[target].key,
                kind,
                lines,
            )
        })
        .collect();
    edges.sort_unstable_by(|a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)));
    graph.symbol_edges.extend(edges.into_iter().map(|(source, target, kind, lines)| {
        json!({"source": source, "target": target, "kind": kind, "lines": lines})
    }));
}

fn module_index<'a>(
    paths: impl IntoIterator<Item = &'a str> + Clone,
    roots: &[String],
) -> (BTreeMap<&'a str, String>, BTreeMap<String, &'a str>) {
    let mut names = BTreeMap::new();
    let mut modules = BTreeMap::new();
    for root in roots {
        let mut candidates = BTreeMap::new();
        for path in paths.clone() {
            let root = root.trim_end_matches('/');
            let relative = if matches!(root, "." | "") {
                Path::new(path)
            } else if let Ok(relative) = Path::new(path).strip_prefix(root) {
                relative
            } else {
                continue;
            };
            let Some(relative) = relative.to_str().and_then(|name| name.strip_suffix(".py")) else {
                continue;
            };
            let mut parts: Vec<_> = relative.split('/').collect();
            if parts.last() == Some(&"__init__") {
                parts.pop();
            }
            if parts.is_empty() || !parts.iter().all(|part| is_identifier(part)) {
                continue;
            }
            let name = parts.join(".");
            if path.ends_with("/__init__.py") {
                candidates.insert(name.clone(), path);
            } else {
                candidates.entry(name.clone()).or_insert(path);
            }
            names.entry(path).or_insert(name);
        }
        for (name, path) in candidates {
            modules.entry(name).or_insert(path);
        }
    }
    (names, modules)
}

fn is_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    chars
        .next()
        .is_some_and(|c| c == '_' || unicode_ident::is_xid_start(c))
        && chars.all(unicode_ident::is_xid_continue)
}

fn package_name<'a>(path: &str, module: Option<&'a str>) -> &'a str {
    let module = module.unwrap_or_default();
    if path.ends_with("/__init__.py") {
        module
    } else {
        module.rsplit_once('.').map_or("", |(package, _)| package)
    }
}

fn collect_file_edges<'a>(
    node: Expr<'_>,
    path: &'a str,
    package: &str,
    modules: &BTreeMap<String, &'a str>,
    edges: &mut BTreeMap<(&'a str, &'a str), BTreeSet<usize>>,
) {
    if let Some(import) = node.import() {
        match import {
            Import::Modules(names) => {
                for name in names {
                    if let Some(&target) = modules.get(&name.name)
                        && target != path
                    {
                        edges.entry((path, target)).or_default().insert(node.line());
                    }
                }
            }
            Import::Members {
                module,
                level,
                names,
            } => {
                if let Some(module) = absolute_module(package, &module, level) {
                    for name in names {
                        let member = format!("{module}.{}", name.name);
                        if let Some(&target) = modules.get(&member).or_else(|| modules.get(&module))
                            && target != path
                        {
                            edges.entry((path, target)).or_default().insert(node.line());
                        }
                    }
                }
            }
        }
    } else {
        for child in node.children() {
            collect_file_edges(child, path, package, modules, edges);
        }
    }
}

fn absolute_module(package: &str, module: &str, level: usize) -> Option<String> {
    if level == 0 {
        return Some(module.to_string());
    }
    if package.is_empty() {
        return None;
    }
    let mut base = package;
    for _ in 1..level {
        base = base.rsplit_once('.')?.0;
    }
    Some(if module.is_empty() {
        base.to_string()
    } else {
        format!("{base}.{module}")
    })
}

impl<'a> Index<'a> {
    fn add_file(&mut self, path: &'a str, node: Expr<'a>, package: &str) {
        let root = self.scopes.len();
        self.roots.insert(path, root);
        self.scopes.push(Scope {
            parent: None,
            key: path.to_string(),
            qualname: String::new(),
            name: Cow::Borrowed(path),
            path,
            kind: Kind::Module,
            node,
            names: BTreeMap::new(),
            fields: BTreeMap::new(),
        });
        self.collect(root, node, package);
    }

    fn add_definition(
        &mut self,
        parent: ScopeId,
        statement: Expr<'a>,
        node: Expr<'a>,
        package: &str,
    ) {
        let Some(name) = node.field("name") else {
            return;
        };
        let name = name.identifier();
        let owner = &self.scopes[parent];
        let qualname = if owner.qualname.is_empty() {
            name.to_string()
        } else {
            format!("{}.{name}", owner.qualname)
        };
        let path = owner.path;
        let mut key = format!("{path}::{qualname}");
        if !self.keys.insert(key.clone()) {
            key = format!("{key}@{}", node.line());
            self.keys.insert(key.clone());
        }
        let kind = if node.kind() == "class_definition" {
            Kind::Class
        } else if owner.kind == Kind::Class {
            Kind::Method
        } else {
            Kind::Function
        };
        let id = self.scopes.len();
        let mut scope = Scope {
            parent: Some(parent),
            key,
            qualname,
            name,
            path,
            kind,
            node,
            names: BTreeMap::new(),
            fields: BTreeMap::new(),
        };
        if kind != Kind::Class {
            let decorators: Vec<_> = statement.decorators().map(syntax::render).collect();
            let is_static = decorators
                .iter()
                .any(|name| matches!(name.as_str(), "staticmethod" | "builtins.staticmethod"));
            let is_class = decorators.iter().any(|name| name == "classmethod");
            for (position, arg) in node.parameters().enumerate() {
                let binding =
                    if position == 0 && arg.positional && kind == Kind::Method && !is_static {
                        if is_class {
                            Binding::Definition(parent)
                        } else {
                            Binding::Instance(parent)
                        }
                    } else if let Some(value) = arg.annotation {
                        Binding::Expression {
                            scope: parent,
                            value,
                            annotation: true,
                        }
                    } else {
                        Binding::Unknown
                    };
                scope
                    .names
                    .entry(arg.name.into_owned())
                    .or_default()
                    .push(binding);
            }
        }
        self.definitions.insert((parent, node.node.id()), id);
        self.bind(parent, &scope.name, Binding::Definition(id));
        self.scopes.push(scope);
        if let Some(body) = node.field("body") {
            self.collect(id, body, package);
        }
    }

    fn bind(&mut self, scope: ScopeId, name: &str, binding: Binding<'a>) {
        self.scopes[scope]
            .names
            .entry(name.to_string())
            .or_default()
            .push(binding);
    }

    fn collect(&mut self, scope: ScopeId, node: Expr<'a>, package: &str) {
        if let Some(definition) = node.definition() {
            self.add_definition(scope, node, definition, package);
            return;
        }
        if let Some(import) = node.import() {
            match import {
                Import::Modules(names) => {
                    for name in names {
                        let fallback = name.name.split('.').next().unwrap_or_default();
                        let module = name.alias.as_ref().map_or(fallback, |_| name.name.as_str());
                        self.bind(
                            scope,
                            name.alias.as_deref().unwrap_or(fallback),
                            Binding::Import {
                                module: module.to_string(),
                                member: None,
                            },
                        );
                    }
                }
                Import::Members {
                    module,
                    level,
                    names,
                } => {
                    let module = absolute_module(package, &module, level).unwrap_or_default();
                    for name in names {
                        self.bind(
                            scope,
                            name.alias.as_deref().unwrap_or(&name.name),
                            Binding::Import {
                                module: module.clone(),
                                member: Some(name.name.clone()),
                            },
                        );
                    }
                }
            }
            return;
        }
        match node.kind() {
            "assignment" => {
                let (value, annotation) = if let Some(value) = node.field("type") {
                    (Some(value), true)
                } else {
                    let mut value = node.field("right");
                    while let Some(chain) = value.filter(|n| n.kind() == "assignment") {
                        value = chain.field("right");
                    }
                    (value, false)
                };
                if let (Some(value), Some(left)) = (value, node.field("left")) {
                    self.assign(
                        scope,
                        left,
                        Binding::Expression {
                            scope,
                            value,
                            annotation,
                        },
                    );
                }
                if let Some(right) = node
                    .field("right")
                    .filter(|right| right.kind() == "assignment")
                {
                    self.collect(scope, right, package);
                }
            }
            "augmented_assignment" | "for_statement" => {
                if let Some(left) = node.field("left") {
                    self.unknown_target(scope, left);
                }
                for child in node
                    .children()
                    .filter(|child| Some(*child) != node.field("left"))
                {
                    self.collect(scope, child, package);
                }
            }
            "as_pattern" => {
                if let Some(alias) = node.pattern_alias() {
                    self.unknown_target(scope, alias);
                    for child in node.children().filter(|child| *child != alias) {
                        self.collect(scope, child, package);
                    }
                }
            }
            "delete_statement" => {
                for child in node.children() {
                    self.unknown_target(scope, child);
                }
            }
            "named_expression" => {
                if let Some(name) = node.field("name") {
                    self.bind(scope, &name.identifier(), Binding::Unknown);
                }
                if let Some(value) = node.field("value") {
                    self.collect(scope, value, package);
                }
            }
            "class_pattern" | "keyword_pattern" => {
                for child in node.children().skip(1) {
                    self.collect(scope, child, package);
                }
            }
            "dotted_name" if node.children().count() == 1 => {
                // Single names in a match pattern capture a local. The class and
                // keyword name positions are handled by their parent patterns.
                self.bind(scope, &node.identifier(), Binding::Unknown);
            }
            "lambda"
            | "list_comprehension"
            | "dictionary_comprehension"
            | "set_comprehension"
            | "generator_expression" => {}
            _ => {
                for child in node.children() {
                    self.collect(scope, child, package);
                }
            }
        }
    }

    fn assign(&mut self, scope: ScopeId, target: Expr<'a>, binding: Binding<'a>) {
        let target = target.unwrapped();
        if target.kind() == "identifier" {
            self.bind(scope, &target.identifier(), binding);
        } else if let Some((receiver, field)) = target.attribute()
            && receiver.unwrapped().kind() == "identifier"
        {
            if let Some([Binding::Instance(class)]) = self.scopes[scope]
                .names
                .get(receiver.unwrapped().identifier().as_ref())
                .map(Vec::as_slice)
            {
                let class = *class;
                self.scopes[class]
                    .fields
                    .entry(field.into_owned())
                    .or_default()
                    .push(binding);
            }
        } else {
            self.unknown_target(scope, target);
        }
    }

    fn unknown_target(&mut self, scope: ScopeId, target: Expr<'a>) {
        match target.kind() {
            "identifier" => self.bind(scope, &target.identifier(), Binding::Unknown),
            "tuple"
            | "list"
            | "tuple_pattern"
            | "list_pattern"
            | "pattern_list"
            | "expression_list"
            | "parenthesized_expression"
            | "as_pattern_target"
            | "list_splat"
            | "list_splat_pattern" => {
                for child in target.children() {
                    self.unknown_target(scope, child);
                }
            }
            _ => {}
        }
    }

    fn symbol(&self, scope: &Scope<'_>) -> Value {
        let docs = describe::docstring(scope.node).unwrap_or_default();
        let summary = if docs.is_empty() {
            describe::summary(scope.node)
        } else {
            docs.split("\n\n").next().unwrap_or_default().to_string()
        };
        let parent = scope.parent.map(|id| self.scopes[id].key.as_str());
        json!({
            "id": scope.key,
            "parent": parent,
            "file": scope.path,
            "name": scope.name,
            "qualname": scope.qualname,
            "kind": scope.kind.label(),
            "line": if parent.is_some() { scope.node.line() } else { 1 },
            "end_line": parent.map(|_| scope.node.end_line()),
            "signature": if parent.is_some() { describe::signature(scope.node, &scope.name) } else { String::new() },
            "docstring": docs,
            "summary": summary,
        })
    }

    fn binding(
        &self,
        scope: ScopeId,
        name: &str,
        seen: &[Lookup<'_>],
        field: bool,
    ) -> Option<Resolved> {
        let current = &self.scopes[scope];
        let bindings = if field {
            &current.fields
        } else {
            &current.names
        };
        let [binding] = bindings.get(name)?.as_slice() else {
            return None;
        };
        let kind = if field {
            LookupKind::Field
        } else {
            LookupKind::Binding
        };
        // A binding can revisit the same names through imports or annotations.
        if seen.contains(&(scope, name, kind)) {
            return None;
        }
        let mut chain = seen.to_vec();
        chain.push((scope, name, kind));
        match binding {
            Binding::Definition(id) => Some(Resolved::Definition(*id)),
            Binding::Instance(id) => Some(Resolved::Instance(*id)),
            Binding::Import {
                module,
                member: None,
            } => Some(Resolved::Module(module.clone())),
            Binding::Import {
                module,
                member: Some(member),
            } => self.member(Resolved::Module(module.clone()), member, &chain),
            Binding::Expression {
                scope,
                value,
                annotation: false,
            } => self.resolve(*value, &Context::Scope(*scope), &chain),
            Binding::Expression {
                scope,
                value,
                annotation: true,
            } => {
                let context = Context::Scope(*scope);
                let result = if let Some(string) = syntax::string_value(*value) {
                    syntax::parse_annotation(&string, value.line(), |expr| {
                        self.resolve(expr, &context, &chain)
                    })
                    .flatten()
                } else {
                    self.resolve(*value, &context, &chain)
                };
                self.instance(result)
            }
            Binding::Unknown => None,
        }
    }

    fn instance(&self, value: Option<Resolved>) -> Option<Resolved> {
        match value {
            Some(Resolved::Definition(id)) if self.scopes[id].kind == Kind::Class => {
                Some(Resolved::Instance(id))
            }
            _ => None,
        }
    }

    fn member(&self, base: Resolved, name: &str, seen: &[Lookup<'_>]) -> Option<Resolved> {
        let class = match base {
            Resolved::Module(module) => {
                if let Some(id) = self
                    .modules
                    .get(&module)
                    .and_then(|path| self.roots.get(path))
                    && self.scopes[*id].names.contains_key(name)
                {
                    return self.binding(*id, name, seen, false);
                }
                return Some(Resolved::Module(format!("{module}.{name}")));
            }
            Resolved::Instance(id) => {
                if self.scopes[id].fields.contains_key(name) {
                    return self.binding(id, name, seen, true);
                }
                id
            }
            Resolved::Definition(id) if self.scopes[id].kind == Kind::Class => id,
            Resolved::Definition(_) => return None,
        };
        let scope = &self.scopes[class];
        if scope.names.contains_key(name) {
            return self.binding(class, name, seen, false);
        }
        let mut bases = scope.node.bases();
        let base = bases.next()?;
        if bases.next().is_some() || seen.contains(&(class, name, LookupKind::Inherited)) {
            return None;
        }
        let mut chain = seen.to_vec();
        chain.push((class, name, LookupKind::Inherited));
        let parent = self.resolve(base, &Context::Scope(scope.parent?), &chain)?;
        self.member(parent, name, &chain)
    }

    fn outer_scope(&self, id: ScopeId) -> Option<ScopeId> {
        let mut parent = self.scopes[id].parent;
        while let Some(id) = parent.filter(|id| self.scopes[*id].kind == Kind::Class) {
            parent = self.scopes[id].parent;
        }
        parent
    }

    fn name(&self, context: &Context<'_>, name: &str, seen: &[Lookup<'_>]) -> Option<Resolved> {
        match context {
            Context::Local { parent, names } => {
                if names.contains(name) {
                    None
                } else if let Context::Scope(id) = **parent
                    && self.scopes[id].kind == Kind::Class
                {
                    self.outer_scope(id)
                        .and_then(|outer| self.name(&Context::Scope(outer), name, seen))
                } else {
                    self.name(parent, name, seen)
                }
            }
            Context::Scope(id) => {
                let mut scope = Some(*id);
                while let Some(id) = scope {
                    if self.scopes[id].names.contains_key(name) {
                        return self.binding(id, name, seen, false);
                    }
                    scope = self.outer_scope(id);
                }
                None
            }
        }
    }

    fn resolve(
        &self,
        expr: Expr<'_>,
        context: &Context<'_>,
        seen: &[Lookup<'_>],
    ) -> Option<Resolved> {
        let expr = expr.unwrapped();
        match expr.kind() {
            "identifier" => self.name(context, &expr.identifier(), seen),
            "attribute" => {
                let (object, name) = expr.attribute()?;
                let base = self.resolve(object, context, seen)?;
                self.member(base, &name, seen)
            }
            "dotted_name" => {
                let mut parts = expr.children();
                let first = parts.next()?;
                let mut base = self.name(context, &first.identifier(), seen)?;
                for name in parts {
                    base = self.member(base, &name.identifier(), seen)?;
                }
                Some(base)
            }
            "call" => {
                let function = expr.field("function")?.unwrapped();
                if function.kind() == "identifier"
                    && function.identifier() == "super"
                    && expr
                        .field("arguments")
                        .is_some_and(|args| args.children().next().is_none())
                    && let Context::Scope(id) = context
                    && self.scopes[*id].kind == Kind::Method
                {
                    let mut ancestor = Some(*id);
                    while let Some(id) =
                        ancestor.filter(|id| !self.scopes[*id].names.contains_key("super"))
                    {
                        ancestor = self.scopes[id].parent;
                    }
                    let class = &self.scopes[self.scopes[*id].parent?];
                    let mut bases = class.node.bases();
                    if ancestor.is_none()
                        && let Some(base) = bases.next().filter(|_| bases.next().is_none())
                    {
                        return self.instance(self.resolve(
                            base,
                            &Context::Scope(class.parent?),
                            seen,
                        ));
                    }
                }
                let Resolved::Definition(id) = self.resolve(function, context, seen)? else {
                    return None;
                };
                let scope = &self.scopes[id];
                match scope.kind {
                    Kind::Class => Some(Resolved::Instance(id)),
                    Kind::Method | Kind::Function => {
                        let returns = scope.node.field("return_type")?.unwrapped();
                        if returns.kind() == "identifier" {
                            self.instance(self.resolve(
                                returns,
                                &Context::Scope(scope.parent?),
                                seen,
                            ))
                        } else {
                            None
                        }
                    }
                    Kind::Module => None,
                }
            }
            _ => None,
        }
    }
}

struct References<'a, 'graph> {
    index: &'graph Index<'a>,
    links: &'graph mut Links,
    owner: ScopeId,
}

impl References<'_, '_> {
    fn visit(mut self, node: Expr<'_>, context: &Context<'_>, relation: &'static str) {
        self.expression(node, context, relation);
    }

    fn record(&mut self, to: Option<Resolved>, node: Expr<'_>, mut relation: &'static str) {
        if let Some(Resolved::Definition(id)) = to {
            if relation == "calls" && self.index.scopes[id].kind == Kind::Class {
                relation = "constructs";
            }
            self.links
                .entry((self.owner, id, relation))
                .or_default()
                .insert(node.line());
        }
    }

    fn link(&mut self, node: Expr<'_>, context: &Context<'_>, relation: &'static str) {
        self.record(self.index.resolve(node, context, &[]), node, relation);
    }

    fn annotation(&mut self, node: Expr<'_>, context: &Context<'_>) {
        if let Some(text) = syntax::string_value(node)
            && syntax::parse_annotation(&text, node.unwrapped().line(), |expr| {
                self.expression(expr, context, "annotates");
            })
            .is_some()
        {
            return;
        }
        self.expression(node, context, "annotates");
    }

    fn declaration(&mut self, statement: Expr<'_>, node: Expr<'_>, parent: ScopeId) {
        let Some(&id) = self.index.definitions.get(&(parent, node.node.id())) else {
            return;
        };
        let previous_owner = self.owner;
        self.owner = id;
        let context = Context::Scope(parent);
        for decorator in statement.decorators() {
            self.expression(decorator, &context, "decorated by");
        }
        if node.kind() == "class_definition" {
            for base in node.bases() {
                self.expression(base, &context, "inherits");
            }
            if let Some(args) = node.field("superclasses") {
                for arg in args
                    .children()
                    .filter(|arg| matches!(arg.kind(), "keyword_argument" | "dictionary_splat"))
                {
                    self.expression(arg, &context, "references");
                }
            }
        } else {
            for annotation in node.parameters().filter_map(|arg| arg.annotation) {
                self.annotation(annotation, &context);
            }
            if let Some(returns) = node.field("return_type") {
                self.annotation(returns, &context);
            }
            for default in node.parameters().filter_map(|arg| arg.default) {
                self.expression(default, &context, "references");
            }
        }
        if let Some(body) = node.field("body") {
            self.expression(body, &Context::Scope(id), "references");
        }
        self.owner = previous_owner;
    }

    fn expression(&mut self, node: Expr<'_>, context: &Context<'_>, relation: &'static str) {
        if let Some(definition) = node.definition()
            && let Context::Scope(parent) = context
        {
            self.declaration(node, definition, *parent);
            return;
        }
        match node.kind() {
            "identifier" => self.link(node, context, relation),
            "attribute" => {
                self.link(node, context, relation);
                if let Some((base, _)) = node.attribute() {
                    self.expression(base, context, "references");
                }
            }
            "call" => {
                if let Some(function) = node.field("function") {
                    let relation = if relation == "decorated by" {
                        relation
                    } else {
                        "calls"
                    };
                    self.expression(function, context, relation);
                }
                if let Some(args) = node.field("arguments") {
                    self.expression(args, context, "references");
                }
            }
            "keyword_argument" | "named_expression" => {
                if let Some(value) = node.field("value") {
                    self.expression(value, context, relation);
                }
            }
            "assignment" | "augmented_assignment" => {
                if let Some(annotation) = node.field("type") {
                    self.annotation(annotation, context);
                }
                if let Some(left) = node.field("left") {
                    self.target(left, context, relation);
                }
                if let Some(right) = node.field("right") {
                    self.expression(right, context, "references");
                }
            }
            "for_statement" => {
                if let Some(left) = node.field("left") {
                    self.target(left, context, relation);
                }
                for child in node
                    .children()
                    .filter(|child| Some(*child) != node.field("left"))
                {
                    self.expression(child, context, relation);
                }
            }
            "as_pattern" => {
                let alias = node.pattern_alias();
                for child in node.children().filter(|child| Some(*child) != alias) {
                    self.expression(child, context, relation);
                }
                if let Some(alias) = alias {
                    self.target(alias, context, relation);
                }
            }
            "delete_statement" => {
                for target in node.children() {
                    self.target(target, context, relation);
                }
            }
            "import_statement" | "global_statement" | "nonlocal_statement" => {}
            "import_from_statement" | "future_import_statement" => {
                if let Context::Scope(scope) = context
                    && let Some(Import::Members { names, .. }) = node.import()
                {
                    for name in names {
                        let target = self.index.binding(
                            *scope,
                            name.alias.as_deref().unwrap_or(&name.name),
                            &[],
                            false,
                        );
                        self.record(target, node, "imports");
                    }
                }
            }
            "lambda" => {
                for default in node.parameters().filter_map(|arg| arg.default) {
                    self.expression(default, context, "references");
                }
                let child = Context::Local {
                    parent: context,
                    names: node.parameters().map(|arg| arg.name.into_owned()).collect(),
                };
                if let Some(body) = node.field("body") {
                    self.expression(body, &child, relation);
                }
            }
            "list_comprehension"
            | "dictionary_comprehension"
            | "set_comprehension"
            | "generator_expression" => {
                self.comprehension(node, context, relation);
            }
            "dotted_name" if node.children().count() > 1 => {
                self.dotted_relation(node, context, relation)
            }
            "dotted_name" => {}
            "class_pattern" => {
                if let Some(class) = node.children().next() {
                    self.dotted_relation(class, context, relation);
                }
                for child in node.children().skip(1) {
                    self.expression(child, context, relation);
                }
            }
            "keyword_pattern" => {
                for child in node.children().skip(1) {
                    self.expression(child, context, relation);
                }
            }
            "splat_pattern" => {}
            _ => {
                for child in node.children() {
                    self.expression(child, context, relation);
                }
            }
        }
    }

    fn dotted_relation(&mut self, node: Expr<'_>, context: &Context<'_>, relation: &'static str) {
        let mut children = node.children();
        if let Some(first) = children.next() {
            let mut result = self.index.resolve(first, context, &[]);
            for name in children {
                self.record(result.clone(), node, "references");
                result = result.and_then(|base| self.index.member(base, &name.identifier(), &[]));
            }
            self.record(result, node, relation);
        }
    }

    fn target(&mut self, node: Expr<'_>, context: &Context<'_>, relation: &'static str) {
        match node.kind() {
            "identifier" => {}
            "tuple"
            | "list"
            | "tuple_pattern"
            | "list_pattern"
            | "pattern_list"
            | "expression_list"
            | "parenthesized_expression"
            | "list_splat"
            | "as_pattern_target"
            | "list_splat_pattern" => {
                for child in node.children() {
                    self.target(child, context, relation);
                }
            }
            _ => self.expression(node, context, relation),
        }
    }

    fn comprehension(&mut self, node: Expr<'_>, context: &Context<'_>, relation: &'static str) {
        let mut child = Context::Local {
            parent: context,
            names: BTreeSet::new(),
        };
        for clause in node
            .children()
            .filter(|clause| Some(*clause) != node.field("body"))
        {
            if clause.kind() == "for_in_clause" {
                for iterable in clause.fields("right").filter(|expr| expr.node.is_named()) {
                    self.expression(iterable, &child, relation);
                }
                if let Some(target) = clause.field("left")
                    && let Context::Local { names, .. } = &mut child
                {
                    let mut parts = vec![target];
                    while let Some(part) = parts.pop() {
                        if part.kind() == "identifier" {
                            names.insert(part.identifier().into_owned());
                        } else if let Some((object, _)) = part.attribute() {
                            parts.push(object);
                        } else {
                            parts.extend(part.children());
                        }
                    }
                }
            } else {
                self.expression(clause, &child, relation);
            }
        }
        if let Some(body) = node.field("body") {
            self.expression(body, &child, relation);
        }
    }
}
