# Set up Leyline MCP for Codex or Claude Code

Register `leyline --mcp` once to inspect local Git worktrees across projects. Install [Leyline](../README.md#run-leyline) and make sure the client can find both `leyline` and `git` on its PATH.

## Codex

```sh
codex mcp add leyline -- leyline --mcp
codex mcp get leyline
```

## Claude Code

```sh
claude mcp add --transport stdio --scope user leyline -- leyline --mcp
claude mcp get leyline
```

Start a new client session and enter `/mcp` to check the connection. If you already have a registration, update its command to `leyline` and its arguments to `["--mcp"]`. A positional checkout in an older registration still sets the default directory.

## Install the agent skill

From the Leyline source checkout, copy the [leyline skill](../skills/leyline/SKILL.md) into your client's personal skills directory. For Codex:

```sh
mkdir -p ~/.agents/skills
cp -R skills/leyline ~/.agents/skills/
```

For Claude Code:

```sh
mkdir -p ~/.claude/skills
cp -R skills/leyline ~/.claude/skills/
```

In a new session, ask a graph question such as “Which functions call this definition, and where?” The skill teaches the agent to get the checkout directory from its workspace and pass it as the optional `repository` argument to each tool. A path inside a worktree selects its Git root. Relative paths resolve from the server's launch directory. Omitting the argument uses the positional checkout or, by default, the launch directory. One call never changes the default for the next.
