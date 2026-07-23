# Agent Contract

`shadox` is an execution partner for agents. The agent remains the planner and calls `shadox` around commands that can change the workspace.

This file is the canonical guide embedded by `shadox agent-guide`. Update this document instead of duplicating agent instructions in CLI strings or vendor-specific skill folders. Machine-readable capability discovery is embedded from `docs/agent-capabilities.json` and exposed by `shadox capabilities --format json`.

For framework-level positioning, see [Ecosystem Positioning](ecosystem-positioning.md).

## Positioning

Treat shadox as an agent runtime control plane. Its core guarantee is observable and reversible command execution: policy explanation, traces, summaries, diagnostics, checkpointing, rollback, replay, and agent-readable recovery state.

The built-in Linux execution path uses native restrictions such as `no_new_privs`, rlimits, Landlock, and seccomp. For adversarial or multi-tenant workloads, run shadox inside the trusted boundary supplied by the caller's environment.

Shadox stays provider-neutral. The stable contract is ordinary command execution plus observability, recovery, and agent-readable state.

## Discovery

Agents should discover shadox through the CLI before using it:

```bash
shadox agent-guide --format markdown
shadox capabilities --format json
shadox check-env --json
```

Use the Markdown guide for operational policy and the JSON capabilities document for tool selection, command construction, and compatibility checks.

## Default Pattern

Use `shadox run` for any command that can create, modify, delete, move, generate, or format workspace files:

```bash
shadox run \
  --profile workspace-write \
  --allow-write . \
  --versioned-workspace . \
  --rollback-on-failure \
  --summary .shadox/last-summary.json \
  --trace .shadox/last-trace.jsonl \
  -- cargo test
```

For trusted commands whose result should become the workspace baseline when they succeed, add `--commit-on-success`.

## Result Fields

After every wrapped command, read `summary.json`:

- `failure.kind`: command outcome such as `success`, `exit_non_zero`, `timeout`, `seccomp_denied`, `landlock_denied`, `oom_like`, `signal`, `compile_error`, `test_failure`, or `panic`. The output-derived kinds (`compile_error`, `test_failure`, `panic`) are heuristic and carry `confidence: "medium"`; confirm against `output.stderr_tail` before acting.
- `fs.checkpoint_before`: workspace checkpoint before the command.
- `fs.checkpoint_after`: workspace checkpoint after the command.
- `fs.changed_files`: number of changed file paths.
- `fs.changes`: structured path-level change list.
- `fs.journal_path`: JSONL redo stream for this run.
- `fs.committed`: whether `checkpoint_after` became workspace `HEAD`.
- `fs.rolled_back`: whether shadox restored `checkpoint_before`.

For resource accounting, prefer the per-process fields: `resources.max_rss_kb`, `resources.user_cpu_ms`, `resources.system_cpu_ms`. The `resources.cgroup` block has `scope: "ambient"` — its absolute fields (`memory_current_bytes`, `pids_current`, `cpu_usage_usec`) reflect the *ambient* cgroup shared with the host/container, not usage isolated to this run. The meaningful cgroup signal is `memory_events_delta` (e.g. a non-zero `oom_kill` means something was OOM-killed during the run).

The agent should treat this block as the command transaction record. Do not infer recovery state from stdout text.

## Recovery Rules

When `--rollback-on-failure` is set and the command fails, shadox restores the live workspace to `checkpoint_before`. The agent can still inspect what happened:

```bash
shadox fs journal <run_id> --workspace .
shadox fs replay <run_id> ./replayed-view --workspace . --until-seq 3
shadox fs op-journal <run_id> --workspace .
shadox fs op-replay <run_id> ./operation-view --workspace . --until-seq 3
shadox fs op-replay <run_id> ./as-of-view --workspace . --until-ts 1790000000000
shadox fs op-restore <run_id> --workspace . --until-ts 1790000000000
shadox fs materialize <checkpoint_after> ./failed-result --workspace .
```

When rollback is not enabled, the agent can explicitly recover:

```bash
shadox fs rollback <checkpoint_before> --workspace .
```

When a successful result should be accepted as the new baseline:

```bash
shadox fs commit <checkpoint_after> --workspace .
```

Commit compacts that run's active redo logs into the compacted journal area. The agent should keep using `journal`, `replay`, `op-journal`, and `op-replay`; those commands resolve compacted journals automatically.

If the agent wants to make an explicit checkpoint from a run without using `commit`, use `shadox fs checkpoint . --source-run-id <run_id> --message "merge run"`; this also compacts the run's active redo logs.

## Inspection Rules

Use `status` before starting a risky operation if the workspace may already have uncommitted changes:

```bash
shadox fs status .
```

Use `verify` before relying on old checkpoints for recovery:

```bash
shadox fs verify .
```

Use `materialize` instead of rollback when the agent only needs to compare a historical state:

```bash
shadox fs materialize <checkpoint> ./historical-view --workspace .
```

## Agent FS Observability And Control

To capture an operation journal for a run directly (no separate `fs mount`), pass `--fuse` so the command runs against a FUSE view of the workspace:

```bash
shadox run --versioned-workspace . --rollback-on-failure --fuse -- cargo test
```

The child must use paths relative to the workspace (its working directory is the mountpoint) so its operations are journaled; the resulting operation journal is replayable with `fs op-replay`/`fs op-restore`. Requires `--features fuse` and `--versioned-workspace`.

When the optional FUSE adapter is used, agents can inspect and shape workspace I/O through a sidecar control plane outside the mounted filesystem:

```bash
shadox fs fuse-metrics <run_id> --workspace .
shadox fs fuse-control <run_id> --workspace . --op write --max-iops 20
shadox fs fuse-control <run_id> --workspace . --op write --delay-ms 100
shadox fs fuse-control <run_id> --workspace . --op write --path-contains snapshots --error enospc
shadox fs fuse-control <run_id> --workspace . --op fsync --freeze --freeze-timeout-ms 5000
shadox fs fuse-control <run_id> --workspace . --clear
```

`fuse-metrics` reports operation counts, read/write bytes, latency totals and maxima, current inflight requests, throttling sleep time, injected delay, freeze wait time, and injected errors.

`fuse-control` can set a scoped profile for one run. The profile can filter by operation and path substring, then apply IOPS limits, read/write byte-per-second limits, fixed latency, common errno injection, or bounded freeze waits. The control file lives under the workspace metadata directory, not inside the FUSE mount, so an agent can clear a freeze even when target code is blocked on filesystem I/O.

Use these controls to test coding tools under slow, failing, or hung workspace I/O. Do not treat them as a general-purpose QoS system or a hardened isolation mechanism.

## Workspace Levels

The default workspace mode journals command-boundary diffs. It can recover to `checkpoint_before`, `checkpoint_after`, or a replay prefix of the path-level journal.

The optional FUSE-backed agent FS records operation-level events, including write offsets and content-addressed payload objects. Build with `--features fuse` and run commands through `shadox fs mount <backing> <mountpoint> --workspace <backing>`. The recovery workflow remains `op-journal`, `op-replay`, and `op-restore`; the I/O dashboard and knobs are exposed through `fuse-metrics` and `fuse-control`.
