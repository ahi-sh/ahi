import ast
import json
import sys


with open(sys.argv[1], encoding="utf-8") as stream:
    request = json.load(stream)
path = request["path"]
tree = ast.parse(request["source"], filename=path)


def encode(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


offset = request.get("offset", 1)
filter_symbol = request.get("filter_symbol")
page = dict(path=path, offset=offset, declarations=[])
if filter_symbol is not None:
    page["available_symbols"] = []
page_bytes = len(encode(page).encode("utf-8")) + 32


class PageComplete(Exception):
    pass


definitions = {}
declaration_types = (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)


class Outline(ast.NodeVisitor):
    def __init__(self):
        self.scope = []
        self.ordinal = 0
        self.page_bytes = page_bytes

    def visit_declaration(self, node):
        parent = ".".join(name for name, _ in self.scope)
        full_name = ".".join(filter(None, (parent, node.name)))
        if isinstance(node, ast.ClassDef):
            kind = "class"
        elif self.scope and self.scope[-1][1] == "class":
            kind = "method"
        else:
            kind = "function"
        if request["outline"]:
            if filter_symbol is not None:
                if len(page["available_symbols"]) < 50 and node.name:
                    label = f"{parent}::{node.name}" if parent else node.name
                    page["available_symbols"].append(label)
                matched = node.name == filter_symbol or (
                    bool(parent)
                    and (
                        f"{parent}::{node.name}" == filter_symbol
                        or f"{parent}.{node.name}" == filter_symbol
                    )
                )
                if matched:
                    row = dict(
                        kind=kind,
                        name=node.name,
                        parent=parent or None,
                        path=path,
                        start_line=node.lineno,
                        end_line=node.end_lineno,
                    )
                    self.page_bytes += len(encode(row).encode("utf-8")) + 1
                    if self.page_bytes < 64 * 1024:
                        page["declarations"].append(row)
            else:
                self.ordinal += 1
                if self.ordinal >= offset:
                    row = dict(
                        kind=kind,
                        name=node.name,
                        parent=parent or None,
                        path=path,
                        start_line=node.lineno,
                        end_line=node.end_lineno,
                    )
                    self.page_bytes += len(encode(row).encode("utf-8")) + 1
                    if self.page_bytes >= 64 * 1024:
                        if not page["declarations"]:
                            sys.exit(3)
                        page["next_offset"] = self.ordinal
                        raise PageComplete
                    page["declarations"].append(row)
        else:
            definitions.setdefault(full_name, []).append(node)
        self.scope.append((node.name, kind))
        self.generic_visit(node)
        self.scope.pop()

    visit_ClassDef = visit_declaration
    visit_FunctionDef = visit_declaration
    visit_AsyncFunctionDef = visit_declaration


def main_guard(node):
    if not isinstance(node, ast.If) or not isinstance(node.test, ast.Compare):
        return False
    test = node.test
    if len(test.ops) != 1 or not isinstance(test.ops[0], ast.Eq):
        return False
    return any(
        isinstance(a, ast.Name)
        and a.id == "__name__"
        and isinstance(b, ast.Constant)
        and b.value == "__main__"
        for a, b in ((test.left, test.comparators[0]), (test.comparators[0], test.left))
    )


try:
    Outline().visit(tree)
except PageComplete:
    pass
if request["outline"]:
    print(encode(page))
    sys.exit()

steps = request["steps"]
unresolved = []
visited = set()


def runtime_selection(call, expression, bindings):
    item = dict(
        path=path,
        line=call.lineno,
        expression=ast.unparse(expression),
        reason="External or dynamically bound callable",
    )
    inputs = []
    seen = set()
    pending = [expression]
    while pending and len(inputs) < 16:
        current = pending.pop()
        names = (node.id for node in ast.walk(current) if isinstance(node, ast.Name))
        for name in names:
            value = bindings.get(name)
            if value is None or name in seen:
                continue
            seen.add(name)
            inputs.append(
                dict(name=name, line=value.lineno, expression=ast.unparse(value))
            )
            pending.append(value)
    if inputs:
        item["inputs"] = inputs
    unresolved.append(item)


def follow(name, call, globals_):
    matches = definitions.get(name, [])
    if len(matches) != 1 or matches[0] not in guaranteed or name in globals_:
        unresolved.append(
            dict(
                path=path,
                line=call.lineno if call else 1,
                expression=name,
                reason="No unique unconditional local declaration",
            )
        )
        return
    node = matches[0]
    if isinstance(node, ast.ClassDef) or node.decorator_list:
        runtime_selection(call or node, ast.Name(id=name.rsplit(".", 1)[-1]), globals_)
        return
    if name in visited:
        return
    visited.add(name)
    steps.append(
        dict(
            path=path,
            line=node.lineno,
            kind="callable",
            name=name,
            call_line=call.lineno if call else None,
        )
    )
    bindings = globals_.copy()
    for argument in ast.walk(node.args):
        if isinstance(argument, ast.arg):
            bindings[argument.arg] = argument
    inspect_statements(node.body, bindings, globals_, False)


def inspect_statements(body, bindings, globals_, as_main):
    for statement in body:
        if isinstance(statement, declaration_types):
            continue
        if main_guard(statement):
            if as_main:
                steps.append(dict(path=path, line=statement.lineno, kind="main guard"))
            inspect_statements(
                statement.body if as_main else statement.orelse,
                bindings,
                globals_,
                as_main,
            )
            continue
        if (
            isinstance(
                statement,
                (
                    ast.If,
                    ast.For,
                    ast.While,
                    ast.Try,
                    ast.With,
                    ast.AsyncWith,
                    ast.AsyncFor,
                ),
            )
            or type(statement).__name__ == "Match"
        ):
            unresolved.append(
                dict(
                    path=path,
                    line=statement.lineno,
                    expression=type(statement).__name__,
                    reason="Control flow depends on runtime state",
                )
            )
            for name in ast.walk(statement):
                if isinstance(name, ast.Name) and isinstance(name.ctx, ast.Store):
                    bindings[name.id] = name
            continue
        for call in (
            node for node in ast.walk(statement) if isinstance(node, ast.Call)
        ):
            func = call.func
            if isinstance(func, ast.Name) and func.id in bindings:
                runtime_selection(call, func, bindings)
            elif isinstance(func, ast.Name) and func.id in definitions:
                follow(func.id, call, globals_)
            elif not (
                isinstance(func, ast.Name)
                and func.id in ("print", "str", "int", "len", "list", "dict", "range")
            ):
                runtime_selection(call, func, bindings)
        if isinstance(statement, (ast.Return, ast.Raise, ast.Break, ast.Continue)):
            break
        if isinstance(statement, (ast.Assign, ast.AnnAssign)) and statement.value:
            targets = (
                statement.targets
                if isinstance(statement, ast.Assign)
                else [statement.target]
            )
            for target in targets:
                if isinstance(target, ast.Name):
                    bindings[target.id] = statement.value
        elif isinstance(statement, (ast.Import, ast.ImportFrom)):
            for alias in statement.names:
                bindings[alias.asname or alias.name.split(".")[0]] = statement


guaranteed = set()
pending = [tree]
while pending:
    parent = pending.pop()
    for child in parent.body:
        if isinstance(child, declaration_types):
            guaranteed.add(child)
            if isinstance(child, ast.ClassDef):
                pending.append(child)

bindings = {}
steps.append(dict(path=path, line=1, kind="module"))
inspect_statements(tree.body, bindings, bindings, not request["symbol"])
if request["symbol"]:
    follow(request["symbol"], None, bindings)
print(json.dumps(dict(steps=steps, unresolved=unresolved)))
