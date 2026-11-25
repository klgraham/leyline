# Codebase Map

Codebase Map watches a Python Git working tree and visualizes which local files import each other. The browser and JSON endpoint use the same graph.

## Run it

Requires Git and Python 3.10 or newer. Clone the repository, then run from the `codebase-map` directory.

```bash
python3 codebase_map.py /path/to/repository
```

Open [http://127.0.0.1:8765](http://127.0.0.1:8765). Search for a file or top-level definition and follow its incoming or outgoing imports. The latest changes panel lists files added, edited, or removed in the most recent detected change. Imports parsed as statements inside functions and conditionals appear in the graph.

The tool scans approximately once per second and refreshes the browser automatically. It sees unsaved-to-Git changes once the editor writes them to disk, including non-ignored untracked files. It reports a rename as a removal and an addition. Files being edited that contain syntax errors still appear with a diagnostic. They contribute outgoing edges again once parsing succeeds.

The default import roots are `src/` and the repository root, in that order. Pass repeated `--source-root` options in priority order for other layouts. The tool reads the working tree and binds to localhost.

## Read the graph from an agent

```bash
python3 codebase_map.py /path/to/repository --json
curl -sS http://127.0.0.1:8765/api/graph
```

The one-shot command prints the current snapshot. The running endpoint includes a process-local `revision`, the latest batch of changed paths, nodes keyed by repository-relative file path, and directed edges from importer to dependency. Revisions advance when indexed content changes. If a scan fails, the endpoint keeps the last graph and includes `scan_error`.

This version maps static Python imports between repository files. Dynamic imports, runtime package resolution, external packages, and symbol-level calls are outside its scope. The scan revisits and hashes source bytes on every pass and only reparses new or changed files. Use `--interval SECONDS` to adjust the scan frequency.
