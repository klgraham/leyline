"""Index local Python definitions and the references that can be resolved from syntax."""

import ast
from collections import defaultdict
from dataclasses import dataclass, field
from importlib.util import resolve_name


FUNCTIONS = (ast.FunctionDef, ast.AsyncFunctionDef)
DEFINITIONS = (*FUNCTIONS, ast.ClassDef)


def signature(node):
    params = getattr(node, "type_params", ())
    generics = "[" + ", ".join(map(ast.unparse, params)) + "]" if params else ""
    if isinstance(node, ast.ClassDef):
        bases = ", ".join(map(ast.unparse, [*node.bases, *node.keywords]))
        return f"class {node.name}{generics}" + (f"({bases})" if bases else "")
    prefix = "async def" if isinstance(node, ast.AsyncFunctionDef) else "def"
    result = f"{prefix} {node.name}{generics}({ast.unparse(node.args)})"
    return result + (" -> " + ast.unparse(node.returns) if node.returns else "")


def brief(expression):
    value = " ".join(ast.unparse(expression).split())
    return value if len(value) <= 90 else value[:89] + "…"


def describe(node):
    """Summarize observable behavior when the author supplied no docstring."""
    if isinstance(node, (ast.ClassDef, ast.Module)):
        parts = []
        if isinstance(node, ast.ClassDef):
            if node.bases:
                parts.append("Extends " + ", ".join(map(brief, node.bases)) + ".")
            fields = [brief(stmt.target) for stmt in node.body if isinstance(stmt, ast.AnnAssign)]
            if fields:
                parts.append("Declares fields " + ", ".join(fields[:5]) + ".")
        members = [child.name for child in node.body if isinstance(child, DEFINITIONS)]
        if members:
            more = f" and {len(members) - 4} more" if len(members) > 4 else ""
            parts.append("Defines " + ", ".join(members[:4]) + more + ".")
        if parts:
            return " ".join(parts)
    if all(isinstance(stmt, ast.Pass) for stmt in node.body):
        return "Empty body."
    facts = defaultdict(list)
    stack = list(reversed(node.body))
    while stack:
        item = stack.pop()
        if isinstance(item, (*DEFINITIONS, ast.Lambda)):
            continue
        if isinstance(item, ast.Return) and item.value:
            facts["Returns"].append(brief(item.value))
        elif isinstance(item, (ast.Yield, ast.YieldFrom)) and item.value:
            facts["Yields"].append(brief(item.value))
        elif isinstance(item, ast.Raise) and item.exc:
            facts["Raises"].append(brief(item.exc.func if isinstance(item.exc, ast.Call) else item.exc))
        elif isinstance(item, ast.Call):
            facts["Calls"].append(brief(item.func))
        elif isinstance(item, ast.Attribute) and isinstance(item.ctx, ast.Store):
            facts["Writes"].append(brief(item))
        stack.extend(reversed(list(ast.iter_child_nodes(item))))
    details = []
    for verb in ("Yields", "Writes", "Returns", "Calls", "Raises"):
        values = list(dict.fromkeys(facts[verb]))
        if values:
            details.append(verb + " " + ", ".join(values[:3]) + ".")
    return " ".join(details[:3]) or "No behavior summary available."


@dataclass(eq=False)
class Scope:
    key: str
    node: ast.AST
    path: str
    parent: object = None
    qualname: str = ""
    kind: str = "module"
    names: dict = field(default_factory=lambda: defaultdict(list))
    fields: dict = field(default_factory=lambda: defaultdict(list))


@dataclass(frozen=True)
class ImportName:
    module: str
    member: str = ""


@dataclass(frozen=True)
class Value:
    scope: Scope
    expression: ast.AST
    annotation: bool = False


@dataclass(frozen=True)
class Instance:
    cls: Scope


class Collector(ast.NodeVisitor):
    """Record lexical bindings first so links can cross file and definition order."""

    def __init__(self, graph: "SymbolGraph", scope: Scope, package):
        self.graph = graph
        self.scope = scope
        self.package = package

    def declaration(self, node):
        parent = self.scope
        qualname = ".".join(filter(None, (parent.qualname, node.name)))
        key = f"{parent.path}::{qualname}"
        if key in self.graph.scopes:
            key += f"@{node.lineno}"
        kind = "class" if isinstance(node, ast.ClassDef) else "method" if parent.kind == "class" else "function"
        scope = Scope(key, node, parent.path, parent, qualname, kind)
        self.graph.register(scope)
        parent.names[node.name].append(scope)
        if isinstance(node, FUNCTIONS):
            args = node.args
            positional = args.posonlyargs + args.args
            receiver = positional[0] if positional and kind == "method" else None
            decorators = {ast.unparse(d) for d in node.decorator_list}
            for arg in [*positional, *args.kwonlyargs, args.vararg, args.kwarg]:
                if arg is None:
                    continue
                if arg is receiver and not decorators.intersection({"staticmethod", "builtins.staticmethod"}):
                    binding = parent if "classmethod" in decorators else Instance(parent)
                else:
                    binding = Value(parent, arg.annotation, True) if arg.annotation else None
                scope.names[arg.arg].append(binding)
        self.scope = scope
        for child in node.body:
            self.visit(child)
        self.scope = parent

    visit_ClassDef = visit_FunctionDef = visit_AsyncFunctionDef = declaration

    def visit_Import(self, node):
        for alias in node.names:
            name = alias.asname or alias.name.split(".")[0]
            self.scope.names[name].append(ImportName(alias.name if alias.asname else name))

    def visit_ImportFrom(self, node):
        try:
            module = resolve_name("." * node.level + (node.module or ""), self.package)
        except ImportError:
            module = ""
        for alias in node.names:
            self.scope.names[alias.asname or alias.name].append(ImportName(module, alias.name))

    def assign(self, target, binding):
        if isinstance(target, ast.Name):
            self.scope.names[target.id].append(binding)
        elif isinstance(target, ast.Attribute) and isinstance(target.value, ast.Name):
            receivers = self.scope.names.get(target.value.id, [])
            if len(receivers) == 1 and isinstance(receivers[0], Instance):
                receivers[0].cls.fields[target.attr].append(binding)
        else:
            self.visit(target)

    def visit_Assign(self, node):
        for target in node.targets:
            self.assign(target, Value(self.scope, node.value))

    def visit_AnnAssign(self, node):
        self.assign(node.target, Value(self.scope, node.annotation, True))

    def visit_ExceptHandler(self, node):
        if node.name:
            self.scope.names[node.name].append(None)
        self.generic_visit(node)

    def visit_MatchAs(self, node):
        if node.name:
            self.scope.names[node.name].append(None)
        self.generic_visit(node)

    def visit_Name(self, node):
        if isinstance(node.ctx, (ast.Store, ast.Del)):
            self.scope.names[node.id].append(None)

    def visit_Lambda(self, node):
        pass

    # Comprehension targets have their own implicit scope.
    visit_ListComp = visit_SetComp = visit_DictComp = visit_GeneratorExp = visit_Lambda


class SymbolGraph:
    def __init__(self, trees, modules, module_index):
        self.scopes = {}
        self.by_node = {}
        self.module_index = module_index
        self.links = defaultdict(set)
        self.symbols = []
        for path, tree in trees.items():
            if tree is None:
                continue
            module = modules.get(path) or ""
            package = module if path.endswith("/__init__.py") else module.rpartition(".")[0]
            root = Scope(path, tree, path)
            self.register(root)
            Collector(self, root, package).visit(tree)
        for scope in self.scopes.values():
            if scope.parent is None:
                References(self, scope).visit(scope.node)

    def register(self, scope):
        self.scopes[scope.key] = scope
        self.by_node[scope.node] = scope
        node = scope.node
        docs = ast.get_docstring(node) or ""
        self.symbols.append({
            "id": scope.key, "parent": scope.parent.key if scope.parent else None,
            "file": scope.path, "name": getattr(node, "name", scope.path),
            "qualname": scope.qualname, "kind": scope.kind,
            "line": getattr(node, "lineno", 1), "end_line": getattr(node, "end_lineno", None),
            "signature": signature(node) if scope.parent else "",
            "docstring": docs, "summary": docs.split("\n\n")[0] if docs else describe(node),
        })

    def binding(self, scope, name, seen, *, instance_field=False):
        token = (scope, name, instance_field)
        values = (scope.fields if instance_field else scope.names).get(name, [])
        if token in seen or len(values) != 1:
            return None
        value = values[0]
        seen = seen | {token}
        if isinstance(value, ImportName):
            if value.member:
                return self.member(ImportName(value.module), value.member, seen)
            return value
        if isinstance(value, Value):
            expr = value.expression
            if value.annotation and isinstance(expr, ast.Constant) and isinstance(expr.value, str):
                try:
                    expr = ast.parse(expr.value, mode="eval").body
                except (ValueError, SyntaxError):
                    return None
            result = self.resolve(expr, value.scope, seen)
            if value.annotation:
                return Instance(result) if isinstance(result, Scope) and result.kind == "class" else None
            return result
        return value

    def member(self, base, name, seen):
        if isinstance(base, ImportName):
            path = self.module_index.get(base.module)
            module = self.scopes.get(path)
            if module and name in module.names:
                return self.binding(module, name, seen)
            return ImportName(base.module + "." + name)
        if isinstance(base, Instance):
            if name in base.cls.fields:
                return self.binding(base.cls, name, seen, instance_field=True)
            base = base.cls
        if isinstance(base, Scope) and base.kind == "class":
            if name in base.names:
                return self.binding(base, name, seen)
            # A single local base has an unambiguous inherited member.
            token = (base, name)
            if len(base.node.bases) == 1 and token not in seen:
                parent = self.resolve(base.node.bases[0], base.parent, seen | {token})
                return self.member(parent, name, seen | {token})
        return None

    def resolve(self, expr, scope, seen=frozenset()):
        if isinstance(expr, ast.Name):
            while scope:
                if expr.id in scope.names:
                    return self.binding(scope, expr.id, seen)
                scope = scope.parent
                while scope and scope.kind == "class":
                    scope = scope.parent
        elif isinstance(expr, ast.Attribute):
            return self.member(self.resolve(expr.value, scope, seen), expr.attr, seen)
        elif isinstance(expr, ast.Call):
            value = self.resolve(expr.func, scope, seen)
            if (isinstance(expr.func, ast.Name) and expr.func.id == "super"
                    and not expr.args and not expr.keywords and scope.kind == "method"):
                ancestor = scope
                while ancestor and "super" not in ancestor.names:
                    ancestor = ancestor.parent
                cls = scope.parent
                if ancestor is None and len(cls.node.bases) == 1:
                    base = self.resolve(cls.node.bases[0], cls.parent, seen)
                    return Instance(base) if isinstance(base, Scope) and base.kind == "class" else None
            if isinstance(value, Scope) and value.kind == "class":
                return Instance(value)
            if isinstance(value, Scope) and value.kind in {"method", "function"}:
                annotation = value.node.returns
                if isinstance(annotation, ast.Name):
                    result = self.resolve(annotation, value.parent, seen)
                    if isinstance(result, Scope) and result.kind == "class":
                        return Instance(result)
        return None

    def edges(self):
        return [{"source": source, "target": target, "kind": kind, "lines": sorted(lines)}
                for (source, target, kind), lines in sorted(self.links.items())]


class References(ast.NodeVisitor):
    def __init__(self, graph: SymbolGraph, scope: Scope):
        self.graph = graph
        self.scope = self.owner = scope
        self.relation = "references"

    def expression(self, node, kind):
        if node is None:
            return
        previous = self.relation
        self.relation = kind
        if kind == "annotates" and isinstance(node, ast.Constant) and isinstance(node.value, str):
            try:
                expr = ast.parse(node.value, mode="eval").body
            except (SyntaxError, ValueError):
                pass
            else:
                node = ast.increment_lineno(expr, node.lineno - 1)
        self.visit(node)
        self.relation = previous

    def link(self, node, kind):
        target = self.graph.resolve(node, self.scope)
        if isinstance(target, Scope):
            if kind == "calls" and target.kind == "class":
                kind = "constructs"
            self.graph.links[self.owner.key, target.key, kind].add(node.lineno)
            return True
        return False

    def declaration(self, node):
        outer = self.scope
        self.owner = self.graph.by_node[node]
        for decorator in node.decorator_list:
            self.expression(decorator, "decorated by")
        if isinstance(node, ast.ClassDef):
            for base in node.bases:
                self.expression(base, "inherits")
            for kw in node.keywords:
                self.visit(kw.value)
        else:
            args = node.args
            for arg in [*args.posonlyargs, *args.args, *args.kwonlyargs, args.vararg, args.kwarg]:
                if arg:
                    self.expression(arg.annotation, "annotates")
            self.expression(node.returns, "annotates")
            for default in [*args.defaults, *args.kw_defaults]:
                self.expression(default, "references")
        self.scope = self.owner
        for child in node.body:
            self.visit(child)
        self.scope = self.owner = outer

    visit_ClassDef = visit_FunctionDef = visit_AsyncFunctionDef = declaration

    def visit_Call(self, node):
        self.expression(node.func, "calls" if self.relation != "decorated by" else self.relation)
        for arg in [*node.args, *node.keywords]:
            self.expression(arg, "references")

    def visit_Attribute(self, node):
        self.link(node, self.relation)
        self.expression(node.value, "references")

    def visit_Name(self, node):
        if isinstance(node.ctx, ast.Load):
            self.link(node, self.relation)

    def visit_AnnAssign(self, node):
        self.expression(node.annotation, "annotates")
        self.visit(node.target)
        self.expression(node.value, "references")

    def visit_ImportFrom(self, node):
        for alias in node.names:
            name = alias.asname or alias.name
            target = self.graph.binding(self.scope, name, frozenset())
            if isinstance(target, Scope):
                self.graph.links[self.owner.key, target.key, "imports"].add(node.lineno)

    def visit_Lambda(self, node):
        outer = self.scope
        args = node.args
        for default in [*args.defaults, *args.kw_defaults]:
            self.expression(default, "references")
        self.scope = Scope("", node, outer.path, outer)
        for arg in [*args.posonlyargs, *args.args, *args.kwonlyargs, args.vararg, args.kwarg]:
            if arg:
                self.scope.names[arg.arg].append(None)
        self.visit(node.body)
        self.scope = outer

    def comprehension(self, node):
        outer = self.scope
        self.scope = Scope("", node, outer.path, outer)
        for generator in node.generators:
            self.visit(generator.iter)
            for target in ast.walk(generator.target):
                if isinstance(target, ast.Name):
                    self.scope.names[target.id].append(None)
            for condition in generator.ifs:
                self.visit(condition)
        if isinstance(node, ast.DictComp):
            self.visit(node.key)
            self.visit(node.value)
        else:
            self.visit(node.elt)
        self.scope = outer

    visit_ListComp = visit_DictComp = visit_SetComp = visit_GeneratorExp = comprehension
