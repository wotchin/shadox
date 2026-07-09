#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "$script_dir/../../.." && pwd)"
workspace="${1:-$repo_root/target/shadox-demos/data-workspace}"

rm -rf "$workspace"
mkdir -p "$workspace/raw" "$workspace/scripts"

cat > "$workspace/raw/orders.csv" <<'EOF'
order_id,customer,amount
1001,ada,42.50
1002,grace,19.25
1003,ada,-7.00
1004,linus,88.10
EOF

cat > "$workspace/README.md" <<'EOF'
# Data Agent Demo Workspace

The data build script writes features, reports, charts, and partial exports,
then fails validation because the raw dataset contains a negative amount.
EOF

cp "$script_dir/build_features.py" "$workspace/scripts/build_features.py"
chmod +x "$workspace/scripts/build_features.py"

echo "created data demo workspace: $workspace"
echo "next:"
echo "  cd $workspace"
echo "  shadox run --versioned-workspace . --rollback-on-failure --summary .shadox/data-summary.json --trace .shadox/data-trace.jsonl -- python3 scripts/build_features.py"
