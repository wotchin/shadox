# Shadox integration for Claude Code

> Drop-in guidance + a PreToolUse hook that turns the agent's risky shell
> commands into observable, reversible shadox transactions.

## Why

When an agent edits files, runs tests, formats code, or executes migrations, a
failed command can leave the workspace half-changed. Claude Code's Bash tool
returns stdout, but stdout does not tell the agent *what the command did to the
filesystem* or *how to undo it*.

`shadox` wraps such commands with a transaction:

- checkpoint before + after,
- structured `summary.json` (failure kind, changed files, rolled-back flag),
- automatic rollback on failure,
- replay / materialize for inspecting intermediate states.

This directory makes that contract easy to adopt from Claude Code.

## Install

1. Build and install the CLI once:

   ```bash
   cargo build --release --locked
   install -Dm755 target/release/shadox ~/.local/bin/shadox
   ```

2. Make the hook executable and copy the agent guidance into your project:

   ```bash
   chmod +x examples/integrations/claude-code/hooks/preuse.sh
   # Append the CLAUDE.md snippet below to your project's CLAUDE.md.
   ```

3. Merge the `hooks` block from `settings.json` into your project's
   `.claude/settings.json` (or `.claude/settings.local.json`). The hook reads
   `tool_input.command` from the PreToolUse event and only shapes `Bash`.

## How it works

The `PreToolUse` hook matches the `Bash` tool. When the agent tries to run a
workspace-mutating command that is not already wrapped in `shadox`, the hook
returns `permissionDecision: "deny"` with a one-line reason showing the exact
`shadox run -- ... -- <command>` form to re-issue. Pure reads and already-wrapped
commands pass through untouched, so day-to-day exploration is unaffected.

To make the hook **advisory** instead of blocking, change `permissionDecision`
from `"deny"` to `"ask"` in `hooks/preuse.sh`.

## CLAUDE.md snippet

Append this to your project's `CLAUDE.md` so the agent knows the contract:

```markdown
## Shell commands and shadox

Run any command that can modify the workspace through shadox so it becomes an
observable, reversible transaction:

    shadox run --versioned-workspace . --rollback-on-failure -- <command>

After it exits, read `.shadox/last-summary.json`. Do not infer the command
outcome from stdout. Key fields:

- `failure.kind` (success / exit_non_zero / timeout / seccomp_denied / ...)
- `fs.changed_files` and `fs.changes` (per-path before/after with SHA-256)
- `fs.rolled_back` (true means the live workspace was restored to the
  pre-command checkpoint)

Discover the full contract with `shadox agent-guide --format markdown` and
`shadox capabilities --format json`.
```

## Requirements

- `shadox` on `PATH`
- `jq` and `grep` for the hook
- Linux / WSL2 for `shadox run` (the native enforcement + versioned workspace
  path is Linux-only); the hook itself runs anywhere Claude Code does
