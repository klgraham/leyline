# Leyline

Leyline maps Python, JavaScript, TypeScript, Ruby, Rust, Go, and Zig code in a Git working tree. Follow a call in the browser, trace which callers a change could affect, or query the same graph from a coding agent. The browser layout draws on the [Glamorous Toolkit Inspector](https://book.gtoolkit.com/inspector-6k9vwubemen05fcxg4kv6wi6b).

## Run Leyline

Leyline runs as one executable with the browser interface embedded. To run it, you need Git on your PATH and a browser. The release workflow builds, tests, and packages Apple Silicon and Intel macOS, x86-64 Linux, and x86-64 Windows executables on native runners. Downloads will appear once the first release is published. [GitHub Releases](https://github.com/klgraham/codebase-map/releases)

After extracting the archive, run `./leyline --version` to check the executable, then run `./leyline /path/to/repository` to browse a working tree. In Windows PowerShell, use `.\leyline.exe` with the same arguments.

The macOS executables ship without Developer ID signing or notarization. Gatekeeper may require your approval the first time you run a download. [Apple’s Gatekeeper guidance](https://support.apple.com/en-us/102445)

To build locally, use a checkout with Rust and a C compiler.

```bash
cargo build --release --locked
./target/release/leyline .
```

The Windows executable is `target\release\leyline.exe`. Run this command when the executable is on your PATH.

```bash
leyline .
```

Open the URL Leyline prints. The server binds to localhost and chooses a free port by default. Pass `--port 8765` to reuse the same address across runs. Pass a repository path to browse another working tree.

## Follow a call

Run Leyline on its own checkout to trace the call that draws the repository graph.

1. Open **Modules** in the repository inspector and select `web/app.js`.
2. Select `graphPanel` under **Functions**, then open **Members** and select `refresh`.
3. In the **Behavior** view, select `repositoryDrawing` at its call site. Leyline opens the function from `web/graph.js` in the next pane.
4. Open **Source** to read the definition. Use the inspector trail or your browser's Back button to return to the caller.

The URL records the open inspectors and their views. To reuse a bookmark across runs, serve the same repository on the same port.

## Ask a question about a symbol

Open a function and select **Ask**. Type `What calls this?`, `Which callers are outside this module?`, or `What does this call?` and press Enter. You can also click any of the three questions. The answer opens in the next pane. Each row names a resolved definition and shows the file and first call site. Select a result to continue exploring.

The question box uses these local graph queries. It also accepts the selected symbol's name in the first and third questions, such as `What calls score?`. “Outside this module” means the caller is in another source file.

## Add a repository inspector view

Create `.leyline/views.json` at the repository root and reload the browser. For example, Leyline's own checkout adds a **Drawing calls** tab to the function that refreshes the graph:

```json
[
  {
    "title": "Drawing calls",
    "file": "web/app.js",
    "symbol": "graphPanel.refresh",
    "query": "callees"
  }
]
```

Each view needs a unique title and one query from `callers`, `external_callers`, or `callees`. The optional `file`, `symbol`, and `kind` fields match the repository-relative file path, qualified name, and symbol kind exactly. All supplied fields must match. Rows use the first call-site line for ordering, and each opens the related definition.

## Inspect a Git change in the browser

Open **Git changes** in the repository pane to compare the working tree with `HEAD`. Select either side of a changed definition to inspect its dependents up to three reference steps away. Expand the investigation by selecting a reference in the chain. The next pane highlights the source line in that snapshot. **Definition source** opens the excerpt at the declaration itself.

A removed definition opens against the base commit. If the working-tree index advances, reopen its changed definition to see fresh evidence. **Refresh comparison** also picks up a new commit or changes to files outside the source index. The **Changes** tab continues to list files from the most recent scan.

## What the graph covers

- **Python** (`.py`) resolves local imports and aliases, lexical definitions, calls, class construction, simple typed or locally constructed receivers, inheritance, decorators, and type references. Import resolution checks `src/` before the repository root. Repeat `--source-root PATH` to set repository-relative Python import roots in priority order.
- **JavaScript** (`.js`, `.jsx`, `.mjs`, `.cjs`) indexes functions, arrows declared as variables, classes, and methods. It resolves static relative ES module imports, including named, default, and namespace imports and explicit re-exports. It also follows calls through known class receivers and resolves JSX component names from local bindings. Arrow functions in class fields have no symbol entry. CommonJS files are indexed for local definitions and references. Dependencies through `require()` and `module.exports` remain unresolved.
- **TypeScript** (`.ts`, `.tsx`, `.mts`, `.cts`, including declaration files such as `.d.ts`) indexes named functions, variables, classes, members, interfaces, type aliases, enums, and namespaces. Coverage is limited to declarations.
- **Ruby** (`.rb`, `.rake`, `.gemspec`, `Gemfile`, `Rakefile`) indexes classes, modules, instance and singleton methods, method aliases, and constant assignments. Coverage is limited to declarations.
- **Rust** (`.rs`) follows direct calls and type references through conventional `mod` layout, explicit `use` paths and aliases, and inherent associated functions. Macro expansion, conditional compilation, Cargo dependency resolution, and trait dispatch can leave gaps.
- **Go** (`.go`) follows same-package names, package-qualified calls, and type references. Import resolution uses the enclosing `go.mod` module and explicit local directory replacements. File import edges point to files supplying a resolved symbol or an explicit `init` function. Build tags, dynamically selected methods, and dependencies outside the checkout can leave gaps.
- **Zig** (`.zig`) follows direct calls, static container members, and relative `@import("file.zig")` paths, including constant aliases. Named modules supplied by the build and runtime-selected targets can leave gaps.

Source files use UTF-8 by default. Python files can declare a supported encoding such as `latin-1`. An unsupported encoding such as `cp437` produces a diagnostic on the file.

Leyline reads and parses source without executing it. Dynamic dispatch, ambiguous bindings, wildcard re-exports, third-party packages, and cross-language boundaries such as FFI or RPC can leave gaps. A reference shows a relationship in the source, even when the containing code never runs.

## Working-tree updates

Leyline reads tracked files and non-ignored untracked files. Saving a supported file updates the graph automatically. Parse errors remain visible in the module list, and a rename appears as a removal and an addition. Use `--interval SECONDS` to change the default one-second interval. The CLI, browser and MCP server share a persistent SQLite index. On restart, Leyline checks file metadata and reuses the last complete revision. A changed file contributes new parser facts. Go body edits can update one package when declaration identities and exports are stable. Other changes trigger a resolution pass over the stored facts.

On the first browser or MCP session, Leyline builds the index in the background with up to four parser workers. The browser opens immediately. Once every declaration has been collected, symbol search returns complete, ranked results while Leyline resolves references and builds the trigram index. Following a reference, running an impact query that needs the graph, or exporting the full graph waits for that work. If the process stops after the symbols are saved, the next session can search them while it finishes the graph.

Leyline stores the index under the user cache directory in a folder named `leyline`. Set `LEYLINE_CACHE_DIR` to a private directory outside the checkout to choose another location. The cache includes source text. Each worktree and ordered set of Python source roots has its own index. Historical Git comparisons create a resolved index per requested commit and share identical source and parser facts with the worktree. To reclaim the space, close Leyline processes and remove the cache directory. The next run rebuilds it.

## Trace the impact of a change

From a Git checkout, run:

```bash
leyline . --impact
```

The default base is `HEAD`. To review a feature branch, compare the current working tree with the commit where it diverged from the target branch:

```bash
leyline . --impact --base "$(git merge-base HEAD master)" --depth 3
```

Leyline maps edits to definitions and follows incoming references. For example, if `quote()` calls a changed `score()` and `checkout()` calls `quote()`, review `quote()` as a direct caller and `checkout()` as a transitive caller. For a removed definition, the evidence comes from the base revision. Use these paths to choose code and tests to inspect. A caller can remain compatible, and runtime dispatch, configuration, or an external consumer can introduce dependencies outside the graph.

The JSON separates changed symbols, direct dependents, transitive dependents, and file-level import evidence. A change to a Go module manifest can also produce `resolution_changes` when a reference in unchanged source points to a different definition. Each witness identifies its snapshot and source lines. A caller can appear once for the base and once for the working tree. Check `uncertainties` for parse errors, unsupported changes, and traversal limits. Large results are paged. Use the reported next offset with `--offset` to read further and `--limit` to set the page size per section. For a reproducible cross-module example, see the [Kubernetes benchmark](docs/monorepo-benchmark.md).

## Connect a coding agent

Configure the agent's stdio MCP client to launch `leyline /absolute/path/to/repository --mcp`. Use an absolute path to the executable if it is outside the client's PATH. For example, register one checkout with Codex:

```bash
codex mcp add leyline -- /absolute/path/to/leyline /absolute/path/to/repository --mcp
```

Ask the agent to run `blast_radius` to review a change. To explore a planned edit, call `search_symbols` with the function name, then pass its ID to `references` with `direction: "incoming"` to find its known users. All three tools read the configured checkout.

## Read the graph as JSON

```bash
leyline . --json
curl -fsS "http://127.0.0.1:8765/api/graph"
```

Use the server's printed port in the HTTP URL. Schema version 2 includes file-level `nodes` and import `edges`. A node's `sha256` identifies the scanned source revision. Fetch the corresponding source at `/api/source/<sha256>`.

Each entry in `symbols` describes a module or definition and identifies its owning `parent`. Each `symbol_edges` entry has a `source`, `target`, relationship `kind`, and source `lines`. The snapshot carries a persistent `revision`, the latest batch of `changes`, and a `scan_error` if the watch loop encounters an error. The graph endpoint supports conditional requests with `ETag`.

## Package a release

Run **Build Leyline release archives** in GitHub Actions to produce test archives. Each archive includes `THIRD-PARTY-NOTICES.txt`. Pushing a `v*` tag builds the same archives and attaches them to a draft release for review.

## License

Leyline is available under the [MIT License](LICENSE).
