#!/usr/bin/env bash
# Claude Code PreToolUse hook: nudge the agent to run workspace-mutating shell
# commands through `shadox run`, so each command becomes an observable,
# reversible transaction (checkpoint + diff + rollback + structured summary).
#
# Behavior: when the agent invokes the Bash tool with a command that looks
# side-effecting AND is not already wrapped in a `shadox` call, deny with an
# actionable reason telling the agent how to re-issue the command as a shadox
# transaction. Pure reads and already-wrapped commands pass through untouched.
#
# Requires: jq, grep. Wire it up via .claude/settings.json (see settings.json).

set -euo pipefail

# Fail open: if a dependency is missing, never block the agent's shell.
command -v jq >/dev/null 2>&1 || exit 0

input="$(cat)"
tool_name="$(printf '%s' "$input" | jq -r '.tool_name // empty')"

# Only shape Bash invocations; let every other tool through.
if [[ "$tool_name" != "Bash" ]]; then
  exit 0
fi

command="$(printf '%s' "$input" | jq -r '.tool_input.command // empty')"

# Already wrapped or a shadox management call — nothing to do.
if [[ "$command" == *"shadox "* ]]; then
  exit 0
fi

# Side-effecting commands we want inside a transaction. Conservative pattern:
# common file mutators plus build/test/package/migration tooling.
if printf '%s' "$command" | grep -Eq '\b(rm|mv|cp|mkdir|chmod|chown|ln|touch|tee|sed -i|cargo (test|build|run|fix|fmt|clippy)|rustc|npm|npx|pnpm|yarn|pytest|python|python3|pip|go (test|build|run|mod)|make|cmake|terraform|kubectl|helm|git (checkout|reset|clean|rebase|merge|restore|rm|commit))\b'; then
  cat <<'JSON'
{
  "hookSpecificOutput": {
    "hookEventName": "PreToolUse",
    "permissionDecision": "deny",
    "permissionDecisionReason": "This looks like a workspace-mutating command. Re-run it as a shadox transaction so the workspace is checkpointed and recoverable on failure:\n\n  shadox run --versioned-workspace . --rollback-on-failure -- <your command>\n\nThen read .shadox/last-summary.json for the structured result (failure.kind, fs.changed_files, fs.rolled_back). Run `shadox agent-guide` for the full contract."
  }
}
JSON
  exit 0
fi

exit 0
