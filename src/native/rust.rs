use super::*;

type ModuleId = usize;

#[derive(Clone)]
enum Binding<'a> {
    Module(ModuleId),
    Symbol(SymbolId),
    Use(Vec<&'a str>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Parent {
    Root,
    Module(ModuleId),
    Ambiguous,
}

struct Module<'a> {
    file: File<'a>,
    body: Node<'a>,
    owner: SymbolId,
    parent: Option<Parent>,
    bindings: HashMap<&'a str, Option<Binding<'a>>>,
    declarations: Vec<(Node<'a>, Option<ModuleId>)>,
    uses: Vec<(Vec<&'a str>, usize)>,
}

#[derive(Clone, Copy)]
enum Target {
    Module(ModuleId),
    Symbol(SymbolId),
}

#[derive(Default)]
struct Index<'a> {
    paths: HashMap<&'a str, ModuleId>,
    modules: Vec<Module<'a>>,
    scopes: HashMap<usize, ModuleId>,
    owners: HashMap<usize, SymbolId>,
    members: HashMap<(SymbolId, &'a str), Option<SymbolId>>,
}

pub(super) fn analyze<'a>(files: &[File<'a>], output: &mut Output<'a>, references: bool) {
    let mut index = Index::default();
    for &file in files {
        let module = index.collect(file, file.root, file.owner, output);
        index.paths.insert(file.path, module);
    }
    // Cargo's conventional target files are separate roots. Attach modules reachable from those
    // roots first, then treat an unattached source file as its own root.
    let mut file_modules: Vec<_> = files.iter().map(|file| index.paths[file.path]).collect();
    file_modules.sort_by_key(|&module| {
        let path = index.modules[module].file.path;
        (!crate_entry(path), path.matches('/').count())
    });
    for module in file_modules {
        let path = index.modules[module].file.path;
        if crate_entry(path) || index.modules[module].parent.is_none() {
            index.attach(module, dir(path), Parent::Root, output);
        }
    }

    if references {
        for module in &index.modules {
            for (path, line) in &module.uses {
                let id = index.scopes[&module.body.id()];
                if let Some(target) = index.resolve(id, path) {
                    output.import(module.owner, index.owner(target), *line);
                }
            }
        }
    }
    for (module, data) in index.modules.iter().enumerate() {
        for node in children(data.body).filter(|node| node.kind() == "impl_item") {
            let ty = node.child_by_field_name("type");
            let target = ty
                .and_then(|ty| path_parts(data.file, ty))
                .and_then(|path| index.resolve(module, &path))
                .and_then(|target| match target {
                    Target::Symbol(id) if is_type(output.symbols[id].kind) => Some(id),
                    _ => None,
                });
            let parent = target.filter(|&id| output.symbols[id].path == data.file.path);
            if let Some(body) = node.child_by_field_name("body") {
                for method in children(body).filter(|node| node.kind() == "function_item") {
                    if let Some(name) = item_name(data.file, method) {
                        let owner = output.symbol(
                            data.file,
                            Some(parent.unwrap_or(data.owner)),
                            method,
                            name,
                            "method",
                            method.child_by_field_name("body"),
                        );
                        index.owners.insert(method.id(), owner);
                        if let Some(target) =
                            target.filter(|_| node.child_by_field_name("trait").is_none())
                        {
                            unique(&mut index.members, (target, name), owner);
                        }
                    }
                }
            }
        }
    }

    for &file in files {
        let mut locals = Locals::default();
        if references {
            collect_locals(file, file.root, &mut locals);
        }
        index.walk(
            file,
            file.root,
            index.paths[file.path],
            file.owner,
            references.then_some(&locals),
            output,
        );
    }
}

impl<'a> Index<'a> {
    fn collect(
        &mut self,
        file: File<'a>,
        body: Node<'a>,
        owner: SymbolId,
        output: &mut Output<'a>,
    ) -> ModuleId {
        let id = self.modules.len();
        self.scopes.insert(body.id(), id);
        self.modules.push(Module {
            file,
            body,
            owner,
            parent: None,
            bindings: HashMap::new(),
            declarations: Vec::new(),
            uses: Vec::new(),
        });
        for node in children(body) {
            match node.kind() {
                "mod_item" => {
                    let Some(name) = item_name(file, node) else {
                        continue;
                    };
                    let inline = node.child_by_field_name("body").map(|body| {
                        let symbol =
                            output.symbol(file, Some(owner), node, name, "module", Some(body));
                        self.owners.insert(node.id(), symbol);
                        self.collect(file, body, symbol, output)
                    });
                    self.modules[id].declarations.push((node, inline));
                }
                "use_declaration" => {
                    let Some(argument) = node.child_by_field_name("argument") else {
                        continue;
                    };
                    let mut uses = Vec::new();
                    use_paths(file, argument, &[], &mut uses);
                    for (name, path) in uses {
                        if let Some(name) = name.filter(|name| *name != "_") {
                            unique(
                                &mut self.modules[id].bindings,
                                name,
                                Binding::Use(path.clone()),
                            );
                        }
                        self.modules[id].uses.push((path, line(node)));
                    }
                }
                "const_item" | "static_item" | "extern_crate_declaration" => {
                    let name = node
                        .child_by_field_name("alias")
                        .map(|node| file.text(node));
                    if let Some(name) = name.or_else(|| item_name(file, node)) {
                        self.modules[id].bindings.insert(name, None);
                    }
                }
                _ => {
                    if let Some((name, symbol)) = self.definition(file, node, owner, output) {
                        unique(
                            &mut self.modules[id].bindings,
                            name,
                            Binding::Symbol(symbol),
                        );
                    }
                }
            }
        }
        id
    }

    fn definition(
        &mut self,
        file: File<'a>,
        node: Node<'a>,
        owner: SymbolId,
        output: &mut Output<'a>,
    ) -> Option<(&'a str, SymbolId)> {
        let kind = match node.kind() {
            "function_item" => "function",
            "struct_item" => "struct",
            "enum_item" => "enum",
            "trait_item" => "trait",
            "union_item" => "union",
            "type_item" => "type",
            _ => return None,
        };
        let name = item_name(file, node)?;
        let body = node.child_by_field_name("body");
        let symbol = output.symbol(
            file,
            Some(owner),
            node,
            name,
            kind,
            body.filter(|body| body.kind() != "ordered_field_declaration_list"),
        );
        self.owners.insert(node.id(), symbol);
        if let Some(body) = body.filter(|_| kind == "trait") {
            for method in children(body)
                .filter(|node| matches!(node.kind(), "function_item" | "function_signature_item"))
            {
                if let Some(name) = item_name(file, method) {
                    let owner = output.symbol(
                        file,
                        Some(symbol),
                        method,
                        name,
                        "method",
                        method.child_by_field_name("body"),
                    );
                    self.owners.insert(method.id(), owner);
                }
            }
        }
        Some((name, symbol))
    }

    fn attach(
        &mut self,
        module: ModuleId,
        directory: &str,
        parent: Parent,
        output: &mut Output<'a>,
    ) {
        if let Some(previous) = self.modules[module].parent {
            if previous != parent {
                self.modules[module].parent = Some(Parent::Ambiguous);
            }
            return;
        }
        self.modules[module].parent = Some(parent);
        let file = self.modules[module].file;
        let declarations = self.modules[module].declarations.clone();
        for (node, inline) in declarations {
            let name = item_name(file, node).expect("named mod item");
            let child_dir = join(directory, name);
            let target = inline.or_else(|| {
                if has_path_attribute(file, node) {
                    return None;
                }
                let simple = self.paths.get(format!("{child_dir}.rs").as_str());
                let nested = self.paths.get(join(&child_dir, "mod.rs").as_str());
                match (simple, nested) {
                    (Some(id), None) | (None, Some(id)) => Some(*id),
                    _ => None,
                }
            });
            if let Some(target) = target {
                unique(
                    &mut self.modules[module].bindings,
                    name,
                    Binding::Module(target),
                );
                if inline.is_none() {
                    output.import(
                        self.modules[module].owner,
                        self.modules[target].owner,
                        line(node),
                    );
                }
                self.attach(target, &child_dir, Parent::Module(module), output);
            } else {
                self.modules[module].bindings.insert(name, None);
            }
        }
    }

    fn owner(&self, target: Target) -> SymbolId {
        match target {
            Target::Module(module) => self.modules[module].owner,
            Target::Symbol(symbol) => symbol,
        }
    }

    fn resolve(&self, module: ModuleId, path: &[&'a str]) -> Option<Target> {
        self.resolve_path(module, path, &mut HashSet::new())
    }

    fn resolve_path(
        &self,
        module: ModuleId,
        path: &[&'a str],
        active: &mut HashSet<(ModuleId, &'a str)>,
    ) -> Option<Target> {
        let (first, tail) = path.split_first()?;
        let target = match *first {
            "self" => Target::Module(module),
            "super" => Target::Module(self.parent(module)?),
            "crate" => Target::Module(self.crate_root(module)?),
            name => self.resolve_name(module, name, active)?,
        };
        tail.iter().try_fold(target, |target, name| match target {
            Target::Module(module) if *name == "super" => self.parent(module).map(Target::Module),
            Target::Module(module) => self.resolve_name(module, name, active),
            Target::Symbol(symbol) => self
                .members
                .get(&(symbol, *name))
                .copied()
                .flatten()
                .map(Target::Symbol),
        })
    }

    fn resolve_name(
        &self,
        module: ModuleId,
        name: &'a str,
        active: &mut HashSet<(ModuleId, &'a str)>,
    ) -> Option<Target> {
        match self.modules[module].bindings.get(name)?.as_ref()? {
            Binding::Module(module) => Some(Target::Module(*module)),
            Binding::Symbol(symbol) => Some(Target::Symbol(*symbol)),
            Binding::Use(path) => {
                if active.len() >= 64 || !active.insert((module, name)) {
                    return None;
                }
                let result = self.resolve_path(module, path, active);
                active.remove(&(module, name));
                result
            }
        }
    }

    fn parent(&self, module: ModuleId) -> Option<ModuleId> {
        match self.modules[module].parent? {
            Parent::Module(parent) => Some(parent),
            _ => None,
        }
    }

    fn crate_root(&self, mut module: ModuleId) -> Option<ModuleId> {
        loop {
            match self.modules[module].parent? {
                Parent::Root => return Some(module),
                Parent::Module(parent) => module = parent,
                Parent::Ambiguous => return None,
            }
        }
    }

    fn walk(
        &self,
        file: File<'a>,
        node: Node<'a>,
        module: ModuleId,
        owner: SymbolId,
        locals: Option<&Locals<'a, ()>>,
        output: &mut Output<'a>,
    ) {
        let module = self.scopes.get(&node.id()).copied().unwrap_or(module);
        let mut owner = self.owners.get(&node.id()).copied().unwrap_or(owner);
        if node.kind() == "function_item"
            && !self.owners.contains_key(&node.id())
            && let Some(name) = item_name(file, node)
        {
            owner = output.symbol(
                file,
                Some(owner),
                node,
                name,
                "function",
                node.child_by_field_name("body"),
            );
        }
        let use_target = |target, node| -> Option<SymbolId> {
            let path = path_parts(file, target)?;
            if locals?.get(path.first()?, node).is_some() {
                return None;
            }
            match self.resolve(module, &path)? {
                Target::Symbol(id) => Some(id),
                Target::Module(_) => None,
            }
        };
        match node.kind() {
            "call_expression" if locals.is_some() => {
                if let Some(target) = node
                    .child_by_field_name("function")
                    .and_then(|callee| use_target(callee, node))
                {
                    let kind = if is_type(output.symbols[target].kind) {
                        "references"
                    } else {
                        "calls"
                    };
                    output.link(owner, target, kind, line(node));
                }
            }
            "type_identifier" | "scoped_type_identifier" if locals.is_some() => {
                let is_name = node.parent().is_some_and(|parent| {
                    parent.kind() == "scoped_type_identifier"
                        || parent.child_by_field_name("name") == Some(node)
                });
                if !is_name
                    && let Some(target) = use_target(node, node)
                    && is_type(output.symbols[target].kind)
                {
                    output.link(owner, target, "references", line(node));
                }
            }
            "use_declaration" | "attribute_item" | "token_tree" => return,
            _ => {}
        }
        for child in children(node) {
            self.walk(file, child, module, owner, locals, output);
        }
    }
}

fn crate_entry(path: &str) -> bool {
    let name = basename(path);
    matches!(name, "main.rs" | "lib.rs")
        || matches!(
            basename(dir(path)),
            "bin" | "examples" | "tests" | "benches"
        )
}

fn item_name<'a>(file: File<'a>, node: Node<'a>) -> Option<&'a str> {
    node.child_by_field_name("name")
        .map(|name| ident(file.text(name)))
}

fn ident(text: &str) -> &str {
    text.strip_prefix("r#").unwrap_or(text)
}

fn path_parts<'a>(file: File<'a>, node: Node<'a>) -> Option<Vec<&'a str>> {
    match node.kind() {
        "identifier" | "type_identifier" | "self" | "super" | "crate" => {
            Some(vec![ident(file.text(node))])
        }
        "scoped_identifier" | "scoped_type_identifier" => {
            let mut path = path_parts(file, node.child_by_field_name("path")?)?;
            path.push(ident(file.text(node.child_by_field_name("name")?)));
            Some(path)
        }
        "generic_function" => path_parts(file, node.child_by_field_name("function")?),
        "generic_type" => path_parts(file, node.child_by_field_name("type")?),
        "parenthesized_expression" => path_parts(file, children(node).next()?),
        _ => None,
    }
}

fn use_paths<'a>(
    file: File<'a>,
    node: Node<'a>,
    prefix: &[&'a str],
    out: &mut Vec<(Option<&'a str>, Vec<&'a str>)>,
) {
    match node.kind() {
        "scoped_use_list" => {
            if let Some(mut path) = node
                .child_by_field_name("path")
                .and_then(|path| path_parts(file, path))
                && let Some(list) = node.child_by_field_name("list")
            {
                path.splice(..0, prefix.iter().copied());
                use_paths(file, list, &path, out);
            }
        }
        "use_list" => {
            for item in children(node) {
                use_paths(file, item, prefix, out);
            }
        }
        "use_wildcard" => {
            let mut path = prefix.to_vec();
            path.extend(
                children(node)
                    .find_map(|node| path_parts(file, node))
                    .into_iter()
                    .flatten(),
            );
            out.push((None, path));
        }
        _ => {
            let (target, alias) = if node.kind() == "use_as_clause" {
                let Some(target) = node.child_by_field_name("path") else {
                    return;
                };
                let Some(alias) = node.child_by_field_name("alias") else {
                    return;
                };
                (target, Some(ident(file.text(alias))))
            } else {
                (node, None)
            };
            if let Some(mut path) = path_parts(file, target) {
                if path.as_slice() == ["self"] && !prefix.is_empty() {
                    path.clear();
                }
                path.splice(..0, prefix.iter().copied());
                let alias = alias.or_else(|| path.last().copied());
                out.push((alias, path));
            }
        }
    }
}

fn has_path_attribute(file: File<'_>, mut node: Node<'_>) -> bool {
    while let Some(previous) = node.prev_named_sibling() {
        match previous.kind() {
            "attribute_item" => {
                if child(previous, "attribute")
                    .and_then(|attribute| children(attribute).next())
                    .is_some_and(|name| matches!(file.text(name), "path" | "cfg_attr"))
                {
                    return true;
                }
            }
            "line_comment" | "block_comment" => {}
            _ => return false,
        }
        node = previous;
    }
    false
}

fn is_type(kind: &str) -> bool {
    matches!(kind, "struct" | "enum" | "trait" | "union" | "type")
}

fn collect_locals<'a>(file: File<'a>, node: Node<'a>, locals: &mut Locals<'a, ()>) {
    match node.kind() {
        "function_item" | "function_signature_item" | "closure_expression" => {
            if let Some(body) = node.child_by_field_name("body") {
                for parameter in node
                    .child_by_field_name("parameters")
                    .into_iter()
                    .flat_map(children)
                {
                    let pattern = if parameter.kind() == "parameter" {
                        parameter.child_by_field_name("pattern")
                    } else if node.kind() == "closure_expression" {
                        Some(parameter)
                    } else {
                        None
                    };
                    if let Some(pattern) = pattern {
                        bind_pattern(file, pattern, body.byte_range(), locals);
                    }
                }
            }
            if let Some(block) = node.parent().filter(|parent| parent.kind() == "block")
                && let Some(name) = item_name(file, node)
            {
                locals.bind(name, block.byte_range(), ());
            }
        }
        "let_declaration" => {
            if let Some(pattern) = node.child_by_field_name("pattern") {
                bind_pattern(
                    file,
                    pattern,
                    node.end_byte()..enclosing_end(node, &["block"]),
                    locals,
                );
            }
        }
        "for_expression" => {
            if let Some((pattern, body)) = node
                .child_by_field_name("pattern")
                .zip(node.child_by_field_name("body"))
            {
                bind_pattern(file, pattern, body.byte_range(), locals);
            }
        }
        "let_condition" => {
            let mut parent = node.parent();
            if parent.is_some_and(|node| node.kind() == "let_chain") {
                parent = parent.and_then(|node| node.parent());
            }
            let end = parent
                .and_then(|node| {
                    node.child_by_field_name("consequence")
                        .or_else(|| node.child_by_field_name("body"))
                })
                .map(|node| node.end_byte());
            if let Some((pattern, end)) = node.child_by_field_name("pattern").zip(end) {
                bind_pattern(file, pattern, node.end_byte()..end, locals);
            }
        }
        "match_arm" => {
            if let Some(pattern) = node.child_by_field_name("pattern") {
                bind_pattern(file, pattern, pattern.start_byte()..node.end_byte(), locals);
            }
        }
        "type_parameter" | "const_parameter" => {
            if let Some(name) = item_name(file, node) {
                locals.bind(
                    name,
                    node.start_byte()
                        ..enclosing_end(
                            node,
                            &[
                                "function_item",
                                "function_signature_item",
                                "impl_item",
                                "trait_item",
                                "struct_item",
                                "enum_item",
                                "union_item",
                                "type_item",
                            ],
                        ),
                    (),
                );
            }
        }
        "struct_item" | "enum_item" | "trait_item" | "union_item" | "type_item" | "mod_item"
        | "const_item" | "static_item" => {
            if let Some(block) = node.parent().filter(|parent| parent.kind() == "block")
                && let Some(name) = item_name(file, node)
            {
                locals.bind(name, block.byte_range(), ());
            }
        }
        "use_declaration" => {
            if let Some(block) = node.parent().filter(|parent| parent.kind() == "block")
                && let Some(argument) = node.child_by_field_name("argument")
            {
                let mut uses = Vec::new();
                use_paths(file, argument, &[], &mut uses);
                for (name, _) in uses {
                    if let Some(name) = name.filter(|name| *name != "_") {
                        locals.bind(name, block.byte_range(), ());
                    }
                }
            }
        }
        _ => {}
    }
    for child in children(node) {
        collect_locals(file, child, locals);
    }
}

fn bind_pattern<'a>(
    file: File<'a>,
    pattern: Node<'a>,
    range: Range<usize>,
    locals: &mut Locals<'a, ()>,
) {
    match pattern.kind() {
        "identifier" | "shorthand_field_identifier" => {
            locals.bind(ident(file.text(pattern)), range, ())
        }
        "tuple_pattern"
        | "slice_pattern"
        | "reference_pattern"
        | "ref_pattern"
        | "mut_pattern"
        | "or_pattern"
        | "captured_pattern"
        | "tuple_struct_pattern"
        | "struct_pattern"
        | "field_pattern"
        | "match_pattern" => {
            for part in children(pattern).filter(|part| {
                pattern.child_by_field_name("type") != Some(*part)
                    && pattern.child_by_field_name("condition") != Some(*part)
            }) {
                bind_pattern(file, part, range.clone(), locals);
            }
        }
        _ => {}
    }
}
