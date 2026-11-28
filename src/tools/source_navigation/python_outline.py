import ast
import json
import sys


request = json.loads(open(sys.argv[1], encoding="utf-8").read())
path = request["path"]
tree = ast.parse(request["source"], filename=path)
declarations = []
definitions = {}


class Outline(ast.NodeVisitor):
    def __init__(self):
        self.scope = []

    def visit_declaration(self, node, kind):
        parent = ".".join(name for name, _ in self.scope)
        full_name = ".".join(filter(None, (parent, node.name)))
        if kind == "function" and self.scope and self.scope[-1][1] == "class":
            kind = "method"
        declarations.append(dict(kind=kind, name=node.name, parent=parent or None,
                                 start_line=node.lineno, end_line=node.end_lineno))
        definitions.setdefault(full_name, []).append(node)
        self.scope.append((node.name, kind))
        self.generic_visit(node)
        self.scope.pop()

    def visit_ClassDef(self, node):
        self.visit_declaration(node, "class")

    def visit_FunctionDef(self, node):
        self.visit_declaration(node, "function")

    visit_AsyncFunctionDef = visit_FunctionDef


def main_guard(node):
    if not isinstance(node, ast.If) or not isinstance(node.test, ast.Compare):
        return False
    test = node.test
    if len(test.ops) != 1 or not isinstance(test.ops[0], ast.Eq):
        return False
    return any(isinstance(a, ast.Name) and a.id == "__name__"
               and isinstance(b, ast.Constant) and b.value == "__main__"
               for a, b in ((test.left, test.comparators[0]), (test.comparators[0], test.left)))


Outline().visit(tree)
if request["outline"]:
    print(json.dumps(dict(path=path, declarations=declarations)))
    sys.exit()

steps = request["steps"]
unresolved = []
visited = set()


def follow(name, call):
    matches = definitions.get(name, [])
    if len(matches) != 1:
        unresolved.append(dict(path=path, line=call.lineno if call else 1, expression=name,
                               reason="No unique local declaration for this callable"))
        return
    node = matches[0]
    if name in visited:
        return
    visited.add(name)
    steps.append(dict(path=path, line=node.lineno, kind="callable", name=name,
                      call_line=call.lineno if call else None))
    inspect_statements(node.body)


def inspect_statements(body):
    assigned = {}
    for statement in body:
        if isinstance(statement, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            continue
        if isinstance(statement, ast.Assign):
            for name in statement.targets:
                if isinstance(name, ast.Name):
                    assigned[name.id] = statement.value
        for call in (node for node in ast.walk(statement) if isinstance(node, ast.Call)):
            func = call.func
            if isinstance(func, ast.Name) and func.id in assigned:
                expr = assigned[func.id]
                unresolved.append(dict(path=path, line=call.lineno, input_line=expr.lineno,
                                       expression=ast.unparse(expr), reason="Runtime callable selection"))
            elif isinstance(func, ast.Name) and func.id in definitions:
                follow(func.id, call)
            elif isinstance(func, (ast.Call, ast.Subscript)):
                unresolved.append(dict(path=path, line=call.lineno, expression=ast.unparse(func),
                                       reason="Runtime callable selection"))
            elif isinstance(func, ast.Attribute) or (isinstance(func, ast.Name)
                  and func.id not in ("print", "str", "int", "len", "list", "dict", "range")):
                unresolved.append(dict(path=path, line=call.lineno, expression=ast.unparse(func),
                                       reason="External or dynamically bound callable"))


if request["symbol"]:
    follow(request["symbol"], None)
else:
    steps.append(dict(path=path, line=1, kind="module"))
    guards = [node for node in tree.body if main_guard(node)]
    for guard in guards:
        steps.append(dict(path=path, line=guard.lineno, kind="main guard"))
        inspect_statements(guard.body)
    if not guards:
        inspect_statements(tree.body)
print(json.dumps(dict(steps=steps, unresolved=unresolved)))
