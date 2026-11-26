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
node scripts/benchmark-mcp.mjs target/release/leyline "$repo" "${file}::IsNotFound"
```

The probe starts one MCP server, searches twice, reads incoming references, then requests two identical depth-two impact reports. It prints elapsed wall time and the total incoming edge count. Cold means a new Leyline process; the operating system may already have cached Git objects and source files. To measure peak resident memory, prefix the Node command with `/usr/bin/time -l` on macOS or `/usr/bin/time -v` on Linux.

To check a particular path in an MCP client, call `references` with `direction: "outgoing"` and `symbol_id: "pkg/scheduler/schedule_one_podgroup.go::updateInitiallyScheduledCondition"`. The result includes the edge to `IsNotFound` at line 744. An edge groups all the call sites or references of the same kind between a source and target. An impact report can contain a witness from each snapshot.

## Measured results

One release-build run on an Apple Silicon Mac with 128 GiB of RAM covered 18,382 supported files containing 199 MB of source. The test searched for `IsNotFound` in a fresh MCP process, selected the definition in `k8s.io/apimachinery`, and verified the scheduler reference at line 744. The OS file cache was warm. Timings include the MCP round trip.

| Operation | Wall time |
| --- | ---: |
| Build the index and return the first symbol search | 25.64 s |
| Repeat the symbol search | 0.38 s |
| Fetch the first page of 676 incoming edges | 0.35 s |
| Compute depth-two impact and return the first 10 entries per category | 4.25 s |
| Repeat the same impact query | 2.53 s |
| Refresh impact after a second one-line edit | 4.30 s |

The server peaked at 4.88 GiB of resident memory across the session. These are single-run measurements. The inserted line preserves behavior, so the results show dependencies worth inspecting. They do not establish that a caller broke.

## Scale limits

Keep a server running to reuse its index between agent queries. Leyline caches parsed files, compact Go declarations and reference sites, and one base revision per session. Browser views and agent results are paged. The complete resolved graph still lives in memory. Runtime and peak memory depend on the amount of source and the number of relationships; a repository with many generated definitions or widely used APIs can cost substantially more than another checkout with the same number of files.
