import argparse
import ast
import hashlib
import importlib.util
import json
import math
import os
from pathlib import Path, PurePosixPath
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit


def git(directory, *args):
    result = subprocess.run(
        ["git", "-C", str(directory), *args], capture_output=True, check=False
    )
    if result.returncode:
        raise RuntimeError(os.fsdecode(result.stderr).strip() or "Git command failed")
    return result.stdout


def parse_source(source):
    try:
        tree = ast.parse(source)
    except (SyntaxError, ValueError, UnicodeError) as error:
        return {"definitions": [], "parse_error": str(error)}, []

    definitions = []
    for node in tree.body:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            kind = "class" if isinstance(node, ast.ClassDef) else "function"
            definitions.append({"name": node.name, "kind": kind, "line": node.lineno})

    imports = []
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            imports.extend((0, None, (alias.name,)) for alias in node.names)
        elif isinstance(node, ast.ImportFrom):
            imports.append((node.level, node.module or "", tuple(alias.name for alias in node.names)))
    return {"definitions": definitions, "parse_error": None}, imports


def module_name(path, root):
    parts = PurePosixPath(path).relative_to(root).with_suffix("").parts
    if parts[-1] == "__init__":
        parts = parts[:-1]
    if parts and all(part.isidentifier() for part in parts):
        return ".".join(parts)
    return None


class RepositoryMap:
    def __init__(self, directory, source_roots):
        self.root = Path(os.fsdecode(git(directory, "rev-parse", "--show-toplevel").rstrip(b"\n")))
        roots = source_roots or ["src", "."]
        self.source_roots = []
        for root in roots:
            resolved = (self.root / root).resolve()
            if not resolved.is_relative_to(self.root):
                raise ValueError(f"Source root lies outside the repository: {root}")
            self.source_roots.append(PurePosixPath(resolved.relative_to(self.root).as_posix()))
        self.files = {}
        self.snapshot = None

    def scan(self):
        paths = git(self.root, "ls-files", "-z", "--cached", "--others", "--exclude-standard")
        files = {}
        for path in sorted({os.fsdecode(name) for name in paths.split(b"\0") if name.endswith(b".py")}):
            absolute = self.root / path
            if absolute.resolve() != absolute or not absolute.is_file():
                continue
            try:
                source = absolute.read_bytes()
            except FileNotFoundError:
                continue
            digest = hashlib.sha256(source).hexdigest()
            previous = self.files.get(path)
            if previous and previous[0] == digest:
                files[path] = previous
            else:
                metadata, imports = parse_source(source)
                files[path] = digest, metadata, imports

        if self.snapshot is not None and files == self.files:
            return False

        modules, index = {}, {}
        for root in self.source_roots:
            candidates = {}
            for path in files:
                if not PurePosixPath(path).is_relative_to(root):
                    continue
                name = module_name(path, root)
                if name is None:
                    continue
                current = candidates.get(name)
                if current is None or path.endswith("/__init__.py"):
                    candidates[name] = path
                modules.setdefault(path, name)
            for name, path in candidates.items():
                index.setdefault(name, path)

        nodes, edges = [], set()
        for path, (digest, metadata, imports) in files.items():
            module = modules.get(path)
            nodes.append({"id": path, "module": module, "sha256": digest, **metadata})
            for level, base, names in imports:
                if level:
                    if module is None:
                        continue
                    package = module if path.endswith("/__init__.py") else module.rpartition(".")[0]
                    try:
                        base = importlib.util.resolve_name("." * level + base, package)
                    except ImportError:
                        continue
                for name in names:
                    if base is None:
                        target = index.get(name)
                    else:
                        target = index.get(f"{base}.{name}") or index.get(base)
                    if target and target != path:
                        edges.add((path, target))

        before, after = self.files.keys(), files.keys()
        self.snapshot = {
            "schema_version": 1,
            "repository": self.root.name,
            "revision": 1 if self.snapshot is None else self.snapshot["revision"] + 1,
            "scanned_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "nodes": nodes,
            "edges": [{"importer": source, "dependency": target} for source, target in sorted(edges)],
            "changes": {
                "added": sorted(after - before),
                "modified": sorted(path for path in before & after if self.files[path][0] != files[path][0]),
                "removed": sorted(before - after),
            },
        }
        self.files = files
        return True


def encode(value):
    return json.dumps(value, separators=(",", ":")).encode("utf-8")


def serve(repo, port, interval):
    assets = Path(__file__).with_name("web")
    routes = {
        "/": ("text/html; charset=utf-8", (assets / "index.html").read_bytes()),
        "/app.js": ("text/javascript; charset=utf-8", (assets / "app.js").read_bytes()),
        "/style.css": ("text/css; charset=utf-8", (assets / "style.css").read_bytes()),
    }
    payload = encode({**repo.snapshot, "scan_error": None})
    stop = threading.Event()

    def watch():
        nonlocal payload
        last_error = None
        while not stop.wait(interval):
            try:
                changed = repo.scan()
                if changed or last_error is not None:
                    payload = encode({**repo.snapshot, "scan_error": None})
                last_error = None
            except (OSError, RuntimeError) as error:
                last_error = str(error)
                payload = encode({**repo.snapshot, "scan_error": last_error})

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            active_port = self.server.server_port
            allowed = {f"127.0.0.1:{active_port}", f"localhost:{active_port}"}
            if self.headers.get("Host") not in allowed:
                self.send_error(400, "Use the local server address")
                return
            path = urlsplit(self.path).path
            if path == "/api/graph":
                content_type, body = "application/json", payload
            elif path in routes:
                content_type, body = routes[path]
            else:
                self.send_error(404)
                return

            self.send_response(200)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header(
                "Content-Security-Policy",
                "default-src 'self'; base-uri 'none'; frame-ancestors 'none'",
            )
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format_string, *args):
            pass

    with ThreadingHTTPServer(("127.0.0.1", port), Handler) as server:
        thread = threading.Thread(target=watch, daemon=True)
        thread.start()
        print(f"http://127.0.0.1:{server.server_port}", flush=True)
        try:
            server.serve_forever()
        finally:
            stop.set()
            thread.join()


def main():
    parser = argparse.ArgumentParser(description="Watch Python imports in a Git working tree.")
    parser.add_argument("repository", nargs="?", default=".")
    parser.add_argument("--source-root", action="append", help="Repository-relative import root. Repeat in priority order.")
    parser.add_argument("--json", action="store_true", help="Print a snapshot and exit.")
    parser.add_argument("--port", type=int, default=8765, help="Use 0 to pick a free local port.")
    parser.add_argument("--interval", type=float, default=1.0, help="Minimum seconds between scans.")
    options = parser.parse_args()
    if not math.isfinite(options.interval) or options.interval <= 0:
        parser.error("--interval must be a finite positive number")
    if not 0 <= options.port <= 65535:
        parser.error("--port must be between 0 and 65535")
    try:
        repo = RepositoryMap(options.repository, options.source_root)
        repo.scan()
        if options.json:
            json.dump({**repo.snapshot, "scan_error": None}, sys.stdout, indent=2)
            print()
        else:
            serve(repo, options.port, options.interval)
    except KeyboardInterrupt:
        return 0
    except (OSError, RuntimeError, ValueError) as error:
        print(f"codebase-map: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
