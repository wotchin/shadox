#![cfg(target_os = "linux")]

use serde_json::Value;
use shadox::WorkspaceStore;
use shadox::config::{
    LimitsSpec, ObserveSpec, ProcessSpec, SandboxProfile, SandboxSpec, SeccompProfile,
    SecuritySpec, VersionedWorkspaceSpec,
};
use shadox::report::FailureKind;
use shadox::runner::Runner;
use std::io::BufReader;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::tempdir;

mod support;

use support::mcp::{call_mcp_tool, close_mcp, initialize_mcp, read_json_line, spawn_mcp};

#[test]
fn trace_stdout_is_jsonl_only() {
    let dir = tempdir().unwrap();
    let summary = dir.path().join("summary.json");
    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "run",
            "--profile",
            "permissive-observe",
            "--no-landlock",
            "--seccomp-profile",
            "off",
            "--trace",
            "-",
            "--summary",
            summary.to_str().unwrap(),
            "--",
            "/bin/echo",
            "hello",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.trim().is_empty());
    let mut saw_summary = false;
    for line in stdout.lines() {
        let value: Value = serde_json::from_str(line).expect("stdout line should be JSON");
        assert!(value["kind"].is_string(), "missing event kind in {value}");
        saw_summary |= value["kind"] == "run.summary";
    }
    assert!(saw_summary, "trace stream should include run.summary");
}

#[test]
fn timeout_kills_detached_descendant() {
    let dir = tempdir().unwrap();
    let pidfile = dir.path().join("detached.pid");
    let trace = dir.path().join("trace.jsonl");
    let summary = dir.path().join("summary.json");

    let spec = SandboxSpec {
        profile: SandboxProfile::PermissiveObserve,
        security: SecuritySpec {
            landlock: false,
            seccomp_profile: SeccompProfile::Off,
            ..SecuritySpec::default()
        },
        limits: LimitsSpec {
            timeout_ms: Some(500),
            ..LimitsSpec::default()
        },
        observe: ObserveSpec {
            trace: Some(trace.to_string_lossy().to_string()),
            summary: Some(summary),
            ..ObserveSpec::default()
        },
        process: ProcessSpec {
            cmd: Some("/bin/sh".into()),
            args: vec![
                "-c".to_string(),
                concat!(
                    "setsid sh -c 'echo $$ > \"$1\"; sleep 30' child \"$1\" & ",
                    "while [ ! -s \"$1\" ]; do sleep 0.01; done; ",
                    "sleep 30"
                )
                .to_string(),
                "outer".to_string(),
                pidfile.to_string_lossy().to_string(),
            ],
            ..ProcessSpec::default()
        },
        ..SandboxSpec::default()
    };

    let report = Runner::run(spec).unwrap();
    assert!(report.timed_out);

    let detached_pid: u32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_process_exits(detached_pid);
}

#[test]
fn versioned_workspace_commits_successful_run() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("a.txt"), "one").unwrap();

    let report = Runner::run(versioned_workspace_spec(
        &workspace,
        dir.path(),
        "printf two > \"$1/a.txt\"",
        true,
        false,
    ))
    .unwrap();

    let fs = report.fs.expect("versioned workspace report");
    assert_eq!(report.failure.kind, FailureKind::Success);
    assert_eq!(
        std::fs::read_to_string(workspace.join("a.txt")).unwrap(),
        "two"
    );
    assert!(fs.committed);
    assert!(!fs.rolled_back);
    assert_eq!(fs.changed_files, 1);
    assert!(fs.journal_path.is_file());
    assert!(
        fs.journal_path
            .to_string_lossy()
            .contains(".shadox/fs/journals/compacted/"),
        "expected committed run journal to be compacted: {:?}",
        fs.journal_path
    );

    let store = WorkspaceStore::open(&workspace).unwrap();
    assert_eq!(store.head().unwrap(), Some(fs.checkpoint_after));
}

#[test]
fn versioned_workspace_rolls_back_failed_run() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("a.txt"), "one").unwrap();

    let report = Runner::run(versioned_workspace_spec(
        &workspace,
        dir.path(),
        "printf bad > \"$1/a.txt\"; exit 7",
        false,
        true,
    ))
    .unwrap();

    let fs = report.fs.expect("versioned workspace report");
    assert_eq!(report.exit_code, Some(7));
    assert_eq!(report.failure.kind, FailureKind::ExitNonZero);
    assert_eq!(
        std::fs::read_to_string(workspace.join("a.txt")).unwrap(),
        "one"
    );
    assert!(!fs.committed);
    assert!(fs.rolled_back);
    let rollback = fs.rollback.as_ref().unwrap();
    assert_eq!(rollback.checkpoint_id, fs.checkpoint_before);
    assert_eq!(fs.changed_files, 1);
    assert!(fs.journal_path.is_file());
    assert!(
        !fs.journal_path
            .to_string_lossy()
            .contains(".shadox/fs/journals/compacted/"),
        "failed run journal should not be compacted: {:?}",
        fs.journal_path
    );
    assert_ne!(fs.checkpoint_before, fs.checkpoint_after);

    let store = WorkspaceStore::open(&workspace).unwrap();
    assert_eq!(
        store.head().unwrap().as_deref(),
        Some(fs.checkpoint_before.as_str())
    );
}

#[test]
fn run_anchors_default_trace_and_summary_under_workspace() {
    // When a versioned workspace is configured but no explicit trace/summary
    // paths are supplied, run evidence must be anchored under that workspace
    // (alongside .shadox/fs) rather than leaking into the current directory.
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("a.txt"), "one").unwrap();

    let mut spec = versioned_workspace_spec(
        &workspace,
        dir.path(),
        "printf two > \"$1/a.txt\"",
        false,
        false,
    );
    spec.observe.trace = None;
    spec.observe.summary = None;

    let report = Runner::run(spec).unwrap();
    let trace = Path::new(&report.trace_path);
    let summary = &report.summary_path;
    assert!(
        trace.is_file(),
        "default trace not written: {}",
        trace.display()
    );
    assert!(
        summary.is_file(),
        "default summary not written: {}",
        summary.display()
    );
    assert!(
        trace.starts_with(&workspace),
        "default trace should live under the workspace, got {}",
        trace.display()
    );
    assert!(
        summary.starts_with(&workspace),
        "default summary should live under the workspace, got {}",
        summary.display()
    );
    assert!(
        report.trace_path.contains(".shadox/runs/"),
        "expected run evidence under .shadox/runs, got {}",
        report.trace_path
    );
}

#[cfg(feature = "fuse")]
#[test]
fn run_with_fuse_captures_operation_journal() -> anyhow::Result<()> {
    if std::env::var_os("SHADOX_RUN_FUSE_MOUNT_TESTS").is_none() {
        eprintln!("skipping opt-in FUSE run test; set SHADOX_RUN_FUSE_MOUNT_TESTS=1");
        return Ok(());
    }
    if !Path::new("/dev/fuse").exists() {
        eprintln!("skipping FUSE run test because /dev/fuse is unavailable");
        return Ok(());
    }

    let dir = tempdir()?;
    let workspace = dir.path().join("workspace");
    std::fs::create_dir(&workspace)?;
    std::fs::write(workspace.join("seed.txt"), "seed")?;

    // The child runs with cwd = the FUSE mountpoint, so a *relative* write goes
    // through FUSE and is journaled. (An absolute path to the backing workspace
    // would bypass the mount and not be captured.)
    let mut spec = versioned_workspace_spec(
        &workspace,
        dir.path(),
        "printf 'hello fuse' > made.txt",
        false,
        false,
    );
    spec.versioned_workspace.fuse_enabled = true;

    let report = Runner::run(spec)?;
    assert_eq!(report.failure.kind, FailureKind::Success);
    // The write landed on the backing workspace through the mountpoint.
    assert_eq!(
        std::fs::read_to_string(workspace.join("made.txt"))?,
        "hello fuse"
    );

    // The FUSE recorder produced an operation journal for this run.
    let store = WorkspaceStore::open(&workspace)?;
    let events = store.list_operation_journal(&report.run_id.to_string())?;
    assert!(
        events.iter().any(|event| match &event.op {
            shadox::WorkspaceOperation::CreateFile { path, .. } => path == "made.txt",
            shadox::WorkspaceOperation::Write { path, .. } => path == "made.txt",
            _ => false,
        }),
        "expected a create/write op for made.txt in the operation journal: {events:?}"
    );
    assert!(
        store.verify()?.ok,
        "workspace should verify after a fuse run"
    );

    // The op-journal is replayable to a separate view (mid-run time travel).
    let view = dir.path().join("view");
    store.replay_operation_journal(&report.run_id.to_string(), None, None, &view, false)?;
    assert_eq!(
        std::fs::read_to_string(view.join("made.txt"))?,
        "hello fuse"
    );

    Ok(())
}

#[test]
fn mcp_stdio_runs_command_and_returns_summary() {
    let dir = tempdir().unwrap();
    let trace = dir.path().join("trace.jsonl");
    let summary = dir.path().join("summary.json");

    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(
        &mut stdin,
        2,
        "shadox.run",
        serde_json::json!({
            "profile": "permissive-observe",
            "no_landlock": true,
            "seccomp_profile": "off",
            "trace": trace.to_string_lossy(),
            "summary": summary.to_string_lossy(),
            "command": ["/bin/echo", "hello"]
        }),
    );

    let called = read_json_line(&mut reader);
    let report = &called["result"]["structuredContent"];
    assert_eq!(called["result"]["isError"], false);
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["failure"]["kind"], "success");
    assert_eq!(report["exit_code"], 0);
    assert_eq!(report["profile"], "permissive-observe");
    assert!(
        report["output"]["stdout_tail"]
            .as_str()
            .unwrap()
            .contains("hello")
    );
    assert!(trace.is_file());
    assert!(summary.is_file());

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_commits_successful_versioned_workspace_run() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("a.txt"), "one").unwrap();

    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(
        &mut stdin,
        2,
        "shadox.run",
        serde_json::json!({
            "profile": "permissive-observe",
            "no_landlock": true,
            "seccomp_profile": "off",
            "versioned_workspace": workspace.to_string_lossy(),
            "commit_on_success": true,
            "command": [
                "/bin/sh",
                "-c",
                "printf two > \"$1/a.txt\"",
                "mcp-versioned-workspace",
                workspace.to_string_lossy()
            ]
        }),
    );

    let called = read_json_line(&mut reader);
    let report = &called["result"]["structuredContent"];
    let checkpoint_after = report["fs"]["checkpoint_after"].as_str().unwrap();
    assert_eq!(called["result"]["isError"], false);
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["failure"]["kind"], "success");
    assert_eq!(report["exit_code"], 0);
    assert_eq!(report["fs"]["committed"], true);
    assert_eq!(report["fs"]["rolled_back"], false);
    assert_eq!(report["fs"]["changed_files"], 1);
    let journal_path = report["fs"]["journal_path"].as_str().unwrap();
    assert!(
        journal_path.contains(".shadox/fs/journals/compacted/"),
        "expected committed run journal to be compacted: {journal_path}"
    );
    assert!(Path::new(journal_path).is_file());
    assert_eq!(
        std::fs::read_to_string(workspace.join("a.txt")).unwrap(),
        "two"
    );

    let store = WorkspaceStore::open(&workspace).unwrap();
    assert_eq!(store.head().unwrap().as_deref(), Some(checkpoint_after));

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_rolls_back_failed_versioned_workspace_run() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("a.txt"), "one").unwrap();

    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(
        &mut stdin,
        2,
        "shadox.run",
        serde_json::json!({
            "profile": "permissive-observe",
            "no_landlock": true,
            "seccomp_profile": "off",
            "versioned_workspace": workspace.to_string_lossy(),
            "rollback_on_failure": true,
            "command": [
                "/bin/sh",
                "-c",
                "printf bad > \"$1/a.txt\"; exit 7",
                "mcp-versioned-workspace",
                workspace.to_string_lossy()
            ]
        }),
    );

    let called = read_json_line(&mut reader);
    let report = &called["result"]["structuredContent"];
    assert_eq!(called["result"]["isError"], false);
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["exit_code"], 7);
    assert_eq!(report["failure"]["kind"], "exit_non_zero");
    assert_eq!(report["fs"]["committed"], false);
    assert_eq!(report["fs"]["rolled_back"], true);
    assert_eq!(report["fs"]["changed_files"], 1);
    let fs = &report["fs"];
    let checkpoint_before = fs["checkpoint_before"].as_str().unwrap();
    let checkpoint_after = fs["checkpoint_after"].as_str().unwrap();
    assert_ne!(checkpoint_before, checkpoint_after);
    let journal_path = fs["journal_path"].as_str().unwrap();
    assert!(
        journal_path.contains(".shadox/fs/journals/"),
        "expected failed run journal to remain queryable: {journal_path}"
    );
    assert!(
        !journal_path.contains(".shadox/fs/journals/compacted/"),
        "failed run journal should not be compacted: {journal_path}"
    );
    assert!(Path::new(journal_path).is_file());
    let rollback = &fs["rollback"];
    assert_eq!(rollback["checkpoint_id"], checkpoint_before);
    assert_eq!(rollback["restored_files"], 1);
    assert_eq!(rollback["removed_paths"], 0);
    assert_eq!(
        std::fs::read_to_string(workspace.join("a.txt")).unwrap(),
        "one"
    );

    let store = WorkspaceStore::open(&workspace).unwrap();
    assert_eq!(store.head().unwrap().as_deref(), Some(checkpoint_before));

    close_mcp(child, stdin);
}

fn versioned_workspace_spec(
    workspace: &Path,
    output_dir: &Path,
    shell_script: &str,
    commit_on_success: bool,
    rollback_on_failure: bool,
) -> SandboxSpec {
    SandboxSpec {
        profile: SandboxProfile::PermissiveObserve,
        security: SecuritySpec {
            landlock: false,
            seccomp_profile: SeccompProfile::Off,
            ..SecuritySpec::default()
        },
        observe: ObserveSpec {
            trace: Some(output_dir.join("trace.jsonl").to_string_lossy().to_string()),
            summary: Some(output_dir.join("summary.json")),
            ..ObserveSpec::default()
        },
        process: ProcessSpec {
            cmd: Some("/bin/sh".into()),
            args: vec![
                "-c".to_string(),
                shell_script.to_string(),
                "versioned-workspace-test".to_string(),
                workspace.to_string_lossy().to_string(),
            ],
            ..ProcessSpec::default()
        },
        versioned_workspace: VersionedWorkspaceSpec {
            workspace: Some(workspace.to_path_buf()),
            rollback_on_failure,
            commit_on_success,
            fuse_enabled: false,
        },
        ..SandboxSpec::default()
    }
}

fn assert_process_exits(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if !process_is_alive(pid) {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("process {pid} was still alive after timeout cleanup");
}

fn process_is_alive(pid: u32) -> bool {
    let stat_path = format!("/proc/{pid}/stat");
    let Ok(stat) = std::fs::read_to_string(Path::new(&stat_path)) else {
        return false;
    };
    let Some(end) = stat.rfind(')') else {
        return true;
    };
    let state = stat[end + 1..].split_whitespace().next();
    state != Some("Z")
}
