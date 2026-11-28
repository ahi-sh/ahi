import json
from pathlib import Path
import sys
import tokenize

try:
    import jedi
except ImportError:
    sys.exit(2)


def main():
    source = (Path.cwd() / "source").resolve()
    request = json.loads(sys.argv[1])
    jedi.settings.cache_directory = str(source.parent / "jedi-cache")
    project = jedi.Project(source, sys_path=[str(source)], smart_sys_path=False)
    paths = sorted(p for p in source.rglob("*") if p.suffix in (".py", ".pyi") and p.is_file())
    allowed = set(paths)

    def identity(name):
        return (name.module_path, name.line, name.column)

    def lines(path):
        with tokenize.open(path) as stream:
            return stream.read().splitlines()

    def position(name, text):
        line = text[name.line - 1]
        start = len(line[:name.column].encode("utf-16-le")) // 2 + 1
        end = start + len(name.name.encode("utf-16-le")) // 2
        return (name.module_path.relative_to(source).as_posix(), name.line, start, end)

    path = source / request["file"]
    text = lines(path)
    row = request["line"]
    if row > len(text):
        return 3
    offset = (request["column"] - 1) * 2
    encoded = text[row - 1].encode("utf-16-le")
    if offset >= len(encoded):
        return 3
    try:
        column = len(encoded[:offset].decode("utf-16-le"))
    except UnicodeDecodeError:
        return 3
    script = jedi.Script(path=path, project=project)
    symbol = next((name for name in script.get_names(all_scopes=True, references=True)
                   if name.line == row and name.column <= column < name.column + len(name.name)), None)
    if symbol is None:
        return 3
    definitions = [name for name in symbol.goto(follow_imports=True) if name.module_path in allowed]
    if not definitions:
        return 3
    if request["operation"] == "definition":
        result = {position(name, lines(name.module_path)) for name in definitions}
        print(json.dumps(sorted(result)[:request["limit"] + 1]))
        return 0

    target = {identity(name) for name in definitions}
    result = []
    for path in paths:
        text = lines(path)
        script = jedi.Script(path=path, project=project)
        matches = set()
        for name in script.get_names(all_scopes=True, definitions=False, references=True):
            if any(identity(definition) in target for definition in name.goto(follow_imports=True)):
                matches.add(position(name, text))
        result.extend(sorted(matches))
        if len(result) > request["limit"]:
            break
    print(json.dumps(result[:request["limit"] + 1]))
    return 0


sys.exit(main())
