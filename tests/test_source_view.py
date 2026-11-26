import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from urllib.error import HTTPError
from urllib.request import urlopen


class SourceViewTest(unittest.TestCase):
    def test_serves_the_indexed_revision_in_its_declared_encoding(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            subprocess.run(["git", "init", "-q", temp], check=True)
            path = root / "reader.py"
            first = '# coding: latin-1\nlabel = "café"\n'
            path.write_bytes(first.encode("latin-1"))
            script = Path(__file__).resolve().parents[1] / "codebase_map.py"
            with subprocess.Popen(
                [sys.executable, "-B", script, temp, "--port", "0", "--interval", "0.1"],
                stdout=subprocess.PIPE, text=True,
            ) as server:
                try:
                    url = server.stdout.readline().strip()
                    def fetch(path):
                        with urlopen(url + path, timeout=3) as response:
                            return response.read()

                    old = json.loads(fetch("/api/graph"))["nodes"][0]["sha256"]
                    self.assertEqual(fetch("/api/source/" + old).decode(), first)
                    second = b'label = "updated"\n'
                    path.write_bytes(second)
                    expected = hashlib.sha256(second).hexdigest()
                    deadline = time.monotonic() + 5
                    while json.loads(fetch("/api/graph"))["nodes"][0]["sha256"] != expected:
                        if time.monotonic() >= deadline:
                            self.fail("The edited revision was not published")
                        time.sleep(0.05)
                    self.assertEqual(fetch("/api/source/" + expected), second)
                    for unavailable in (old, "reader.py"):
                        with self.assertRaises(HTTPError) as error:
                            fetch("/api/source/" + unavailable)
                        self.assertEqual(error.exception.code, 404)
                        error.exception.close()
                finally:
                    server.terminate()
