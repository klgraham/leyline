# Codebase Map

Explore a Python working tree in a row of connected inspectors. Follow a relationship to open the next pane. The caller, callee, and path between them stay within reach. The design draws on the [Glamorous Toolkit Inspector](https://book.gtoolkit.com/inspector-6k9vwubemen05fcxg4kv6wi6b).

## Run it

Requires Git and Python 3.10 or newer. From the `codebase-map` directory, run

```bash
python3 codebase_map.py /path/to/repository
```

Open [the local browser](http://127.0.0.1:8765). To inspect Codebase Map itself, pass `.` as the repository.

## Follow a call

1. Select `codebase_map.py` in the repository graph. Its structure opens beside the graph.
2. Select `main` under **Functions**. The **Behavior** view shows its local references in source order, including the line that constructs a `RepositoryMap`.
3. Select `RepositoryMap` on that line. Its methods appear beside the caller. Select `scan` to continue.
4. Return to the `main` pane using the inspection trail. Select `serve` to explore a different branch. Browser Back restores the previous trail.

Each pane scrolls independently. The trail buttons bring earlier panes into view. Switching a pane's view keeps its neighbors open. Closing a pane also closes its descendants. The URL records the open objects and their selected views, so you can bookmark or share a trail on the same server. Earlier single-symbol bookmarks still open.

## Inspector views

- The repository offers the module and symbol graph, a module list, and the latest working-tree changes. Press `/` to find a symbol by name or path and start another trail.
- Modules and classes group their members by kind. Expand **Declaration and description** for the signature and documentation. Classes with resolved inheritance links also offer a **Hierarchy** view.
- Functions and methods open on **Behavior**, with a docstring or labeled source-derived summary and clickable reference sites.
- **Connections** shows incoming and outgoing relationships. For a class or module it includes relationships in its members. **Source** shows the indexed revision with original file line numbers.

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
