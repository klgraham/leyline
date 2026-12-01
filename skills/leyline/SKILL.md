---
name: leyline
description: Trace callers, dependencies, and the impact of Git worktree changes using Leyline's static code graph. Use when a question depends on relationships between definitions or on which code an edit affects.
---

# Leyline

Use the Leyline MCP tools when available. Obtain the target directory from the task's workspace or run `pwd -P` there. Pass that directory as `repository` on **each** call, including follow-ups and pagination. A subdirectory of a Git checkout selects the whole worktree. The server may have a different working directory from the agent.

- To trace callers, use `search_symbols` with the definition name. Select the match by file and qualified name. Pass its exact `id` to `references` as `symbol_id` with `direction: "incoming"`. Read the reported lines in the source symbol's file to confirm the call.
- To trace what a definition uses, follow its `outgoing` references. Keep the same checkout when following an edge.
- To assess edits, use `blast_radius`. Its default base is `HEAD` for uncommitted changes. For a branch review, supply the merge base with the target branch. Follow the witness paths and check the reported uncertainties before drawing conclusions.

Use the returned next offset when the answer needs another page. TypeScript and Ruby have declaration coverage only. For dynamic or unresolved relationships, inspect the source.

If MCP is unavailable, run `leyline --impact` in the target worktree for a change report, or `leyline --json` for the full graph. Invoke the executable by name from PATH.
