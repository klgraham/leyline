import subprocess
import tempfile
import unittest
from pathlib import Path
from textwrap import dedent

from codebase_map import RepositoryMap


class SymbolBrowserTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        subprocess.run(["git", "init", "-q", self.root], check=True)
        self.write("src/pkg/__init__.py", "from .model import Record")
        self.write("src/pkg/model.py", '''
            class Record:
                """A measurement from the sensor."""

                def read(self, *, scale: int = 1) -> int:
                    return self.value * scale

            def factory() -> Record:
                return Record()
        ''')
        self.write("src/pkg/service.py", '''
            from . import Record as Reading
            import pkg.model as models

            class Reader(Reading):
                def __init__(self, record: Reading):
                    self.record = record

                async def run(self):
                    return self.record.read()

            def handle(x: "Reading"):
                def inner():
                    return x.read()
                item = models.factory()
                item.read()
                return inner()

            def ambiguous(Reading):
                return Reading()

            def uncertain(choice):
                value = Reading()
                if choice:
                    value = object()
                return value.read()

            first = Reader(Reading()).read()
        ''')
        self.repo = RepositoryMap(self.root, None)
        self.repo.scan()

    def write(self, path, code):
        file = self.root / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(dedent(code).strip() + "\n")

    def test_reference_ownership_and_documentation(self):
        data = self.repo.snapshot
        symbols = {s["id"]: s for s in data["symbols"]}
        model = "src/pkg/model.py::"
        service = "src/pkg/service.py"
        edges = {(e["source"], e["target"], e["kind"]): e["lines"] for e in data["symbol_edges"]}
        self.assertEqual(symbols[model + "Record"]["summary"], "A measurement from the sensor.")
        read = symbols[model + "Record.read"]
        self.assertEqual(read["parent"], model + "Record")
        self.assertEqual(read["signature"], "def read(self, *, scale: int=1) -> int")
        self.assertIn("self.value * scale", read["summary"])
        self.assertEqual(symbols[service + "::Reader.run"]["signature"], "async def run(self)")
        for caller, target, kind in [
            ("", "Record", "imports"),
            ("::Reader", "Record", "inherits"),
            ("::Reader.__init__", "Record", "annotates"),
            ("::Reader.run", "Record.read", "calls"),
            ("::handle", "Record", "annotates"),
            ("::handle", "factory", "calls"),
            ("::handle", "Record.read", "calls"),
            ("::handle.inner", "Record.read", "calls"),
            ("", "Record.read", "calls"),
            ("", "Record", "constructs"),
        ]:
            with self.subTest(caller=caller, target=target, kind=kind):
                self.assertIn((service + caller, model + target, kind), edges)
        self.assertEqual(edges[(service + "::Reader.run", model + "Record.read", "calls")], [9])
        self.assertFalse(any(src.endswith("::ambiguous") for src, _, _ in edges))
        self.assertNotIn((service + "::uncertain", model + "Record.read", "calls"), edges)
        self.assertTrue(all(src in symbols and dst in symbols for src, dst, _ in edges))

    def test_inherited_calls_decorators_and_callbacks(self):
        self.write("src/pkg/views.py", """
            from .model import Record

            def observe(fn): return fn

            class View(Record):
                @observe
                def read(self):
                    return super().read()

            def collect(rows):
                callback = lambda item: observe(item)
                return [callback(row) for row in rows]
        """)
        self.repo.scan()
        prefix = "src/pkg/views.py::"
        edges = {(e["source"], e["target"], e["kind"]) for e in self.repo.snapshot["symbol_edges"]}
        self.assertIn((prefix + "View.read", "src/pkg/model.py::Record.read", "calls"), edges)
        self.assertIn((prefix + "View.read", prefix + "observe", "decorated by"), edges)
        self.assertIn((prefix + "collect", prefix + "observe", "calls"), edges)

    def test_relink_after_error_repair_and_removal(self):
        self.assertFalse(self.repo.scan())
        path = "src/pkg/model.py"
        self.write(path, "class Record(")
        self.assertTrue(self.repo.scan())
        data = self.repo.snapshot
        self.assertTrue(next(n for n in data["nodes"] if n["id"] == path)["parse_error"])
        self.assertFalse(any(e["target"].startswith(path + "::") for e in data["symbol_edges"]))
        self.write(path, "class Record:\n    def read(self): return 42")
        self.repo.scan()
        self.assertTrue(any(e["target"] == path + "::Record.read" for e in self.repo.snapshot["symbol_edges"]))
        (self.root / path).unlink()
        self.repo.scan()
        self.assertEqual(self.repo.snapshot["changes"]["removed"], [path])
        self.assertFalse(any(s["file"] == path for s in self.repo.snapshot["symbols"]))


if __name__ == "__main__":
    unittest.main()
