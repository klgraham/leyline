# Set up Leyline MCP for Codex or Claude Code

The Leyline executable includes the MCP server. Your client launches it locally over stdio and passes the path to the Git checkout it should index.

Download or build the executable using the [Leyline installation instructions](../README.md#run-leyline). Install the CLI for your client and make sure Git is on your `PATH`.

In the commands below, replace the first absolute path with the Leyline executable and the second with the root of the Git checkout you want to inspect. On Windows, use the full path to `leyline.exe`.

## Codex

Register the server with the Codex CLI and check its configuration.

```sh
codex mcp add leyline -- "/absolute/path/to/leyline" "/absolute/path/to/repository" --mcp
codex mcp get leyline
```

Start a new Codex session. Enter `/mcp` to check that Leyline is available. The registration points to the same checkout even when you start Codex in another directory.

## Claude Code

From the root of the checkout you want to inspect, register the server and check that Claude Code can connect.

```sh
claude mcp add --transport stdio --scope local leyline -- "/absolute/path/to/leyline" "/absolute/path/to/repository" --mcp
claude mcp get leyline
```

The `local` scope makes the registration available to you in this project. Start a new Claude Code session in the checkout and enter `/mcp` to check the connection.

## Try a query

Ask the client to use Leyline to find a function you know is in the checkout. For example, if you registered the Leyline repository, ask:

> Use Leyline to find `repositoryDrawing` and show me its definition and call sites.

For a change review, ask the client to run Leyline's `blast_radius` against `HEAD` or another Git revision. The report traces static references from changed definitions to their dependents.
