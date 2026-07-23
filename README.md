<p align="center">
  <img src="docs/assets/logo.svg" alt="shadox" width="760">
</p>

<p align="center">
  <a href="https://github.com/wotchin/shadox/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/wotchin/shadox/actions/workflows/ci.yml/badge.svg"></a>
  <img alt="Rust" src="https://img.shields.io/badge/Rust-2024-DEA584?logo=rust&logoColor=white">
  <img alt="License" src="https://img.shields.io/badge/license-Apache--2.0-blue">
  <img alt="Runtime" src="https://img.shields.io/badge/agent-runtime%20control%20plane-20C997">
  <img alt="Workspace" src="https://img.shields.io/badge/workspace-trace%20%2B%20recovery-5BA8FF">
</p>

<p align="center">
  <strong>The command transaction layer for coding agents.</strong>
</p>

`shadox` wraps agent-executed shell commands with trace, diagnostics, workspace checkpoints, rollback, replay, and optional FUSE-backed I/O controls. It lets an agent run code-changing commands with an explicit transaction record instead of guessing what happened from stdout.

<p align="center">
  <img src="docs/assets/architecture.svg" alt="shadox architecture" width="1000">
</p>

## Why Shadox

Coding agents do more than call APIs. They edit files, run tests, format code, generate assets, update snapshots, and sometimes leave a workspace half-changed after failure.

Shadox gives those commands a stable runtime contract:

- **Observe** each run with JSONL trace events and a final JSON summary.
- **Recover** workspace state with checkpoint, diff, rollback, replay, materialize, and commit.
- **Control** FUSE-backed agent workspace I/O with metrics, throttling, latency, errno injection, and bounded freeze tests.
- **Integrate** through a provider-neutral CLI or MCP tools.

## Install

Shadox is currently distributed as a Rust project. Build the CLI from source:

```bash
git clone https://github.com/wotchin/shadox.git
cd shadox
cargo build --release --locked
install -Dm755 target/release/shadox ~/.local/bin/shadox
```

Enable the optional FUSE-backed agent FS features when you want operation-level I/O tracing and control:

```bash
cargo build --release --locked --features fuse
```

Recommended runtime target: Linux, WSL, or a Linux CI runner. For stronger isolation, run shadox inside the trusted container, VM, remote runner, or sandbox you already use.

## Quick Start

Wrap a command that may modify the workspace:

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

The agent should read `.shadox/last-summary.json` after the command exits. The summary contains the process result, failure classification, diagnostics, and workspace transaction state.

Useful first commands:

```bash
shadox check-env --json
shadox agent-guide --format markdown
shadox capabilities --format json
shadox explain --profile workspace-write --allow-write . -- cargo test
```

## Common Workflows

Create a recoverable command transaction:

```bash
shadox run --versioned-workspace . --rollback-on-failure -- npm test
```

Inspect and recover workspace state:

```bash
shadox fs status .
shadox fs log .
shadox fs diff <checkpoint_a> <checkpoint_b> --workspace .
shadox fs rollback <checkpoint_id> --workspace .
shadox fs materialize <checkpoint_id> ./historical-view --workspace .
```

Replay a run without mutating the live workspace:

```bash
shadox fs journal <run_id> --workspace .
shadox fs replay <run_id> ./replayed-view --workspace . --until-seq 3
```

Capture an operation journal for a run directly with `--fuse` (the command runs against a FUSE view of the workspace; build with `--features fuse`):

```bash
shadox run --versioned-workspace . --rollback-on-failure --fuse -- cargo test
shadox fs op-replay <run_id> ./operation-view --workspace . --until-seq 3
```

Use operation-level agent FS tracing and controls:

```bash
cargo run --features fuse -- fs mount ./workspace ./mnt --workspace ./workspace --run-id <run_id>

shadox fs op-journal <run_id> --workspace ./workspace
shadox fs op-replay <run_id> ./operation-view --workspace ./workspace --until-seq 3
shadox fs fuse-metrics <run_id> --workspace ./workspace
shadox fs fuse-control <run_id> --workspace ./workspace --op write --delay-ms 100
shadox fs fuse-control <run_id> --workspace ./workspace --op write --path-contains snapshots --error enospc
shadox fs fuse-control <run_id> --workspace ./workspace --clear
```

## Agent Integration

The CLI is the primary integration surface. Any agent framework that can run a command can use shadox.

| Ecosystem | Recommended use |
| --- | --- |
| Claude Code | Drop-in `PreToolUse` hook that routes mutating Bash commands through `shadox run`. See [`examples/integrations/claude-code/`](examples/integrations/claude-code/CLAUDE.md). |
| LangGraph | Wrap `shadox run` in a tool node and store `summary.json` in graph state. |
| OpenAI Agents SDK | Use the stdio MCP server or a small function tool backed by the CLI. |
| AutoGen | Wrap code execution with `shadox run`. |
| IDE agents | Route risky shell commands through shadox before applying follow-up edits. |
| CI agents | Capture transaction evidence for generated changes, migrations, and tests. |

Start the MCP server:

```bash
shadox mcp
```

Core MCP tools include `shadox.run`, `shadox.explain`, `shadox.fs_status`, `shadox.fs_rollback`, `shadox.fs_replay`, `shadox.fs_fuse_metrics`, and `shadox.fs_fuse_control`.

## Project Docs

- [Agent Contract](docs/agent-contract.md)
- [Versioned Workspace Design](docs/versioned-workspace.md)
- [Ecosystem Positioning](docs/ecosystem-positioning.md)
- [Agent Capabilities JSON](docs/agent-capabilities.json)

## Development

```bash
cargo fmt --all --check
cargo test --all-targets --locked
cargo test --all-targets --features fuse --locked
cargo clippy --all-targets --all-features --locked -- -D warnings
```

Run the opt-in real FUSE mount test on Linux when `/dev/fuse` is available:

```bash
SHADOX_RUN_FUSE_MOUNT_TESTS=1 cargo test --features fuse --test fuse_mount -- --nocapture
```

## License

Apache-2.0
