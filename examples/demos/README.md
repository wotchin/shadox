# Shadox Demo Scripts

These demos create disposable workspaces under `target/shadox-demos/`. They are meant to show the product story end to end:

- an agent command mutates a workspace,
- shadox records the transaction,
- failure can roll back the live workspace,
- the failed state can still be inspected,
- optional Agent FS controls can inject degraded I/O.

Build a local debug binary first:

```bash
cargo build --features fuse
export SHADOX="$PWD/target/debug/shadox"
```

## Demo 1: Coding Agent Transaction

Create a small coding workspace:

```bash
bash examples/demos/coding/setup.sh
cd target/shadox-demos/coding-workspace
```

Run a command that edits code, generated files, snapshots, and temp artifacts before failing:

```bash
"$SHADOX" run \
  --profile workspace-write \
  --allow-write . \
  --versioned-workspace . \
  --rollback-on-failure \
  --summary .shadox/demo-summary.json \
  --trace .shadox/demo-trace.jsonl \
  -- ./scripts/demo-agent-fix.sh
```

Inspect the transaction:

```bash
python3 - <<'PY'
import json
s = json.load(open(".shadox/demo-summary.json"))
print("run_id:", s["run_id"])
print("failure:", s["failure"]["kind"])
print("before:", s["fs"]["checkpoint_before"])
print("after:", s["fs"]["checkpoint_after"])
print("rolled_back:", s["fs"]["rolled_back"])
PY

"$SHADOX" fs status .
"$SHADOX" fs journal "$(python3 -c 'import json; print(json.load(open(".shadox/demo-summary.json"))["run_id"])')" --workspace .
```

Materialize the failed result without changing the live workspace:

```bash
after="$(python3 -c 'import json; print(json.load(open(".shadox/demo-summary.json"))["fs"]["checkpoint_after"])')"
"$SHADOX" fs materialize "$after" ./failed-view --workspace . --force
find failed-view -maxdepth 3 -type f | sort
```

## Demo 2: Data Workspace Transaction

Create a data workspace:

```bash
cd -
bash examples/demos/data/setup.sh
cd target/shadox-demos/data-workspace
```

Run a data transformation that writes features, reports, charts, and partial exports before failing validation:

```bash
"$SHADOX" run \
  --versioned-workspace . \
  --rollback-on-failure \
  --summary .shadox/data-summary.json \
  --trace .shadox/data-trace.jsonl \
  -- python3 scripts/build_features.py
```

Inspect rollback and failed artifacts:

```bash
"$SHADOX" fs status .
after="$(python3 -c 'import json; print(json.load(open(".shadox/data-summary.json"))["fs"]["checkpoint_after"])')"
"$SHADOX" fs materialize "$after" ./failed-data-view --workspace . --force
find failed-data-view -maxdepth 3 -type f | sort
```

## Demo 3: Agent FS Resilience

This demo requires Linux FUSE support.

Create a FUSE-backed workspace and mountpoint. The default paths are under `/tmp` so the mountpoint is on a Linux filesystem in WSL:

```bash
cd -
bash examples/demos/agent-fs/setup.sh
run_id="$(python3 - <<'PY'
import uuid
print(uuid.uuid4())
PY
)"
"$SHADOX" fs mount /tmp/shadox-demos/agent-fs-workspace /tmp/shadox-demos/agent-fs-mnt \
  --workspace /tmp/shadox-demos/agent-fs-workspace \
  --run-id "$run_id" \
  --commit-on-unmount &
mount_pid=$!
```

Inject an `ENOSPC` failure into snapshot writes:

```bash
"$SHADOX" fs fuse-control "$run_id" \
  --workspace /tmp/shadox-demos/agent-fs-workspace \
  --op write \
  --path-contains snapshots \
  --error enospc

(cd /tmp/shadox-demos/agent-fs-mnt && python3 scripts/update_snapshots.py)
```

Read the I/O metrics, clear the fault, and run again:

```bash
"$SHADOX" fs fuse-metrics "$run_id" --workspace /tmp/shadox-demos/agent-fs-workspace
"$SHADOX" fs fuse-control "$run_id" --workspace /tmp/shadox-demos/agent-fs-workspace --clear
(cd /tmp/shadox-demos/agent-fs-mnt && python3 scripts/update_snapshots.py)
```

Unmount when done:

```bash
fusermount3 -u /tmp/shadox-demos/agent-fs-mnt || fusermount -u /tmp/shadox-demos/agent-fs-mnt || umount /tmp/shadox-demos/agent-fs-mnt
wait "$mount_pid"
"$SHADOX" fs op-journal "$run_id" --workspace /tmp/shadox-demos/agent-fs-workspace
```
