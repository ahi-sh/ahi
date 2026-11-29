import io
import json
import os
import subprocess
import sys
import tokenize
from functools import lru_cache
from pathlib import Path
from urllib.parse import urlsplit
from urllib.request import url2pathname


MAX_MESSAGE_BYTES = 16 * 1024 * 1024


def utf16_length(text):
    return len(text.encode("utf-16-le")) // 2


def source_tokens(text):
    try:
        yield from tokenize.generate_tokens(io.StringIO(text).readline)
    except (tokenize.TokenError, IndentationError):
        return


class Snapshot:
    def __init__(self, root):
        self.root = root
        self.files = {
            path: path.relative_to(root).as_posix()
            for path in root.rglob("*")
            if path.suffix in (".py", ".pyi") and path.is_file()
        }

    def text(self, file):
        with tokenize.open(self.root / file) as stream:
            return stream.read()

    def location(self, location):
        uri = urlsplit(location.get("uri") or location["targetUri"])
        if uri.scheme != "file" or uri.netloc:
            return None
        file = self.files.get(Path(url2pathname(uri.path)))
        interval = location.get("targetSelectionRange") or location["range"]
        start, end = interval["start"], interval["end"]
        if file is None or start["line"] != end["line"]:
            return None
        return (file, start["line"] + 1, start["character"] + 1, end["character"] + 1)

    @lru_cache(maxsize=128)
    def import_aliases(self, file):
        aliases = {}
        in_import = False
        imported = None
        expect_binding = False
        for token in source_tokens(self.text(file)):
            if token.type == tokenize.NEWLINE or token.string == ";":
                in_import = False
            if token.type in (tokenize.NL, tokenize.COMMENT):
                continue
            if in_import and token.type == tokenize.NAME:
                if token.string == "as" and imported:
                    expect_binding = True
                    continue
                row, column = token.start
                start = 1 + utf16_length(token.line[:column])
                location = (file, row, start, start + utf16_length(token.string))
                if expect_binding:
                    aliases[imported] = location
                imported = location
            else:
                imported = None
            expect_binding = False
            if token.type == tokenize.NAME and token.string == "import":
                in_import = True
        return aliases


class LanguageServer:
    def __init__(self, process, snapshot):
        self.process = process
        self.snapshot = snapshot
        self.request_id = 0
        self.opened = set()

    def send(self, **message):
        payload = json.dumps({"jsonrpc": "2.0", **message}, ensure_ascii=False).encode()
        self.process.stdin.write(f"Content-Length: {len(payload)}\r\n\r\n".encode())
        self.process.stdin.write(payload)
        self.process.stdin.flush()

    def receive(self):
        stream = self.process.stdout
        length = None
        for _ in range(16):
            header = stream.readline(1024)
            if header == b"\r\n":
                break
            if not header.endswith(b"\r\n"):
                raise ValueError("invalid language server header")
            name, value = header.split(b":", 1)
            if name.lower() == b"content-length":
                length = int(value)
        else:
            raise ValueError("invalid language server headers")
        if length is None or length <= 0:
            raise ValueError("invalid language server message length")
        if length > MAX_MESSAGE_BYTES:
            sys.exit(4)
        return json.loads(stream.read(length))

    def request(self, method, params):
        self.request_id += 1
        self.send(id=self.request_id, method=method, params=params)
        while True:
            message = self.receive()
            if "method" in message:
                if "id" in message:
                    self.send(
                        id=message["id"],
                        error={"code": -32601, "message": "Method not supported"},
                    )
            elif message.get("id") == self.request_id:
                return message["result"]

    def initialize(self):
        uri = self.snapshot.root.as_uri()
        result = self.request(
            "initialize",
            {
                "processId": os.getpid(),
                "rootUri": uri,
                "workspaceFolders": [{"name": "source", "uri": uri}],
                "capabilities": {
                    "general": {"positionEncodings": ["utf-16"]},
                    "textDocument": {"definition": {"linkSupport": True}},
                },
            },
        )
        if result["capabilities"].get("positionEncoding", "utf-16") != "utf-16":
            raise ValueError(
                "language server requires an unsupported position encoding"
            )
        self.send(method="initialized", params={})

    def locations(self, operation, file, line, column):
        uri = (self.snapshot.root / file).as_uri()
        if uri not in self.opened:
            self.send(
                method="textDocument/didOpen",
                params={
                    "textDocument": {
                        "uri": uri,
                        "languageId": "python",
                        "version": 1,
                        "text": self.snapshot.text(file),
                    }
                },
            )
            self.opened.add(uri)
        params = {
            "textDocument": {"uri": uri},
            "position": {"line": line - 1, "character": column - 1},
        }
        if operation == "references":
            params["context"] = {"includeDeclaration": True}
        records = self.request(f"textDocument/{operation}", params)
        if isinstance(records, dict):
            records = [records]
        return {
            span
            for record in records or []
            if (span := self.snapshot.location(record)) is not None
        }

    def references(self, definitions, limit):
        pending = sorted(definitions)
        declarations = set(definitions)
        uses = set()
        while pending:
            file, line, start, _ = pending.pop()
            for location in sorted(self.locations("references", file, line, start)):
                uses.add(location)
                alias = self.snapshot.import_aliases(location[0]).get(location)
                if alias and alias not in declarations:
                    declarations.add(alias)
                    pending.append(alias)
            if len(uses - declarations) > limit:
                break
        return uses - declarations


def main():
    snapshot = Snapshot((Path.cwd() / "source").resolve())
    query = json.loads(sys.argv[1])
    file, row, column = query["file"], query["line"], query["column"]
    lines = snapshot.text(file).splitlines()
    if not (1 <= row <= len(lines)) or column < 1:
        return 3
    line = lines[row - 1].encode("utf-16-le")
    offset = (column - 1) * 2
    try:
        suffix = line[offset:].decode("utf-16-le")
    except UnicodeDecodeError:
        return 3
    if not suffix or not ("a" + suffix[0]).isidentifier():
        return 3

    try:
        process = subprocess.Popen(
            [sys.argv[2], "server"],
            cwd=snapshot.root,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
    except OSError:
        return 2
    with process:
        try:
            server = LanguageServer(process, snapshot)
            server.initialize()
            result = server.locations("definition", file, row, column)
            resolved = bool(result)
            if resolved and query["operation"] == "references":
                result = server.references(result, query["limit"])
            server.request("shutdown", None)
            server.send(method="exit", params=None)
            process.wait(timeout=2)
            if not resolved:
                return 3
            print(json.dumps(sorted(result)[: query["limit"] + 1]))
            return 0
        finally:
            if process.poll() is None:
                process.kill()


sys.exit(main())
