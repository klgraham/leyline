# Leyline

Leyline maps Python and JavaScript code in a Git working tree. Follow a call, import, or other relationship to open the next inspector beside the current one. The layout draws on the [Glamorous Toolkit Inspector](https://book.gtoolkit.com/inspector-6k9vwubemen05fcxg4kv6wi6b).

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

## What the graph covers

- **Python** (`.py`) resolves local imports and aliases, lexical definitions, calls, class construction, simple typed or locally constructed receivers, inheritance, decorators, and type references. Import resolution checks `src/` before the repository root. Repeat `--source-root PATH` to set repository-relative Python import roots in priority order.
- **JavaScript** (`.js`, `.jsx`, `.mjs`, `.cjs`) indexes functions, arrows declared as variables, classes, and methods. It resolves static relative ES module imports, including named, default, and namespace imports and explicit re-exports. It also follows calls through known class receivers and resolves JSX component names from local bindings. Arrow functions in class fields have no symbol entry. CommonJS files are indexed for local definitions and references. Dependencies through `require()` and `module.exports` remain unresolved.

JavaScript source uses UTF-8. Python source defaults to UTF-8 and can declare a supported encoding such as `latin-1`. An unsupported encoding such as `cp437` produces a diagnostic on the file.

Leyline reads and parses source without executing it. Dynamic dispatch, ambiguous bindings, wildcard re-exports, and third-party packages can leave gaps. A reference shows a relationship in the source, even when the containing code never runs.

## Working-tree updates

Leyline reads tracked files and non-ignored untracked files. Saving a supported file updates the graph automatically. Parse errors remain visible in the module list, and a rename appears as a removal and an addition. Use `--interval SECONDS` to change the default one-second interval. Unchanged files reuse their parsed syntax trees.

## Read the graph as JSON

```bash
leyline . --json
curl -fsS "http://127.0.0.1:8765/api/graph"
```

Use the server's printed port in the HTTP URL. Schema version 2 includes file-level `nodes` and import `edges`. A node's `sha256` identifies the scanned source revision. Fetch the corresponding source at `/api/source/<sha256>`.

Each entry in `symbols` describes a module or definition and identifies its owning `parent`. Each `symbol_edges` entry has a `source`, `target`, relationship `kind`, and source `lines`. The snapshot carries a process-local `revision`, the latest batch of `changes`, and a `scan_error` if the watch loop encounters an error. The graph endpoint supports conditional requests with `ETag`.

## Package a release

Run **Build Leyline release archives** in GitHub Actions to produce test archives. Each archive includes `THIRD-PARTY-NOTICES.txt`. Pushing a `v*` tag builds the same archives and attaches them to a draft release for review.

## License

Leyline is available under the [MIT License](LICENSE).
