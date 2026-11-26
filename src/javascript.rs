use crate::GraphWriter;
use crate::syntax::AnalysisFile;
use crate::syntax::Node;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

mod collect;
use collect::collect;

const EXTENSIONS: [&str; 4] = ["js", "jsx", "mjs", "cjs"];

type ScopeId = usize;
type SymbolId = usize;
type FileId = usize;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Module,
    Class,
    Function,
    Method,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Module => "module",
            Self::Class => "class",
            Self::Function => "function",
            Self::Method => "method",
        }
    }
}

struct Symbol<'src> {
    id: String,
    file: FileId,
    name: &'src str,
    qualname: String,
    parent: Option<SymbolId>,
    kind: Kind,
    line: usize,
    end_line: usize,
    signature: String,
    docstring: String,
    constructable: bool,
    heritage: Option<(ScopeId, Node<'src>)>,
    members: HashMap<(bool, &'src str), Option<SymbolId>>,
    unknown_members: [bool; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Resolved {
    Symbol(SymbolId),
    Instance(SymbolId),
    Namespace(FileId),
}

#[derive(Clone, Copy)]
enum Binding<'src> {
    Known(Resolved),
    Imported(FileId, &'src str),
    Alias(ScopeId, Node<'src>),
    Unknown,
}

struct Scope<'src> {
    parent: Option<ScopeId>,
    owner: SymbolId,
    var_scope: ScopeId,
    receiver: Option<Resolved>,
    bindings: HashMap<&'src str, Binding<'src>>,
}

#[derive(Clone, Copy)]
enum Export<'src> {
    Local(&'src str),
    Value(Binding<'src>),
}

struct Module<'src> {
    path: &'src str,
    scope: Option<ScopeId>,
    exports: HashMap<&'src str, Export<'src>>,
}

#[derive(Clone, Copy)]
enum Relationship {
    Reference,
    Call,
    Construct,
    Inherit,
}

enum Site<'src> {
    Expression(ScopeId, Node<'src>, Relationship),
    Import(ScopeId, &'src str, usize),
    Module(ScopeId, FileId, usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Resolution<'src> {
    Binding(ScopeId, &'src str),
    Export(FileId, &'src str),
    Heritage(SymbolId),
}

#[derive(Default)]
struct Index<'src> {
    modules: Vec<Module<'src>>,
    symbols: Vec<Symbol<'src>>,
    scopes: Vec<Scope<'src>>,
    paths: HashMap<&'src str, FileId>,
    ids: HashSet<String>,
    sources: Vec<&'src str>,
    sites: Vec<Site<'src>>,
    writes: Vec<(ScopeId, &'src str)>,
    member_writes: Vec<(ScopeId, Node<'src>)>,
    file_edges: BTreeMap<(FileId, FileId), BTreeSet<usize>>,
}

pub fn analyze(
    files: &BTreeMap<String, AnalysisFile>,
    graph: &mut impl GraphWriter,
) -> anyhow::Result<()> {
    let js_files: Vec<_> = files
        .iter()
        .filter(|(path, _)| matches!(Path::new(path).extension().and_then(|ext| ext.to_str()), Some(ext) if EXTENSIONS.contains(&ext)))
        .collect();
    let mut index = Index::default();
    for (file, (path, source)) in js_files.iter().enumerate() {
        index.paths.insert(path, file);
        index.sources.push(source.text);
        index.modules.push(Module {
            path,
            scope: None,
            exports: HashMap::new(),
        });
    }
    for (file, (_, source)) in js_files.iter().enumerate() {
        if let Some(root) = source.root {
            collect(&mut index, file, root);
        }
    }

    if graph.wants_references() {
        // A later assignment, including one in a nested function, makes a binding ambiguous.
        for (scope, name) in std::mem::take(&mut index.writes) {
            if let Some(scope) = index.binding_scope(scope, name) {
                index.scopes[scope].bindings.insert(name, Binding::Unknown);
            }
        }
        index.invalidate_member_writes();
    }

    let mut children: HashMap<SymbolId, Vec<&Symbol<'_>>> = HashMap::new();
    for symbol in &index.symbols {
        if let Some(parent) = symbol.parent {
            children.entry(parent).or_default().push(symbol);
        }
    }
    for (file, (path, source)) in js_files.into_iter().enumerate() {
        let definitions: Vec<_> = index.modules[file]
            .scope
            .and_then(|scope| children.get(&index.scopes[scope].owner))
            .into_iter()
            .flatten()
            .map(|symbol| json!({"name": symbol.name, "kind": symbol.kind.label(), "line": symbol.line}))
            .collect();
        graph.node(json!({
            "id": path, "module": path.rsplit_once('.').map(|(stem, _)| stem),
            "definitions": definitions, "parse_error": source.error,
        }))?;
    }

    for (id, symbol) in index.symbols.iter().enumerate() {
        let summary = if !symbol.docstring.is_empty() {
            symbol
                .docstring
                .split("\n\n")
                .next()
                .unwrap_or("")
                .to_owned()
        } else if let Some(members) = children.get(&id) {
            let names = members
                .iter()
                .take(4)
                .map(|member| member.name)
                .collect::<Vec<_>>();
            let more = if members.len() > names.len() {
                format!(" and {} more", members.len() - names.len())
            } else {
                String::new()
            };
            format!("Defines {}{more}.", names.join(", "))
        } else {
            String::new()
        };
        graph.symbol(json!({
            "id": symbol.id, "parent": symbol.parent.map(|parent| &index.symbols[parent].id),
            "file": index.modules[symbol.file].path, "name": symbol.name,
            "qualname": symbol.qualname, "kind": symbol.kind.label(), "line": symbol.line,
            "end_line": symbol.end_line, "signature": symbol.signature,
            "docstring": symbol.docstring, "summary": summary,
        }))?;
    }
    if !graph.wants_references() {
        return Ok(());
    }
    for ((source, target), lines) in &index.file_edges {
        graph.import(json!({
            "importer": index.modules[*source].path, "dependency": index.modules[*target].path,
            "lines": lines,
        }))?;
    }

    let mut links: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for site in &index.sites {
        if let Some((source, target, kind, line)) = index.resolve_site(site) {
            links
                .entry((source, target, kind))
                .or_default()
                .insert(line);
        }
    }
    for ((source, target, kind), lines) in links {
        graph
            .reference(json!({"source": source, "target": target, "kind": kind, "lines": lines}))?;
    }
    Ok(())
}

impl<'src> Index<'src> {
    fn text(&self, scope: ScopeId, node: Node<'src>) -> &'src str {
        let file = self.symbols[self.scopes[scope].owner].file;
        &self.sources[file][node.byte_range()]
    }

    fn lookup_path(&self, file: FileId, specifier: &str) -> Option<FileId> {
        if !specifier.starts_with("./") && !specifier.starts_with("../") {
            return None;
        }
        let parent = self.modules[file]
            .path
            .rsplit_once('/')
            .map_or("", |(dir, _)| dir);
        let mut parts: Vec<_> = parent.split('/').filter(|part| !part.is_empty()).collect();
        for part in specifier.split('/') {
            match part {
                "." | "" => {}
                ".." => {
                    parts.pop()?;
                }
                part => parts.push(part),
            }
        }
        let path = parts.join("/");
        if let Some(file) = self
            .paths
            .get(path.as_str())
            .filter(|_| !specifier.ends_with('/'))
        {
            return Some(*file);
        }
        if !specifier.ends_with('/') && Path::new(&path).extension().is_none() {
            let mut matches = EXTENSIONS
                .iter()
                .filter_map(|ext| self.paths.get(format!("{path}.{ext}").as_str()));
            if let Some(first) = matches.next() {
                return matches.next().is_none().then_some(*first);
            }
        }
        let mut matches = EXTENSIONS.iter().filter_map(|ext| {
            let sep = if path.is_empty() { "" } else { "/" };
            self.paths.get(format!("{path}{sep}index.{ext}").as_str())
        });
        let first = *matches.next()?;
        matches.next().is_none().then_some(first)
    }

    fn binding_scope(&self, scope: ScopeId, name: &str) -> Option<ScopeId> {
        let mut scope = Some(scope);
        while let Some(id) = scope {
            if self.scopes[id].bindings.contains_key(name) {
                return Some(id);
            }
            scope = self.scopes[id].parent;
        }
        None
    }

    fn resolve_site(&self, site: &Site<'src>) -> Option<(&str, &str, &'static str, usize)> {
        let mut seen = HashSet::new();
        let module_symbol = |file: FileId| -> Option<SymbolId> {
            Some(self.scopes[self.modules[file].scope?].owner)
        };
        let (scope, target, kind, line) = match *site {
            Site::Expression(scope, expression, relation) => {
                let Resolved::Symbol(target) =
                    self.resolve_expression(scope, expression, &mut seen)?
                else {
                    return None;
                };
                let class = self.symbols[target].kind == Kind::Class;
                let kind = match relation {
                    Relationship::Reference => "references",
                    Relationship::Call if !class => "calls",
                    Relationship::Construct if self.symbols[target].constructable => "constructs",
                    Relationship::Inherit if class => "inherits",
                    Relationship::Call | Relationship::Construct | Relationship::Inherit => {
                        return None;
                    }
                };
                (scope, target, kind, expression.start_position().row + 1)
            }
            Site::Import(scope, name, line) => {
                let target = match self.resolve_name(scope, name, &mut seen)? {
                    Resolved::Symbol(target) => target,
                    Resolved::Namespace(file) => module_symbol(file)?,
                    Resolved::Instance(_) => return None,
                };
                (scope, target, "imports", line)
            }
            Site::Module(scope, file, line) => (scope, module_symbol(file)?, "imports", line),
        };
        Some((
            &self.symbols[self.scopes[scope].owner].id,
            &self.symbols[target].id,
            kind,
            line,
        ))
    }

    fn resolve_name(
        &self,
        scope: ScopeId,
        name: &'src str,
        seen: &mut HashSet<Resolution<'src>>,
    ) -> Option<Resolved> {
        let scope = self.binding_scope(scope, name)?;
        let key = Resolution::Binding(scope, name);
        if !seen.insert(key) {
            return None;
        }
        let value = self.resolve_binding(self.scopes[scope].bindings[name], seen);
        seen.remove(&key);
        value
    }

    fn resolve_binding(
        &self,
        binding: Binding<'src>,
        seen: &mut HashSet<Resolution<'src>>,
    ) -> Option<Resolved> {
        match binding {
            Binding::Known(value) => Some(value),
            Binding::Alias(scope, node) => self.resolve_expression(scope, node, seen),
            Binding::Unknown => None,
            Binding::Imported(file, name) => {
                let key = Resolution::Export(file, name);
                if !seen.insert(key) {
                    return None;
                }
                let result =
                    self.modules[file]
                        .exports
                        .get(name)
                        .and_then(|export| match *export {
                            Export::Local(name) => {
                                self.resolve_name(self.modules[file].scope?, name, seen)
                            }
                            Export::Value(value) => self.resolve_binding(value, seen),
                        });
                seen.remove(&key);
                result
            }
        }
    }

    fn resolve_expression(
        &self,
        scope: ScopeId,
        expression: Node<'src>,
        seen: &mut HashSet<Resolution<'src>>,
    ) -> Option<Resolved> {
        let field = |name| expression.child_by_field_name(name);
        match expression.kind() {
            "identifier" | "shorthand_property_identifier" => {
                self.resolve_name(scope, self.text(scope, expression), seen)
            }
            "this" => self.scopes[scope].receiver,
            "parenthesized_expression" => {
                self.resolve_expression(scope, first_child(expression)?, seen)
            }
            "new_expression" => {
                let Resolved::Symbol(class) =
                    self.resolve_expression(scope, field("constructor")?, seen)?
                else {
                    return None;
                };
                (self.symbols[class].kind == Kind::Class).then_some(Resolved::Instance(class))
            }
            "member_expression" | "subscript_expression" => {
                let property = self.property_name(scope, expression)?;
                let object = field("object")?;
                if object.kind() == "super" {
                    let (class, is_static) = self.class_receiver(self.scopes[scope].receiver?)?;
                    return self.resolve_member(class, is_static, property, seen, true);
                }
                match self.resolve_expression(scope, object, seen)? {
                    Resolved::Namespace(file) => {
                        self.resolve_binding(Binding::Imported(file, property), seen)
                    }
                    receiver => {
                        let (class, is_static) = self.class_receiver(receiver)?;
                        self.resolve_member(class, is_static, property, seen, false)
                    }
                }
            }
            _ => None,
        }
    }

    fn property_name(&self, scope: ScopeId, access: Node<'src>) -> Option<&'src str> {
        if let Some(property) = access.child_by_field_name("property") {
            Some(self.text(scope, property))
        } else {
            let key = access
                .child_by_field_name("index")
                .filter(|node| node.kind() == "string")?;
            string_literal(self.text(scope, key))
        }
    }

    fn invalidate_member_writes(&mut self) {
        for (scope, access) in std::mem::take(&mut self.member_writes) {
            let Some(receiver) = access.child_by_field_name("object").and_then(|receiver| {
                if receiver.kind() == "super" {
                    self.scopes[scope].receiver
                } else {
                    self.resolve_expression(scope, receiver, &mut HashSet::new())
                }
            }) else {
                continue;
            };
            let Some((class, is_static)) = self.class_receiver(receiver) else {
                continue;
            };
            if let Some(name) = self.property_name(scope, access) {
                self.symbols[class].members.insert((is_static, name), None);
            } else {
                self.symbols[class].unknown_members[usize::from(is_static)] = true;
            }
        }
    }

    fn class_receiver(&self, receiver: Resolved) -> Option<(SymbolId, bool)> {
        match receiver {
            Resolved::Symbol(class) if self.symbols[class].kind == Kind::Class => {
                Some((class, true))
            }
            Resolved::Instance(class) => Some((class, false)),
            _ => None,
        }
    }

    fn base_class(
        &self,
        class: SymbolId,
        seen: &mut HashSet<Resolution<'src>>,
    ) -> Option<SymbolId> {
        let (scope, base) = self.symbols[class].heritage?;
        if !seen.insert(Resolution::Heritage(class)) {
            return None;
        }
        let resolved = self.resolve_expression(scope, base, seen);
        seen.remove(&Resolution::Heritage(class));
        match resolved {
            Some(Resolved::Symbol(base)) if self.symbols[base].kind == Kind::Class => Some(base),
            _ => None,
        }
    }

    fn resolve_member(
        &self,
        mut class: SymbolId,
        is_static: bool,
        name: &str,
        seen: &mut HashSet<Resolution<'src>>,
        from_super: bool,
    ) -> Option<Resolved> {
        let mut traversed = HashSet::new();
        if from_super {
            if name.starts_with('#') {
                return None;
            }
            traversed.insert(class);
            class = self.base_class(class, seen)?;
        }
        while traversed.insert(class) {
            let symbol = &self.symbols[class];
            if symbol.unknown_members[usize::from(is_static)] {
                return None;
            }
            if let Some(member) = symbol.members.get(&(is_static, name)) {
                return member.map(Resolved::Symbol);
            }
            if name.starts_with('#') {
                return None;
            }
            class = self.base_class(class, seen)?;
        }
        None
    }
}

fn children(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    node.children().filter(|n| n.is_named())
}

fn first_child(node: Node<'_>) -> Option<Node<'_>> {
    children(node).find(|child| child.kind() != "comment")
}

fn child_of_kind<'src>(node: Node<'src>, kind: &str) -> Option<Node<'src>> {
    children(node).find(|child| child.kind() == kind)
}

fn has_token(node: Node<'_>, token: &str) -> bool {
    node.children()
        .any(|child| !child.is_named() && child.kind() == token)
}

fn string_literal(text: &str) -> Option<&str> {
    let quote = text.as_bytes().first()?;
    if !matches!(quote, b'\'' | b'"') || text.as_bytes().last() != Some(quote) {
        return None;
    }
    let interior = text.get(1..text.len() - 1)?;
    (!interior.contains('\\')).then_some(interior)
}

#[cfg(test)]
mod tests;
