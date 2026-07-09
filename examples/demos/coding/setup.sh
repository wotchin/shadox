#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "$script_dir/../../.." && pwd)"
workspace="${1:-$repo_root/target/shadox-demos/coding-workspace}"

rm -rf "$workspace"
mkdir -p "$workspace/src" "$workspace/generated" "$workspace/tests/snapshots" "$workspace/scripts"

cat > "$workspace/README.md" <<'EOF'
# Coding Agent Demo Workspace

This small workspace is intentionally simple. The demo command mutates code,
generated files, snapshots, and temporary artifacts before failing.
EOF

cat > "$workspace/src/app.py" <<'EOF'
def greeting(name: str) -> str:
    return f"hello, {name}"


if __name__ == "__main__":
    print(greeting("agent"))
EOF

cat > "$workspace/tests/test_app.py" <<'EOF'
from src.app import greeting


def test_greeting():
    assert greeting("agent") == "hello, agent"
EOF

cat > "$workspace/tests/snapshots/greeting.snap" <<'EOF'
hello, agent
EOF

cat > "$workspace/generated/client.py" <<'EOF'
# generated client v1

CLIENT_VERSION = "v1"
EOF

cp "$script_dir/demo-agent-fix.sh" "$workspace/scripts/demo-agent-fix.sh"
chmod +x "$workspace/scripts/demo-agent-fix.sh"

echo "created coding demo workspace: $workspace"
echo "next:"
echo "  cd $workspace"
echo "  shadox run --profile workspace-write --allow-write . --versioned-workspace . --rollback-on-failure --summary .shadox/demo-summary.json --trace .shadox/demo-trace.jsonl -- ./scripts/demo-agent-fix.sh"
