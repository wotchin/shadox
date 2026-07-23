#![cfg(all(target_os = "linux", feature = "fuse"))]

use serde_json::Value;
use shadox::{WorkspaceOperation, WorkspaceStore};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::tempdir;
use uuid::Uuid;

#[test]
fn fuse_mount_records_create_write_and_commit_on_unmount() -> anyhow::Result<()> {
    if std::env::var_os("SHADOX_RUN_FUSE_MOUNT_TESTS").is_none() {
        eprintln!("skipping opt-in FUSE mount test; set SHADOX_RUN_FUSE_MOUNT_TESTS=1");
        return Ok(());
    }
    if !Path::new("/dev/fuse").exists() {
        eprintln!("skipping FUSE mount test because /dev/fuse is unavailable");
        return Ok(());
    }

    let dir = tempdir()?;
    let backing = dir.path().join("backing");
    let mountpoint = dir.path().join("mnt");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir(&backing)?;
    std::fs::create_dir(&mountpoint)?;
    std::fs::create_dir(&workspace)?;

    let run_id = Uuid::new_v4();
    let mut child = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "mount",
            backing.to_str().unwrap(),
            mountpoint.to_str().unwrap(),
            "--workspace",
            workspace.to_str().unwrap(),
            "--run-id",
            &run_id.to_string(),
            "--commit-on-unmount",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;

    wait_for_mount(&mut child, &mountpoint, Duration::from_secs(5))?;
    let control = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "fuse-control",
            &run_id.to_string(),
            "--workspace",
            workspace.to_str().unwrap(),
            "--op",
            "write",
            "--path-contains",
            "blocked",
            "--error",
            "enospc",
        ])
        .output()?;
    assert!(
        control.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&control.stderr)
    );
    let blocked_error = std::fs::write(mountpoint.join("blocked.txt"), "blocked").unwrap_err();
    assert_eq!(blocked_error.raw_os_error(), Some(libc::ENOSPC));
    let clear = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "fuse-control",
            &run_id.to_string(),
            "--workspace",
            workspace.to_str().unwrap(),
            "--clear",
        ])
        .output()?;
    assert!(
        clear.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&clear.stderr)
    );
    std::fs::write(mountpoint.join("created.txt"), "hello from fuse")?;
    std::fs::create_dir(mountpoint.join("dir"))?;
    std::fs::write(mountpoint.join("dir/nested.txt"), "nested")?;
    let hardlink_error =
        std::fs::hard_link(mountpoint.join("created.txt"), mountpoint.join("hard.txt"))
            .unwrap_err();
    assert_eq!(hardlink_error.raw_os_error(), Some(libc::EOPNOTSUPP));
    let symlink_error =
        std::os::unix::fs::symlink("created.txt", mountpoint.join("link.txt")).unwrap_err();
    assert_eq!(symlink_error.raw_os_error(), Some(libc::EOPNOTSUPP));
    unmount(&mountpoint)?;
    wait_for_child_success(&mut child, Duration::from_secs(5))?;

    assert_eq!(
        std::fs::read_to_string(backing.join("created.txt"))?,
        "hello from fuse"
    );
    assert_eq!(
        std::fs::read_to_string(backing.join("dir/nested.txt"))?,
        "nested"
    );
    let store = WorkspaceStore::open_read_only(&workspace)?;
    assert!(store.verify()?.ok);
    let events = store.list_operation_journal(&run_id.to_string())?;
    assert!(events.iter().any(|event| event.seq == 1));
    assert!(events.iter().any(|event| matches!(
        &event.op,
        WorkspaceOperation::CreateFile { path, .. } if path == "created.txt"
    )));
    let metrics_output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "fuse-metrics",
            &run_id.to_string(),
            "--workspace",
            workspace.to_str().unwrap(),
        ])
        .output()?;
    assert!(
        metrics_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&metrics_output.stderr)
    );
    let metrics: Value = serde_json::from_slice(&metrics_output.stdout)?;
    assert!(metrics["total"]["ops"].as_u64().unwrap() > 0);
    assert!(metrics["total"]["injected_errors"].as_u64().unwrap() >= 1);
    assert!(metrics["by_op"]["write"]["errors"].as_u64().unwrap() >= 1);

    Ok(())
}

fn wait_for_mount(child: &mut Child, mountpoint: &Path, timeout: Duration) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            anyhow::bail!("FUSE mount process exited before mounting: {status}");
        }
        if mount_is_active(mountpoint)? {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(50));
    }
    anyhow::bail!(
        "timed out waiting for FUSE mount at {}",
        mountpoint.display()
    )
}

fn mount_is_active(mountpoint: &Path) -> anyhow::Result<bool> {
    let mountpoint = std::fs::canonicalize(mountpoint)?;
    let target = mountpoint.to_string_lossy();
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo")?;
    Ok(mountinfo
        .lines()
        .filter_map(|line| line.split_whitespace().nth(4))
        .any(|entry| entry == target))
}

fn unmount(mountpoint: &Path) -> anyhow::Result<()> {
    for program in ["fusermount3", "fusermount"] {
        if Command::new(program)
            .args(["-u", mountpoint.to_str().unwrap()])
            .status()
            .is_ok_and(|status| status.success())
        {
            return Ok(());
        }
    }
    let status = Command::new("umount").arg(mountpoint).status()?;
    if status.success() {
        Ok(())
    } else {
        anyhow::bail!("failed to unmount {}", mountpoint.display())
    }
}

fn wait_for_child_success(child: &mut Child, timeout: Duration) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            if status.success() {
                return Ok(());
            }
            anyhow::bail!("FUSE mount process failed: {status}");
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    anyhow::bail!("FUSE mount process did not exit after unmount")
}

#[test]
fn workspace_lock_excludes_other_processes() -> anyhow::Result<()> {
    // The workspace lock is shared within a process but must still exclude other
    // processes. A `shadox fs mount` child holds the flock for the mount
    // duration; this process must be blocked from a mutable open until it exits.
    if std::env::var_os("SHADOX_RUN_FUSE_MOUNT_TESTS").is_none() {
        eprintln!("skipping opt-in FUSE mount test; set SHADOX_RUN_FUSE_MOUNT_TESTS=1");
        return Ok(());
    }
    if !Path::new("/dev/fuse").exists() {
        eprintln!("skipping FUSE mount test because /dev/fuse is unavailable");
        return Ok(());
    }

    let dir = tempdir()?;
    let backing = dir.path().join("backing");
    let mountpoint = dir.path().join("mnt");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir(&backing)?;
    std::fs::create_dir(&mountpoint)?;
    std::fs::create_dir(&workspace)?;

    let run_id = Uuid::new_v4();
    let mut child = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "mount",
            backing.to_str().unwrap(),
            mountpoint.to_str().unwrap(),
            "--workspace",
            workspace.to_str().unwrap(),
            "--run-id",
            &run_id.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    wait_for_mount(&mut child, &mountpoint, Duration::from_secs(5))?;

    let blocked = match WorkspaceStore::open(&workspace) {
        Ok(_) => {
            panic!("mutable open unexpectedly succeeded while another process holds the lock")
        }
        Err(err) => err,
    };
    assert!(
        blocked.to_string().contains("workspace is already locked"),
        "expected cross-process lock conflict, got: {blocked}"
    );
    // Read-only access stays available while another process holds the lock.
    let _ = WorkspaceStore::open_read_only(&workspace)?;

    unmount(&mountpoint)?;
    wait_for_child_success(&mut child, Duration::from_secs(5))?;

    // Once the holder exits, a mutable open succeeds again.
    let _ = WorkspaceStore::open(&workspace)?;
    Ok(())
}
