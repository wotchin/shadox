use anyhow::Context;
use clap::{Args, Parser, Subcommand, ValueEnum};
use shadox::{
    AgentFsControlKnobs, AgentFsControlProfile, FsSpec, LimitsSpec, ObserveSpec, ProcessSpec,
    Runner, SandboxProfile, SandboxSpec, SeccompProfile, WorkspaceStore, agent_fs_control_status,
    clear_agent_fs_control_profile, metadata::SCHEMA_VERSION, read_agent_fs_metrics,
    write_agent_fs_control_profile,
};
use std::path::PathBuf;

mod mcp;

const AGENT_GUIDE_MARKDOWN: &str = include_str!("../docs/agent-contract.md");
const AGENT_GUIDE_SOURCE: &str = "docs/agent-contract.md";
const AGENT_CAPABILITIES_JSON: &str = include_str!("../docs/agent-capabilities.json");
const AGENT_CAPABILITIES_SOURCE: &str = "docs/agent-capabilities.json";

#[derive(Debug, Parser)]
#[command(name = "shadox")]
#[command(about = "Agent runtime control plane for observable, reversible command execution")]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Command {
    /// Inspect host support for shadox runtime primitives.
    CheckEnv(CheckEnvArgs),
    /// Print the embedded vendor-neutral agent operating guide.
    AgentGuide(AgentGuideArgs),
    /// Print machine-readable runtime capabilities for agents.
    Capabilities(CapabilitiesArgs),
    /// Run one command with runtime guardrails, tracing, and optional workspace recovery.
    Run(RunArgs),
    /// Show the effective policy without running the command.
    Explain(ExplainArgs),
    /// Manage versioned workspace checkpoints, journals, replay, and rollback.
    Fs(FsArgs),
    /// Serve shadox tools over MCP stdio.
    Mcp(McpArgs),
}

#[derive(Debug, Args)]
struct CheckEnvArgs {
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct AgentGuideArgs {
    /// Output format for the embedded guide.
    #[arg(long, value_enum, default_value = "markdown")]
    format: GuideFormat,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum GuideFormat {
    Markdown,
    Json,
}

#[derive(Debug, Args)]
struct CapabilitiesArgs {
    /// Output format for the embedded capabilities document.
    #[arg(long, value_enum, default_value = "json")]
    format: CapabilitiesFormat,
}

#[derive(Debug, Args)]
struct McpArgs {}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CapabilitiesFormat {
    Json,
}

#[derive(Debug, Args)]
struct ExplainArgs {
    #[command(flatten)]
    policy: PolicyArgs,
    #[arg(last = true)]
    command: Vec<String>,
}

#[derive(Debug, Args)]
struct RunArgs {
    #[command(flatten)]
    policy: PolicyArgs,
    #[arg(long)]
    trace: Option<String>,
    #[arg(long)]
    summary: Option<PathBuf>,
    #[arg(long)]
    observe_script: Option<PathBuf>,
    #[arg(long)]
    trace_syscalls: bool,
    #[arg(long)]
    max_trace_output_bytes: Option<u64>,
    #[arg(long)]
    versioned_workspace: Option<PathBuf>,
    #[arg(long)]
    rollback_on_failure: bool,
    #[arg(long)]
    commit_on_success: bool,
    /// Mount a FUSE view of the workspace and run the command against it so each
    /// filesystem operation is captured in the operation journal (requires
    /// --features fuse and --versioned-workspace).
    #[arg(long)]
    fuse: bool,
    #[arg(last = true)]
    command: Vec<String>,
}

#[derive(Debug, Args)]
struct FsArgs {
    #[command(subcommand)]
    command: FsCommand,
}

#[derive(Debug, Subcommand)]
enum FsCommand {
    Init(FsWorkspaceArgs),
    Checkpoint(FsCheckpointArgs),
    Diff(FsDiffArgs),
    Rollback(FsRollbackArgs),
    Commit(FsCommitArgs),
    Log(FsWorkspaceArgs),
    Verify(FsWorkspaceArgs),
    Repair(FsWorkspaceArgs),
    Gc(FsWorkspaceArgs),
    Prune(FsPruneArgs),
    Materialize(FsMaterializeArgs),
    Status(FsWorkspaceArgs),
    Replay(FsReplayArgs),
    Journal(FsJournalArgs),
    OpReplay(FsReplayArgs),
    OpJournal(FsJournalArgs),
    OpRestore(FsRestoreArgs),
    FuseMetrics(FsJournalArgs),
    FuseControl(FsFuseControlArgs),
    Mount(FsMountArgs),
}

#[derive(Debug, Args)]
struct FsWorkspaceArgs {
    #[arg(default_value = ".")]
    workspace: PathBuf,
}

#[derive(Debug, Args)]
struct FsCheckpointArgs {
    #[arg(default_value = ".")]
    workspace: PathBuf,
    #[arg(long)]
    message: Option<String>,
    #[arg(long)]
    source_run_id: Option<uuid::Uuid>,
}

#[derive(Debug, Args)]
struct FsDiffArgs {
    from: String,
    to: String,
    #[arg(long, default_value = ".")]
    workspace: PathBuf,
}

#[derive(Debug, Args)]
struct FsRollbackArgs {
    checkpoint: String,
    #[arg(long, default_value = ".")]
    workspace: PathBuf,
}

#[derive(Debug, Args)]
struct FsCommitArgs {
    checkpoint: String,
    #[arg(long, default_value = ".")]
    workspace: PathBuf,
}

#[derive(Debug, Args)]
struct FsPruneArgs {
    #[arg(long, default_value = ".")]
    workspace: PathBuf,
    #[arg(long)]
    keep_last: usize,
}

#[derive(Debug, Args)]
struct FsMaterializeArgs {
    checkpoint: String,
    destination: PathBuf,
    #[arg(long, default_value = ".")]
    workspace: PathBuf,
    #[arg(long)]
    force: bool,
}

#[derive(Debug, Args)]
struct FsReplayArgs {
    run_id: String,
    destination: PathBuf,
    #[arg(long, default_value = ".")]
    workspace: PathBuf,
    #[arg(long)]
    until_seq: Option<usize>,
    #[arg(long)]
    until_ts: Option<u128>,
    #[arg(long)]
    force: bool,
}

#[derive(Debug, Args)]
struct FsJournalArgs {
    run_id: String,
    #[arg(long, default_value = ".")]
    workspace: PathBuf,
}

#[derive(Debug, Args)]
struct FsRestoreArgs {
    run_id: String,
    #[arg(long, default_value = ".")]
    workspace: PathBuf,
    #[arg(long)]
    until_seq: Option<usize>,
    #[arg(long)]
    until_ts: Option<u128>,
}

#[derive(Debug, Args)]
struct FsFuseControlArgs {
    run_id: String,
    #[arg(long, default_value = ".")]
    workspace: PathBuf,
    #[arg(long)]
    clear: bool,
    #[arg(long)]
    op: Option<String>,
    #[arg(long)]
    path_contains: Option<String>,
    #[arg(long)]
    max_iops: Option<u64>,
    #[arg(long)]
    read_bytes_per_second: Option<u64>,
    #[arg(long)]
    write_bytes_per_second: Option<u64>,
    #[arg(long)]
    delay_ms: Option<u64>,
    #[arg(long)]
    error: Option<String>,
    #[arg(long)]
    error_errno: Option<i32>,
    #[arg(long)]
    freeze: bool,
    #[arg(long)]
    freeze_timeout_ms: Option<u64>,
}

#[derive(Debug, Args)]
struct FsMountArgs {
    backing: PathBuf,
    mountpoint: PathBuf,
    #[arg(long, default_value = ".")]
    workspace: PathBuf,
    #[arg(long)]
    run_id: Option<uuid::Uuid>,
    #[arg(long)]
    commit_on_unmount: bool,
}

#[derive(Debug, Args)]
struct PolicyArgs {
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long)]
    profile: Option<SandboxProfile>,
    #[arg(long)]
    timeout_ms: Option<u64>,
    #[arg(long = "allow-read")]
    allow_read: Vec<PathBuf>,
    #[arg(long = "allow-write")]
    allow_write: Vec<PathBuf>,
    #[arg(long)]
    allow_degraded: bool,
    #[arg(long)]
    no_landlock: bool,
    #[arg(long)]
    seccomp_profile: Option<SeccompProfile>,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::CheckEnv(args) => {
            let report = Runner::check_env();
            if args.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("platform: {}", report.platform);
                println!("supported: {}", report.supported);
                for (key, value) in report.details {
                    println!("{key}: {value}");
                }
            }
        }
        Command::AgentGuide(args) => print_agent_guide(args)?,
        Command::Capabilities(args) => print_capabilities(args)?,
        Command::Run(args) => {
            let spec = build_spec(args)?;
            let report = Runner::run(spec)?;
            if report.trace_path == "-" {
                eprintln!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
        }
        Command::Explain(args) => {
            let spec = build_explain_spec(args)?;
            println!("{}", serde_json::to_string_pretty(&Runner::explain(&spec))?);
        }
        Command::Fs(args) => run_fs_command(args)?,
        Command::Mcp(_args) => mcp::run_stdio(mcp::McpServerConfig {
            protocol_version: "2025-11-25",
            server_version: env!("CARGO_PKG_VERSION"),
            agent_guide_markdown: AGENT_GUIDE_MARKDOWN,
            agent_guide_source: AGENT_GUIDE_SOURCE,
            capabilities_json: AGENT_CAPABILITIES_JSON,
            capabilities_source: AGENT_CAPABILITIES_SOURCE,
        })?,
    }
    Ok(())
}

fn print_agent_guide(args: AgentGuideArgs) -> anyhow::Result<()> {
    match args.format {
        GuideFormat::Markdown => print_embedded_text(AGENT_GUIDE_MARKDOWN),
        GuideFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "schema_version": SCHEMA_VERSION,
                    "kind": "shadox.agent_guide",
                    "source": AGENT_GUIDE_SOURCE,
                    "format": "markdown",
                    "content": AGENT_GUIDE_MARKDOWN,
                }))?
            );
        }
    }
    Ok(())
}

fn print_capabilities(args: CapabilitiesArgs) -> anyhow::Result<()> {
    match args.format {
        CapabilitiesFormat::Json => {
            let capabilities: serde_json::Value = serde_json::from_str(AGENT_CAPABILITIES_JSON)
                .with_context(|| {
                    format!("invalid embedded capabilities document {AGENT_CAPABILITIES_SOURCE}")
                })?;
            println!("{}", serde_json::to_string_pretty(&capabilities)?);
        }
    }
    Ok(())
}

fn print_embedded_text(text: &str) {
    print!("{text}");
    if !text.ends_with('\n') {
        println!();
    }
}

fn build_spec(args: RunArgs) -> anyhow::Result<SandboxSpec> {
    let mut spec = build_base_spec(&args.policy)?;
    apply_policy_overrides(&mut spec, args.policy);

    if !args.command.is_empty() {
        let mut command = args.command.into_iter();
        spec.process.cmd = command.next().map(PathBuf::from);
        spec.process.args = command.collect();
    }

    if let Some(trace) = args.trace {
        spec.observe.trace = Some(trace);
    }
    if let Some(summary) = args.summary {
        spec.observe.summary = Some(summary);
    }
    if args.trace_syscalls {
        spec.observe.trace_syscalls = true;
    }
    if let Some(max_trace_output_bytes) = args.max_trace_output_bytes {
        spec.observe.max_trace_output_bytes = Some(max_trace_output_bytes);
    }
    if let Some(script) = args.observe_script {
        spec.observe.rhai_script = Some(script);
    }
    if let Some(workspace) = args.versioned_workspace {
        spec.versioned_workspace.workspace = Some(workspace);
    }
    if args.rollback_on_failure {
        spec.versioned_workspace.rollback_on_failure = true;
    }
    if args.commit_on_success {
        spec.versioned_workspace.commit_on_success = true;
    }
    if args.fuse {
        spec.versioned_workspace.fuse_enabled = true;
    }

    spec.command_line()?;
    Ok(spec)
}

fn run_fs_command(args: FsArgs) -> anyhow::Result<()> {
    match args.command {
        FsCommand::Init(args) => {
            let store = WorkspaceStore::open(args.workspace)?;
            println!("{}", serde_json::to_string_pretty(&store.init_report()?)?);
        }
        FsCommand::Checkpoint(args) => {
            let store = WorkspaceStore::open(args.workspace)?;
            let report =
                store.create_checkpoint_with_commit_report(args.message, args.source_run_id)?;
            println!("{}", serde_json::to_string_pretty(&report.summary())?);
        }
        FsCommand::Diff(args) => {
            let store = WorkspaceStore::open_read_only(args.workspace)?;
            let diff = store.diff_checkpoints(&args.from, &args.to)?;
            println!("{}", serde_json::to_string_pretty(&diff)?);
        }
        FsCommand::Rollback(args) => {
            let store = WorkspaceStore::open(args.workspace)?;
            let report = store.rollback(&args.checkpoint)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        FsCommand::Commit(args) => {
            let store = WorkspaceStore::open(args.workspace)?;
            let report = store.commit_with_report(&args.checkpoint)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        FsCommand::Log(args) => {
            let store = WorkspaceStore::open_read_only(args.workspace)?;
            let checkpoints = store.list_checkpoints()?;
            println!("{}", serde_json::to_string_pretty(&checkpoints)?);
        }
        FsCommand::Verify(args) => {
            let store = WorkspaceStore::open_read_only(args.workspace)?;
            let report = store.verify()?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        FsCommand::Repair(args) => {
            let store = WorkspaceStore::open(args.workspace)?;
            let report = store.repair()?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        FsCommand::Gc(args) => {
            let store = WorkspaceStore::open(args.workspace)?;
            let report = store.gc()?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        FsCommand::Prune(args) => {
            let store = WorkspaceStore::open(args.workspace)?;
            let report = store.prune_checkpoints(args.keep_last)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        FsCommand::Materialize(args) => {
            let store = WorkspaceStore::open_read_only(args.workspace)?;
            let report = store.materialize(&args.checkpoint, args.destination, args.force)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        FsCommand::Status(args) => {
            let store = WorkspaceStore::open_read_only(args.workspace)?;
            let report = store.status()?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        FsCommand::Replay(args) => {
            let store = WorkspaceStore::open_read_only(args.workspace)?;
            let report = store.replay_journal(
                &args.run_id,
                args.until_seq,
                args.until_ts,
                args.destination,
                args.force,
            )?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        FsCommand::Journal(args) => {
            let store = WorkspaceStore::open_read_only(args.workspace)?;
            let events = store.list_journal(&args.run_id)?;
            println!("{}", serde_json::to_string_pretty(&events)?);
        }
        FsCommand::OpReplay(args) => {
            let store = WorkspaceStore::open_read_only(args.workspace)?;
            let report = store.replay_operation_journal(
                &args.run_id,
                args.until_seq,
                args.until_ts,
                args.destination,
                args.force,
            )?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        FsCommand::OpJournal(args) => {
            let store = WorkspaceStore::open_read_only(args.workspace)?;
            let events = store.list_operation_journal(&args.run_id)?;
            println!("{}", serde_json::to_string_pretty(&events)?);
        }
        FsCommand::OpRestore(args) => {
            let store = WorkspaceStore::open(args.workspace)?;
            let report =
                store.restore_operation_journal(&args.run_id, args.until_seq, args.until_ts)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        FsCommand::FuseMetrics(args) => {
            let report = read_agent_fs_metrics(args.workspace, &args.run_id)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        FsCommand::FuseControl(args) => {
            let report = run_fs_fuse_control_command(args)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        FsCommand::Mount(args) => run_fs_mount_command(args)?,
    }
    Ok(())
}

fn run_fs_fuse_control_command(
    args: FsFuseControlArgs,
) -> anyhow::Result<shadox::AgentFsControlReport> {
    if args.clear {
        return clear_agent_fs_control_profile(args.workspace, args.run_id);
    }
    let error_errno = parse_agent_fs_errno(args.error.as_deref(), args.error_errno)?;
    let knobs = AgentFsControlKnobs {
        op: args.op,
        path_contains: args.path_contains,
        max_iops: args.max_iops,
        read_bytes_per_second: args.read_bytes_per_second,
        write_bytes_per_second: args.write_bytes_per_second,
        delay_ms: args.delay_ms,
        error_errno,
        freeze: args.freeze,
        freeze_timeout_ms: args.freeze_timeout_ms,
    };
    if !knobs.has_effect() {
        return agent_fs_control_status(args.workspace, args.run_id);
    }
    let profile = AgentFsControlProfile::from_knobs(&args.run_id, knobs)?;
    write_agent_fs_control_profile(args.workspace, &profile)
}

fn parse_agent_fs_errno(named: Option<&str>, explicit: Option<i32>) -> anyhow::Result<Option<i32>> {
    match (named, explicit) {
        (None, None) => Ok(None),
        (None, Some(errno)) => Ok(Some(errno)),
        (Some(_), Some(_)) => Err(anyhow::anyhow!(
            "use either --error or --error-errno, not both"
        )),
        (Some(named), None) => Ok(Some(errno_name_to_code(named)?)),
    }
}

fn errno_name_to_code(name: &str) -> anyhow::Result<i32> {
    match name.trim().to_ascii_lowercase().as_str() {
        "eio" => Ok(5),
        "eacces" | "permission" => Ok(13),
        "enospc" | "no-space" => Ok(28),
        "etimedout" | "timeout" => Ok(110),
        "enotconn" | "disconnect" | "disconnected" => Ok(107),
        other => Err(anyhow::anyhow!("unsupported agent fs error: {other}")),
    }
}

#[cfg(all(target_os = "linux", feature = "fuse"))]
fn run_fs_mount_command(args: FsMountArgs) -> anyhow::Result<()> {
    let run_id = args.run_id.unwrap_or_else(uuid::Uuid::new_v4);
    shadox::mount_recording_fuse(shadox::FuseMountSpec {
        backing: args.backing,
        mountpoint: args.mountpoint,
        workspace: args.workspace,
        run_id,
        commit_on_unmount: args.commit_on_unmount,
    })
}

#[cfg(not(all(target_os = "linux", feature = "fuse")))]
fn run_fs_mount_command(_args: FsMountArgs) -> anyhow::Result<()> {
    Err(anyhow::anyhow!(
        "fs mount requires Linux and the optional `fuse` feature"
    ))
}

fn build_explain_spec(args: ExplainArgs) -> anyhow::Result<SandboxSpec> {
    let mut spec = build_base_spec(&args.policy)?;
    apply_policy_overrides(&mut spec, args.policy);

    if !args.command.is_empty() {
        let mut command = args.command.into_iter();
        spec.process.cmd = command.next().map(PathBuf::from);
        spec.process.args = command.collect();
    }
    Ok(spec)
}

fn build_base_spec(args: &PolicyArgs) -> anyhow::Result<SandboxSpec> {
    let spec = if let Some(path) = &args.config {
        SandboxSpec::from_toml_file(path)
            .with_context(|| format!("failed to read config {}", path.display()))?
    } else {
        SandboxSpec::default()
    };
    Ok(spec)
}

fn apply_policy_overrides(spec: &mut SandboxSpec, args: PolicyArgs) {
    if let Some(profile) = args.profile {
        spec.profile = profile;
    }
    if let Some(timeout_ms) = args.timeout_ms {
        spec.limits.timeout_ms = Some(timeout_ms);
    }
    if args.allow_degraded {
        spec.security.allow_degraded = true;
    }
    if args.no_landlock {
        spec.security.landlock = false;
    }
    if let Some(seccomp_profile) = args.seccomp_profile {
        spec.security.seccomp_profile = seccomp_profile;
    }
    spec.fs.read.extend(args.allow_read);
    spec.fs.write.extend(args.allow_write);
}

#[allow(dead_code)]
fn _keep_public_types(_: ProcessSpec, _: LimitsSpec, _: FsSpec, _: ObserveSpec) {}
