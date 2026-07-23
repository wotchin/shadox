# Versioned Workspace Design

Shadox turns agent-executed commands into recoverable workspace transactions. The agent remains the planner; shadox owns the command record, filesystem evidence, and recovery mechanics.

## Transaction Model

`shadox run --versioned-workspace <path>` creates a command-boundary transaction:

1. Create a checkpoint before the command.
2. Execute the command with trace capture and diagnostics.
3. Create a checkpoint after the command.
4. Diff the two checkpoints.
5. Write a redo journal for the run.
6. Roll back or commit according to the requested policy.

Rollback is reconstruction-based: shadox materializes a checkpoint instead of asking the agent to generate an inverse patch.

## Storage Layout

```text
.shadox/fs/
  lock
  objects/
    <sha256>
  checkpoints/
    ckpt_<uuid>.json
  journals/
    <run_id>.jsonl
    compacted/
      <run_id>.jsonl
  operation-journals/
    <run_id>.jsonl
    compacted/
      <run_id>.jsonl
  fuse-control/
    <run_id>.json
  fuse-metrics/
    <run_id>.json
  refs/
    head
  restores/
```

File payloads are stored as content-addressed objects keyed by SHA-256. Checkpoint manifests reference those objects and preserve relative path metadata needed for restore, diff, and replay.

```json
{
  "checkpoint_id": "ckpt_...",
  "parent": "ckpt_...",
  "created_at": 1790000000000,
  "message": "before run ...",
  "source_run_id": "...",
  "entries": {
    "src/main.rs": {
      "type": "file",
      "size": 1234,
      "hash": "...",
      "object": "...",
      "readonly": false
    }
  }
}
```

## Command Surface

```bash
shadox fs init .
shadox fs checkpoint . --message "known good"
shadox fs status .
shadox fs log .
shadox fs diff <from> <to> --workspace .
shadox fs rollback <checkpoint> --workspace .
shadox fs commit <checkpoint> --workspace .
shadox fs materialize <checkpoint> ./historical-view --workspace .
shadox fs journal <run_id> --workspace .
shadox fs replay <run_id> ./replayed-view --workspace . --until-seq 3
shadox fs verify .
shadox fs repair .
shadox fs gc .
shadox fs prune --workspace . --keep-last 20
```

`materialize` and `replay` write into a separate destination directory, giving agents a safe inspection view without mutating the live workspace. `rollback` changes the live workspace.

## Journal Compaction And Integrity

Run journals stay readable after commit. When a checkpoint is committed with a `source_run_id`, active journals move into the compacted area and the read/replay commands resolve them automatically.

`verify` checks checkpoint metadata, refs, journal integrity, and object hashes. `repair` handles recoverable metadata and journal problems, then runs garbage collection. `gc` removes unreferenced objects and stale shadox temporary files. `prune` keeps a retention window of checkpoints, rewrites retained parent links, and reclaims objects through GC.

Rollback restores file content with per-file atomic writes (temp + fsync + rename), so no individual file is ever left torn. Because the workspace metadata store lives inside the workspace root, a full directory swap is not possible; rollback instead records an interrupt marker before mutating the live tree and clears it once the head ref advances. If a rollback is interrupted, `verify` reports it via a non-empty `interrupted_rollback` field — re-running `rollback` is idempotent and completes the recovery.

## Operation Journals

The optional operation layer records lower-level filesystem events:

```text
create_file
create_dir
write { path, offset, object, len }
truncate
delete_path
rename_path
chmod
fsync
```

Operation journals are stored under `.shadox/fs/operation-journals/<run_id>.jsonl`. Write payloads use the same content-addressed object store as checkpoints.

```bash
shadox fs op-journal <run_id> --workspace .
shadox fs op-replay <run_id> ./operation-view --workspace . --until-seq 3
shadox fs op-restore <run_id> --workspace . --until-ts 1790000000000
```

`op-replay` creates an inspection view. `op-restore` applies a replay prefix back to the live workspace.

## Agent FS

With the `fuse` feature enabled, shadox can mount a backing directory through a FUSE passthrough adapter:

```bash
cargo run --features fuse -- fs mount ./workspace ./mnt --workspace ./workspace --run-id <run_id>
```

The adapter forwards core file operations to the backing directory and records operation-level redo events. It also exposes two sidecar planes outside the mounted filesystem:

```bash
shadox fs fuse-metrics <run_id> --workspace ./workspace
shadox fs fuse-control <run_id> --workspace ./workspace --op write --max-iops 20
shadox fs fuse-control <run_id> --workspace ./workspace --op write --delay-ms 100
shadox fs fuse-control <run_id> --workspace ./workspace --op write --path-contains snapshots --error enospc
shadox fs fuse-control <run_id> --workspace ./workspace --clear
```

`fuse-metrics` reports operation counts, bytes, latency, inflight requests, throttle sleep, injected delay, freeze wait, and injected errors. `fuse-control` lets agents scope IOPS limits, byte-rate limits, latency, errno injection, and bounded freeze waits by operation and path substring.

The control plane lives in `.shadox/fs/fuse-control/`, so an agent can clear a profile even when target code is blocked on mounted workspace I/O.

## Agent Contract

Every command transaction is intended for machine consumption. Agents should rely on `summary.json`, `trace.jsonl`, `agent-guide`, and `capabilities` rather than parsing human-oriented terminal output.

For agent-facing usage, see [Agent Contract](agent-contract.md).
