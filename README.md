# Codebase Map

Browse a Python repository as linked API documentation. Start with the repository graph, open a module, then follow a class or function to its definition, its dependencies, or the code that uses it.

## Run it

Requires Git and Python 3.10 or newer. From the `codebase-map` directory, run

```bash
python3 codebase_map.py /path/to/repository
```

Open [the local browser](http://127.0.0.1:8765). To explore Codebase Map itself, pass `.` as the repository. Open `codebase_map.py`, choose `main`, and follow the **constructs** link to `RepositoryMap`. Open its `scan` method, then follow **called by** back to `main`. Each page has a bookmarkable URL and supports browser Back and Forward.

## Explore the graph

- **Modules** draws the import graph. Click a module header to see its definitions and the local symbols used throughout that file.
- **Symbols** expands the cards to include classes, methods, functions, and nested definitions. Arrows point from a use to its target. Hover or focus a row to highlight its connections. Click the row to open its page.
- **Explorer** searches module paths and qualified symbol names. Press `/` to focus it. Results open the matching definition directly.
- Each definition page shows its signature and full docstring. When a docstring is missing, a labeled summary describes observable operations such as returned expressions and method calls. **Uses** and **Used by** list local relationships and the line numbers in the referencing file. On a module or class page, the lists also identify uses in its members.

The scanner parses source without importing or executing the repository. It resolves local imports and aliases, lexical definitions, class construction, direct calls, simple typed or locally constructed receivers, inheritance, decorators, and type references. Indirect dispatch, ambiguous assignments, wildcard imports, and third-party definitions can leave gaps. The graph describes references in source. Conditional paths may never execute.

## Working-tree updates

Saved edits, additions, and removals refresh the graph automatically. The scanner reads tracked and non-ignored untracked Python files. An invalid file stays in the module index with a diagnostic until it parses again. A rename appears as a removal and an addition.

The default import roots are `src/` and the repository root, in that order. Repeat `--source-root` to select other roots in priority order. Use `--interval SECONDS` to change the scan frequency or `--port PORT` to select a local port. The server binds to localhost.

## Read the graph from an agent

```bash
python3 codebase_map.py /path/to/repository --json
curl -sS http://127.0.0.1:8765/api/graph
```

Schema version 2 retains the file-level `nodes` and import `edges`. Each entry in `symbols` describes a module or definition and identifies its owning `parent`. Each `symbol_edges` entry has a `source`, `target`, relationship `kind`, and `lines` in the source file. Incoming references are the same edges read in reverse.

The endpoint includes a process-local `revision`, the latest batch of changed paths, and a `scan_error` if a scan failed. It supports conditional requests with `ETag`. Unchanged files reuse their parsed syntax trees. When a file changes, the scanner resolves connections across the repository again.
