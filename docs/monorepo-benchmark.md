# Benchmarking change impact on Kubernetes

The test changes `IsNotFound` in a staged Kubernetes module and follows its incoming references across the main repository. At the pinned commit there are 32,100 tracked paths, 18,373 Go files, and 41 `go.mod` files. The root module maps `k8s.io/apimachinery` to a local directory using a replacement directive. The scheduler calls the function on line 744. [Module replacement](https://github.com/kubernetes/kubernetes/blob/352bac470673198901700bbc35c02cff2a60a50f/go.mod#L223) · [Definition](https://github.com/kubernetes/kubernetes/blob/352bac470673198901700bbc35c02cff2a60a50f/staging/src/k8s.io/apimachinery/pkg/api/errors/errors.go#L529) · [Known caller](https://github.com/kubernetes/kubernetes/blob/352bac470673198901700bbc35c02cff2a60a50f/pkg/scheduler/schedule_one_podgroup.go#L744)

## Repeat the workload

Run the following from the Leyline checkout. It fetches Kubernetes into a fresh temporary directory and adds one line to the function body.

```sh
cargo build --locked --release
repo=$(mktemp -d)
git -C "$repo" init --quiet
git -C "$repo" fetch --quiet --depth=1 https://github.com/kubernetes/kubernetes.git 352bac470673198901700bbc35c02cff2a60a50f
git -C "$repo" checkout --quiet --detach FETCH_HEAD
file=staging/src/k8s.io/apimachinery/pkg/api/errors/errors.go
node --input-type=module - "$repo/$file" <<'JS'
import { readFileSync, writeFileSync } from "node:fs";
const file = process.argv[2];
const source = readFileSync(file, "utf8");
const header = "func IsNotFound(err error) bool {\n";
if (!source.includes(header)) throw new Error("Expected function was missing");
writeFileSync(file, source.replace(header, header + "\t_ = err // Leyline impact benchmark\n"));
JS
export LEYLINE_CACHE_DIR="$(mktemp -d)"
node scripts/benchmark-mcp.mjs target/release/leyline "$repo" "${file}::IsNotFound" HEAD IsNotFound
```

The probe starts one MCP server, searches twice, reads incoming references, then requests two identical depth-two impact reports. It prints elapsed wall time and the total incoming edge count. Run the Node command again with the same cache directory to measure a process restart. A first build needs an empty index directory. Both runs can reuse the operating system’s file cache. To measure peak resident memory, prefix the Node command with `/usr/bin/time -l` on macOS or `/usr/bin/time -v` on Linux.

To check a particular path in an MCP client, call `references` with `direction: "outgoing"` and `symbol_id: "pkg/scheduler/schedule_one_podgroup.go::updateInitiallyScheduledCondition"`. The result includes the edge to `IsNotFound` at line 744. An edge groups all the call sites or references of the same kind between a source and target. An impact report can contain a witness from each snapshot.

## Background indexing

On the same pinned Kubernetes workload, the background builder returned the first complete `IsNotFound` search in **11.51 s**. The previous synchronous SQLite build took **56.47 s**, and the earlier in-memory implementation took **26.01 s**. The client issued requests immediately after MCP initialization.

| Operation | Background builder |
| --- | ---: |
| First exact search in a cold process | 11.51 s |
| Second search while references were building | 0.82 s |
| First reference page, issued immediately after the two searches | 26.03 s |
| First search after reopening a complete index | 0.36 s |
| Reference page after reopening | 0.36 s |

The first reference page arrived about 38.4 s after the first search request. Its 26.03 s includes the remaining build time. The process peaked at 275 MiB RSS during the cold run and 33 MiB after reopening. The browser also served an early search in a headless Chrome run, then opened the selected definition when its references became available. These are single runs on a warm OS file cache.

A separate recovery run killed the MCP process after the first search, while the on-disk graph was incomplete. The replacement process returned the same search page in 0.79 s and resumed indexing. Both the recovered and uninterrupted runs returned 676 incoming edges and the scheduler witness at line 744.

## Synchronous baseline

The same Apple Silicon Mac with 128 GiB of RAM ran two release executables against the same modified checkout. The previous executable came from `faaaa3c`. The operating system’s file cache was warm. The fixture contained 18,382 supported source files and 199 MB of source. Times below include the MCP request and the worktree check.

| Operation | Previous in-memory index | Persistent SQLite index |
| --- | ---: | ---: |
| Build worktree index and return first search | 26.01 s | 56.47 s |
| First search in a new process with an existing index | 26.01 s (rebuild) | 0.36 s |
| Repeat symbol search | 0.49 s | 0.35 s |
| Return first page of 676 incoming edges | 0.45 s | 0.35 s |
| First depth-two impact, including creation of the Git base index | 4.82 s | 29.77 s |
| Repeat the same impact query | 2.57 s | 2.71 s |
| Refresh impact after a second one-line body edit | 4.29 s | 5.39 s |

The previous MCP process peaked at **4.93 GiB RSS**. For SQLite, separate processes peaked at **184 MiB** building the worktree, **166 MiB** building the base and handling a second edit, and **28 MiB** reopening the index for searches and references. After closing the processes, the worktree database occupied 787 MiB and the Git base database occupied 505 MiB. SQLite’s write-ahead log temporarily requires additional space while building an index.

The complete search, references and impact responses matched between executables, including witness order and the scheduler call at line 744. Each cell reports one measured operation. For the persistent index, the repeat search and references rows use the reopened read session. The second edit added another assignment inside the same function. Both edits preserved the function’s behavior.

## Scale limits

The browser and MCP server query indexed rows as needed. The CLI streams the full JSON snapshot, and the HTTP full-graph endpoint uses a temporary file. Library callers can still explicitly materialize all four graph arrays with `Repository::graph()`.

Refresh checks the worktree’s paths and file metadata. A Go body edit that preserves declaration identities and package exports can be resolved locally. Other edits may require full resolution. The worktree inventory, per-language resolver tables, and the portion of the graph reached by an impact query still consume memory proportional to their inputs. Each distinct Git base compared adds another resolved database. It reuses source and parsed facts from the worktree content catalog.
