#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
workspace="${1:-/tmp/shadox-demos/agent-fs-workspace}"
mountpoint="${2:-/tmp/shadox-demos/agent-fs-mnt}"

rm -rf "$workspace" "$mountpoint"
mkdir -p "$workspace/scripts" "$workspace/snapshots" "$workspace/src" "$mountpoint"

cat > "$workspace/src/render.py" <<'EOF'
def render_card(name: str) -> str:
    return f"card:{name}:ready"
EOF

cat > "$workspace/snapshots/baseline.snap" <<'EOF'
card:baseline:ready
EOF

cat > "$workspace/README.md" <<'EOF'
# Agent FS Resilience Demo Workspace

Mount this workspace through `shadox fs mount`, run `scripts/update_snapshots.py`
from the mountpoint, and use `fuse-control` to inject slow or failing I/O.
EOF

cp "$script_dir/update_snapshots.py" "$workspace/scripts/update_snapshots.py"
chmod +x "$workspace/scripts/update_snapshots.py"

echo "created agent FS demo workspace: $workspace"
echo "created mountpoint: $mountpoint"
echo "next:"
echo "  run_id=\$(uuidgen | tr '[:upper:]' '[:lower:]')"
echo "  shadox fs mount $workspace $mountpoint --workspace $workspace --run-id \$run_id --commit-on-unmount"
echo "  shadox fs fuse-control \$run_id --workspace $workspace --op write --path-contains snapshots --error enospc"
echo "  (cd $mountpoint && python3 scripts/update_snapshots.py)"
echo "  shadox fs fuse-metrics \$run_id --workspace $workspace"
