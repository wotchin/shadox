#![cfg(all(target_os = "linux", feature = "fuse"))]

use crate::agent_fs::{
    AgentFsControlProfile, AgentFsMetricBucket, AgentFsMetricsSnapshot,
    read_agent_fs_control_profile, write_agent_fs_metrics,
};
use crate::versioned_fs::WorkspaceOperationRecorder;
use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo,
    LockOwner, MountOption, OpenFlags, RenameFlags, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyLock, ReplyOpen, ReplyWrite, ReplyXattr, Request,
    TimeOrNow, WriteFlags,
};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const ROOT_INO: INodeNo = INodeNo(1);
const TTL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
pub struct FuseMountSpec {
    pub backing: PathBuf,
    pub mountpoint: PathBuf,
    pub workspace: PathBuf,
    pub run_id: Uuid,
    pub commit_on_unmount: bool,
}

pub fn mount_recording_fuse(spec: FuseMountSpec) -> anyhow::Result<()> {
    let fs = RecordingFuse::new(&spec)?;
    let mut options = Config::default();
    options.mount_options = vec![
        MountOption::FSName("shadox".to_string()),
        MountOption::Subtype("shadox".to_string()),
        MountOption::RW,
        MountOption::DefaultPermissions,
    ];
    fuser::mount2(fs, &spec.mountpoint, &options)?;
    Ok(())
}

/// Mount the recording FUSE filesystem in a background thread and return a
/// handle whose drop unmounts it. Used by `shadox run --fuse` to wrap a child
/// process so its filesystem operations are captured in the operation journal
/// while the snapshot-diff transaction still produces the file-level summary.
pub fn spawn_recording_fuse(spec: FuseMountSpec) -> anyhow::Result<fuser::BackgroundSession> {
    let fs = RecordingFuse::new(&spec)?;
    let mut options = Config::default();
    options.mount_options = vec![
        MountOption::FSName("shadox".to_string()),
        MountOption::Subtype("shadox".to_string()),
        MountOption::RW,
        MountOption::DefaultPermissions,
    ];
    fuser::spawn_mount2(fs, &spec.mountpoint, &options).map_err(|err| {
        anyhow::anyhow!(
            "failed to mount FUSE at {}: {err}",
            spec.mountpoint.display()
        )
    })
}

struct RecordingFuse {
    backing: PathBuf,
    recorder: Arc<Mutex<Option<WorkspaceOperationRecorder>>>,
    commit_on_unmount: bool,
    inodes: Mutex<InodeTable>,
    next_ino: AtomicU64,
    control: FuseControlRuntime,
    metrics: Arc<FuseMetricsState>,
}

impl RecordingFuse {
    fn new(spec: &FuseMountSpec) -> anyhow::Result<Self> {
        let backing = fs::canonicalize(&spec.backing)?;
        fs::create_dir_all(&spec.mountpoint)?;
        let (recorder, _) = WorkspaceOperationRecorder::begin(&spec.workspace, spec.run_id)?;
        let run_id = spec.run_id.to_string();
        let metrics = Arc::new(FuseMetricsState::new(&spec.workspace, &run_id));
        metrics.flush();
        let mut inodes = InodeTable::default();
        inodes.by_ino.insert(ROOT_INO, PathBuf::new());
        inodes.by_path.insert(PathBuf::new(), ROOT_INO);
        Ok(Self {
            backing,
            recorder: Arc::new(Mutex::new(Some(recorder))),
            commit_on_unmount: spec.commit_on_unmount,
            inodes: Mutex::new(inodes),
            next_ino: AtomicU64::new(2),
            control: FuseControlRuntime::new(spec.workspace.clone(), run_id),
            metrics,
        })
    }

    fn path_for_ino(&self, ino: INodeNo) -> anyhow::Result<PathBuf> {
        let inodes = self.inodes.lock().expect("inode table poisoned");
        let relative = inodes
            .by_ino
            .get(&ino)
            .ok_or_else(|| anyhow::anyhow!("unknown inode {ino:?}"))?;
        Ok(self.backing.join(relative))
    }

    fn relative_for_ino(&self, ino: INodeNo) -> anyhow::Result<PathBuf> {
        let inodes = self.inodes.lock().expect("inode table poisoned");
        inodes
            .by_ino
            .get(&ino)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown inode {ino:?}"))
    }

    fn child_relative(&self, parent: INodeNo, name: &OsStr) -> anyhow::Result<PathBuf> {
        ensure_safe_child_name(name)?;
        let mut relative = self.relative_for_ino(parent)?;
        relative.push(name);
        Ok(relative)
    }

    fn child_path(&self, parent: INodeNo, name: &OsStr) -> anyhow::Result<(PathBuf, PathBuf)> {
        let relative = self.child_relative(parent, name)?;
        Ok((self.backing.join(&relative), relative))
    }

    fn remember_path(&self, relative: PathBuf) -> INodeNo {
        let mut inodes = self.inodes.lock().expect("inode table poisoned");
        inodes.remember_path(relative, &self.next_ino)
    }

    fn forget_path(&self, relative: &Path) {
        let mut inodes = self.inodes.lock().expect("inode table poisoned");
        inodes.forget_subtree(relative);
    }

    fn move_path(&self, source: &Path, target: PathBuf) {
        let mut inodes = self.inodes.lock().expect("inode table poisoned");
        inodes.move_subtree(source, &target);
    }

    fn parent_ino_for(&self, relative: &Path) -> INodeNo {
        let mut inodes = self.inodes.lock().expect("inode table poisoned");
        inodes.parent_ino_for(relative, &self.next_ino)
    }

    fn record<F>(&self, op: F) -> anyhow::Result<()>
    where
        F: FnOnce(&WorkspaceOperationRecorder) -> anyhow::Result<()>,
    {
        let recorder = self.recorder.lock().expect("recorder poisoned");
        let Some(recorder) = recorder.as_ref() else {
            return Ok(());
        };
        op(recorder)
    }

    fn run_operation<T, F>(
        &self,
        op: &'static str,
        relative: Option<&Path>,
        read_bytes: u64,
        write_bytes: u64,
        action: F,
    ) -> anyhow::Result<T>
    where
        F: FnOnce() -> anyhow::Result<T>,
    {
        let relative = relative.map(relative_to_string);
        let started = self.metrics.begin();
        let control = self
            .control
            .apply(op, relative.as_deref(), read_bytes, write_bytes);
        let result = if let Some(errno) = control.error_errno {
            Err(std::io::Error::from_raw_os_error(errno).into())
        } else {
            action()
        };
        self.metrics.finish(
            op,
            started,
            FuseMetricFinish {
                ok: result.is_ok(),
                read_bytes,
                write_bytes,
                throttle_sleep_ms: control.throttle_sleep_ms,
                injected_delay_ms: control.injected_delay_ms,
                freeze_wait_ms: control.freeze_wait_ms,
                injected_error: control.injected_error,
            },
        );
        result
    }
}

#[derive(Debug, Default)]
struct FuseControlOutcome {
    throttle_sleep_ms: u128,
    injected_delay_ms: u128,
    freeze_wait_ms: u128,
    injected_error: bool,
    error_errno: Option<i32>,
}

struct FuseControlRuntime {
    workspace: PathBuf,
    run_id: String,
    last_iop: Mutex<Option<Instant>>,
}

impl FuseControlRuntime {
    fn new(workspace: PathBuf, run_id: String) -> Self {
        Self {
            workspace,
            run_id,
            last_iop: Mutex::new(None),
        }
    }

    fn apply(
        &self,
        op: &str,
        path: Option<&str>,
        read_bytes: u64,
        write_bytes: u64,
    ) -> FuseControlOutcome {
        let Some(profile) = self.current_profile() else {
            return FuseControlOutcome::default();
        };
        if !profile.matches(op, path) {
            return FuseControlOutcome::default();
        }

        let mut outcome = FuseControlOutcome::default();
        if let Some(max_iops) = profile.max_iops {
            let slept = self.throttle_iops(max_iops);
            outcome.throttle_sleep_ms += slept.as_millis();
        }
        if let Some(bytes_per_second) = profile.read_bytes_per_second {
            let slept = sleep_for_byte_rate(read_bytes, bytes_per_second);
            outcome.throttle_sleep_ms += slept.as_millis();
        }
        if let Some(bytes_per_second) = profile.write_bytes_per_second {
            let slept = sleep_for_byte_rate(write_bytes, bytes_per_second);
            outcome.throttle_sleep_ms += slept.as_millis();
        }
        if let Some(delay_ms) = profile.delay_ms {
            thread::sleep(Duration::from_millis(delay_ms));
            outcome.injected_delay_ms += u128::from(delay_ms);
        }
        if profile.freeze {
            outcome.freeze_wait_ms += self.wait_for_unfreeze(op, path, &profile);
        }
        if let Some(errno) = profile.error_errno {
            outcome.injected_error = true;
            outcome.error_errno = Some(errno);
        }
        outcome
    }

    fn current_profile(&self) -> Option<AgentFsControlProfile> {
        read_agent_fs_control_profile(&self.workspace, &self.run_id)
            .ok()
            .flatten()
    }

    fn throttle_iops(&self, max_iops: u64) -> Duration {
        let interval = Duration::from_nanos((1_000_000_000u64 / max_iops).max(1));
        let mut last_iop = self.last_iop.lock().expect("control runtime poisoned");
        let now = Instant::now();
        let sleep_for = last_iop
            .and_then(|last| last.checked_add(interval))
            .and_then(|next| next.checked_duration_since(now))
            .unwrap_or_default();
        if !sleep_for.is_zero() {
            thread::sleep(sleep_for);
        }
        *last_iop = Some(Instant::now());
        sleep_for
    }

    fn wait_for_unfreeze(
        &self,
        op: &str,
        path: Option<&str>,
        initial_profile: &AgentFsControlProfile,
    ) -> u128 {
        let timeout = Duration::from_millis(initial_profile.freeze_timeout_ms.unwrap_or(30_000));
        let started = Instant::now();
        loop {
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                return elapsed.as_millis();
            }
            let Some(profile) = self.current_profile() else {
                return elapsed.as_millis();
            };
            if !profile.freeze || !profile.matches(op, path) {
                return elapsed.as_millis();
            }
            let remaining = timeout.saturating_sub(elapsed);
            thread::sleep(remaining.min(Duration::from_millis(50)));
        }
    }
}

fn sleep_for_byte_rate(bytes: u64, bytes_per_second: u64) -> Duration {
    if bytes == 0 {
        return Duration::ZERO;
    }
    let micros = (u128::from(bytes) * 1_000_000).div_ceil(u128::from(bytes_per_second));
    let duration = Duration::from_micros(micros.min(u128::from(u64::MAX)) as u64);
    thread::sleep(duration);
    duration
}

struct FuseMetricsState {
    workspace: PathBuf,
    run_id: String,
    started_at_ms: u128,
    started: Instant,
    inner: Mutex<FuseMetricsInner>,
}

#[derive(Debug, Default)]
struct FuseMetricsInner {
    inflight: u64,
    total: AgentFsMetricBucket,
    by_op: BTreeMap<String, AgentFsMetricBucket>,
}

#[derive(Debug)]
struct FuseMetricStart {
    started: Instant,
}

#[derive(Debug)]
struct FuseMetricFinish {
    ok: bool,
    read_bytes: u64,
    write_bytes: u64,
    throttle_sleep_ms: u128,
    injected_delay_ms: u128,
    freeze_wait_ms: u128,
    injected_error: bool,
}

impl FuseMetricsState {
    fn new(workspace: &Path, run_id: &str) -> Self {
        Self {
            workspace: workspace.to_path_buf(),
            run_id: run_id.to_string(),
            started_at_ms: unix_now_ms(),
            started: Instant::now(),
            inner: Mutex::new(FuseMetricsInner::default()),
        }
    }

    fn begin(&self) -> FuseMetricStart {
        let mut inner = self.inner.lock().expect("metrics state poisoned");
        inner.inflight += 1;
        FuseMetricStart {
            started: Instant::now(),
        }
    }

    fn finish(&self, op: &str, started: FuseMetricStart, finish: FuseMetricFinish) {
        let latency_us = started.started.elapsed().as_micros();
        {
            let mut inner = self.inner.lock().expect("metrics state poisoned");
            inner.inflight = inner.inflight.saturating_sub(1);
            update_metric_bucket(&mut inner.total, latency_us, &finish);
            let bucket = inner.by_op.entry(op.to_string()).or_default();
            update_metric_bucket(bucket, latency_us, &finish);
        }
        self.flush();
    }

    fn snapshot(&self) -> AgentFsMetricsSnapshot {
        let inner = self.inner.lock().expect("metrics state poisoned");
        AgentFsMetricsSnapshot {
            kind: "shadox.agent_fs_metrics".to_string(),
            schema_version: 1,
            run_id: self.run_id.clone(),
            started_at_ms: self.started_at_ms,
            updated_at_ms: unix_now_ms(),
            uptime_ms: self.started.elapsed().as_millis(),
            inflight: inner.inflight,
            total: inner.total.clone(),
            by_op: inner.by_op.clone(),
        }
    }

    fn flush(&self) {
        let _ = write_agent_fs_metrics(&self.workspace, &self.snapshot());
    }
}

fn update_metric_bucket(
    bucket: &mut AgentFsMetricBucket,
    latency_us: u128,
    finish: &FuseMetricFinish,
) {
    bucket.ops += 1;
    if finish.ok {
        bucket.ok += 1;
    } else {
        bucket.errors += 1;
    }
    bucket.bytes_read += finish.read_bytes;
    bucket.bytes_written += finish.write_bytes;
    bucket.latency_total_us += latency_us;
    bucket.latency_max_us = bucket.latency_max_us.max(latency_us);
    bucket.throttle_sleep_ms += finish.throttle_sleep_ms;
    bucket.injected_delay_ms += finish.injected_delay_ms;
    bucket.freeze_wait_ms += finish.freeze_wait_ms;
    if finish.injected_error {
        bucket.injected_errors += 1;
    }
}

fn unix_now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

impl Filesystem for RecordingFuse {
    fn destroy(&mut self) {
        if let Some(recorder) = self.recorder.lock().expect("recorder poisoned").take() {
            let _ = recorder.finish(self.commit_on_unmount);
        }
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let relative = self.child_relative(parent, name).ok();
        let result = self.run_operation("lookup", relative.as_deref(), 0, 0, || {
            self.child_path(parent, name).and_then(|(path, relative)| {
                let attr = file_attr(self.remember_path(relative), &path)?;
                Ok(attr)
            })
        });
        match result {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(error) => reply.error(errno_for_error(&error)),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let relative = self.relative_for_ino(ino).ok();
        let result = self.run_operation("getattr", relative.as_deref(), 0, 0, || {
            self.path_for_ino(ino)
                .and_then(|path| file_attr(ino, &path))
        });
        match result {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(error) => reply.error(errno_for_error(&error)),
        }
    }

    fn open(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let relative = self.relative_for_ino(ino).ok();
        let result = self.run_operation("open", relative.as_deref(), 0, 0, || {
            self.path_for_ino(ino)
                .and_then(|path| metadata_without_symlink(&path))
        });
        match result {
            Ok(metadata) if metadata.is_file() => {
                reply.opened(FileHandle(ino.0), FopenFlags::empty())
            }
            Ok(_) => reply.error(Errno::EISDIR),
            Err(error) => reply.error(errno_for_error(&error)),
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        reply: ReplyData,
    ) {
        let relative = self.relative_for_ino(ino).ok();
        let result = self.run_operation("read", relative.as_deref(), u64::from(size), 0, || {
            self.path_for_ino(ino).and_then(|path| {
                let mut file = open_regular_file_for_read(&path)?;
                file.seek(SeekFrom::Start(offset))?;
                let mut buf = vec![0; size as usize];
                let read = file.read(&mut buf)?;
                buf.truncate(read);
                Ok(buf)
            })
        });
        match result {
            Ok(data) => reply.data(&data),
            Err(error) => reply.error(errno_for_error(&error)),
        }
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        reply: ReplyWrite,
    ) {
        let relative = self.relative_for_ino(ino).ok();
        let result = self.run_operation("write", relative.as_deref(), 0, data.len() as u64, || {
            self.path_for_ino(ino).and_then(|path| {
                let relative = self.relative_for_ino(ino)?;
                let mut file = open_regular_file_for_write(&path)?;
                file.seek(SeekFrom::Start(offset))?;
                file.write_all(data)?;
                self.record(|recorder| {
                    recorder.record_write(relative_to_string(&relative), offset, data)?;
                    Ok(())
                })?;
                Ok(data.len() as u32)
            })
        });
        match result {
            Ok(written) => reply.written(written),
            Err(error) => reply.error(errno_for_error(&error)),
        }
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        let relative = self.child_relative(parent, name).ok();
        let result = self.run_operation("create", relative.as_deref(), 0, 0, || {
            self.child_path(parent, name).and_then(|(path, relative)| {
                create_new_regular_file_no_follow(&path, mode, umask)?;
                let mode = creation_mode(mode, umask);
                self.record(|recorder| {
                    recorder.record_create_file_with_mode(relative_to_string(&relative), mode)?;
                    Ok(())
                })?;
                let ino = self.remember_path(relative);
                let attr = file_attr(ino, &path)?;
                Ok((ino, attr))
            })
        });
        match result {
            Ok((ino, attr)) => reply.created(
                &TTL,
                &attr,
                Generation(0),
                FileHandle(ino.0),
                FopenFlags::empty(),
            ),
            Err(error) => reply.error(errno_for_error(&error)),
        }
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: ReplyEntry,
    ) {
        let relative = self.child_relative(parent, name).ok();
        let result = self.run_operation("mkdir", relative.as_deref(), 0, 0, || {
            self.child_path(parent, name).and_then(|(path, relative)| {
                create_directory_no_follow(&path, mode, umask)?;
                let mode = creation_mode(mode, umask);
                self.record(|recorder| {
                    recorder.record_create_dir_with_mode(relative_to_string(&relative), mode)?;
                    Ok(())
                })?;
                let attr = file_attr(self.remember_path(relative), &path)?;
                Ok(attr)
            })
        });
        match result {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(error) => reply.error(errno_for_error(&error)),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let relative = self.child_relative(parent, name).ok();
        let result = self.run_operation("unlink", relative.as_deref(), 0, 0, || {
            self.child_path(parent, name).and_then(|(path, relative)| {
                remove_regular_file_no_follow(&path)?;
                self.forget_path(&relative);
                self.record(|recorder| {
                    recorder.record_delete_path(relative_to_string(&relative))?;
                    Ok(())
                })
            })
        });
        reply_from_unit(result, reply);
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let relative = self.child_relative(parent, name).ok();
        let result = self.run_operation("rmdir", relative.as_deref(), 0, 0, || {
            self.child_path(parent, name).and_then(|(path, relative)| {
                remove_empty_directory_no_follow(&path)?;
                self.forget_path(&relative);
                self.record(|recorder| {
                    recorder.record_delete_path(relative_to_string(&relative))?;
                    Ok(())
                })
            })
        });
        reply_from_unit(result, reply);
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        let relative = self.child_relative(parent, name).ok();
        let result = self.run_operation("rename", relative.as_deref(), 0, 0, || {
            self.child_path(parent, name)
                .and_then(|(source, source_relative)| {
                    let (target, target_relative) = self.child_path(newparent, newname)?;
                    rename_path_no_follow(&source, &target, flags)?;
                    self.move_path(&source_relative, target_relative.clone());
                    self.record(|recorder| {
                        recorder.record_rename_path(
                            relative_to_string(&source_relative),
                            relative_to_string(&target_relative),
                        )?;
                        Ok(())
                    })
                })
        });
        reply_from_unit(result, reply);
    }

    fn symlink(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _link_name: &OsStr,
        _target: &Path,
        reply: ReplyEntry,
    ) {
        let result = self.run_operation("symlink", None, 0, 0, unsupported_posix_error);
        reply_from_entry_error(result, reply);
    }

    fn link(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _newparent: INodeNo,
        _newname: &OsStr,
        reply: ReplyEntry,
    ) {
        let result = self.run_operation("link", None, 0, 0, unsupported_posix_error);
        reply_from_entry_error(result, reply);
    }

    fn setxattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _name: &OsStr,
        _value: &[u8],
        _flags: i32,
        _position: u32,
        reply: ReplyEmpty,
    ) {
        let result = self.run_operation("setxattr", None, 0, 0, unsupported_posix_error);
        reply_from_unit(result, reply);
    }

    fn getxattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _name: &OsStr,
        _size: u32,
        reply: ReplyXattr,
    ) {
        let result = self.run_operation("getxattr", None, 0, 0, unsupported_posix_error);
        reply_from_xattr_error(result, reply);
    }

    fn listxattr(&self, _req: &Request, _ino: INodeNo, _size: u32, reply: ReplyXattr) {
        let result = self.run_operation("listxattr", None, 0, 0, unsupported_posix_error);
        reply_from_xattr_error(result, reply);
    }

    fn removexattr(&self, _req: &Request, _ino: INodeNo, _name: &OsStr, reply: ReplyEmpty) {
        let result = self.run_operation("removexattr", None, 0, 0, unsupported_posix_error);
        reply_from_unit(result, reply);
    }

    fn getlk(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        _start: u64,
        _end: u64,
        _typ: i32,
        _pid: u32,
        reply: ReplyLock,
    ) {
        let result = self.run_operation("getlk", None, 0, 0, unsupported_posix_error);
        reply_from_lock_error(result, reply);
    }

    fn setlk(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        _start: u64,
        _end: u64,
        _typ: i32,
        _pid: u32,
        _sleep: bool,
        reply: ReplyEmpty,
    ) {
        let result = self.run_operation("setlk", None, 0, 0, unsupported_posix_error);
        reply_from_unit(result, reply);
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        let relative = self.relative_for_ino(ino).ok();
        let result = self.run_operation("setattr", relative.as_deref(), 0, 0, || {
            self.path_for_ino(ino).and_then(|path| {
                let relative = self.relative_for_ino(ino)?;
                if let Some(size) = size {
                    open_regular_file_for_write(&path)?.set_len(size)?;
                    self.record(|recorder| {
                        recorder.record_truncate(relative_to_string(&relative), size)?;
                        Ok(())
                    })?;
                }
                if let Some(mode) = mode {
                    let mode = chmod_mode(mode);
                    let metadata = metadata_without_symlink(&path)?;
                    let mut permissions = metadata.permissions();
                    permissions.set_mode(mode);
                    fs::set_permissions(&path, permissions)?;
                    self.record(|recorder| {
                        recorder.record_chmod(relative_to_string(&relative), mode)?;
                        Ok(())
                    })?;
                }
                file_attr(ino, &path)
            })
        });
        match result {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(error) => reply.error(errno_for_error(&error)),
        }
    }

    fn fsync(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        let relative = self.relative_for_ino(ino).ok();
        let result = self.run_operation("fsync", relative.as_deref(), 0, 0, || {
            self.path_for_ino(ino).and_then(|path| {
                sync_regular_file_no_follow(&path)?;
                let relative = self.relative_for_ino(ino)?;
                self.record(|recorder| {
                    recorder.record_fsync(relative_to_string(&relative))?;
                    Ok(())
                })
            })
        });
        reply_from_unit(result, reply);
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let relative = self.relative_for_ino(ino).ok();
        let result = self.run_operation("readdir", relative.as_deref(), 0, 0, || {
            self.path_for_ino(ino).and_then(|path| {
                ensure_directory_without_symlink(&path)?;
                let relative = self.relative_for_ino(ino)?;
                let mut entries = Vec::new();
                entries.push((ino, FileType::Directory, ".".into()));
                if ino != ROOT_INO {
                    let parent_ino = self.parent_ino_for(&relative);
                    entries.push((parent_ino, FileType::Directory, "..".into()));
                }
                for entry in fs::read_dir(path)? {
                    let entry = entry?;
                    let metadata = fs::symlink_metadata(entry.path())?;
                    if metadata.file_type().is_symlink() {
                        continue;
                    }
                    let mut child = relative.clone();
                    child.push(entry.file_name());
                    let child_ino = self.remember_path(child);
                    let kind = file_kind(&metadata)?;
                    entries.push((child_ino, kind, entry.file_name()));
                }
                Ok(entries)
            })
        });
        match result {
            Ok(entries) => {
                for (index, (ino, kind, name)) in
                    entries.into_iter().enumerate().skip(offset as usize)
                {
                    if reply.add(ino, (index + 1) as u64, kind, name) {
                        break;
                    }
                }
                reply.ok();
            }
            Err(error) => reply.error(errno_for_error(&error)),
        }
    }
}

#[derive(Default)]
struct InodeTable {
    by_ino: BTreeMap<INodeNo, PathBuf>,
    by_path: BTreeMap<PathBuf, INodeNo>,
}

impl InodeTable {
    fn remember_path(&mut self, relative: PathBuf, next_ino: &AtomicU64) -> INodeNo {
        if let Some(ino) = self.by_path.get(&relative) {
            return *ino;
        }
        let ino = INodeNo(next_ino.fetch_add(1, Ordering::Relaxed));
        self.by_path.insert(relative.clone(), ino);
        self.by_ino.insert(ino, relative);
        ino
    }

    fn parent_ino_for(&mut self, relative: &Path, next_ino: &AtomicU64) -> INodeNo {
        let parent = relative
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_default();
        self.remember_path(parent, next_ino)
    }

    fn forget_subtree(&mut self, relative: &Path) {
        let paths = self
            .by_path
            .keys()
            .filter(|path| path.as_path() == relative || path.starts_with(relative))
            .cloned()
            .collect::<Vec<_>>();
        for path in paths {
            if let Some(ino) = self.by_path.remove(&path) {
                self.by_ino.remove(&ino);
            }
        }
    }

    fn move_subtree(&mut self, source: &Path, target: &Path) {
        if source == target {
            return;
        }
        self.forget_subtree(target);
        let paths = self
            .by_path
            .iter()
            .filter(|(path, _)| path.as_path() == source || path.starts_with(source))
            .map(|(path, ino)| (path.clone(), *ino))
            .collect::<Vec<_>>();
        for (path, ino) in paths {
            self.by_path.remove(&path);
            let suffix = path.strip_prefix(source).unwrap_or_else(|_| Path::new(""));
            let moved = target.join(suffix);
            self.by_path.insert(moved.clone(), ino);
            self.by_ino.insert(ino, moved);
        }
    }
}

fn file_attr(ino: INodeNo, path: &Path) -> anyhow::Result<FileAttr> {
    let metadata = metadata_without_symlink(path)?;
    let kind = file_kind(&metadata)?;
    let perm = (metadata.mode() & 0o7777) as u16;
    Ok(FileAttr {
        ino,
        size: metadata.len(),
        blocks: metadata.blocks(),
        atime: metadata.accessed().unwrap_or(SystemTime::UNIX_EPOCH),
        mtime: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        ctime: metadata_change_time(&metadata),
        crtime: metadata.created().unwrap_or(SystemTime::UNIX_EPOCH),
        kind,
        perm,
        nlink: metadata.nlink() as u32,
        uid: metadata.uid(),
        gid: metadata.gid(),
        rdev: metadata.rdev() as u32,
        blksize: metadata.blksize() as u32,
        flags: 0,
    })
}

fn metadata_change_time(metadata: &fs::Metadata) -> SystemTime {
    system_time_from_unix_parts(metadata.ctime(), metadata.ctime_nsec())
}

fn system_time_from_unix_parts(seconds: i64, nanos: i64) -> SystemTime {
    let nanos = nanos.clamp(0, 999_999_999) as u32;
    if seconds >= 0 {
        SystemTime::UNIX_EPOCH + Duration::new(seconds as u64, nanos)
    } else if nanos == 0 {
        SystemTime::UNIX_EPOCH - Duration::new(seconds.unsigned_abs(), 0)
    } else {
        SystemTime::UNIX_EPOCH
            - Duration::new(
                seconds.unsigned_abs().saturating_sub(1),
                1_000_000_000 - nanos,
            )
    }
}

fn metadata_without_symlink(path: &Path) -> anyhow::Result<fs::Metadata> {
    ensure_no_symlink_components(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Err(anyhow::anyhow!(
            "symlinks are not exposed through shadox FUSE"
        ));
    }
    Ok(metadata)
}

fn ensure_safe_child_name(name: &OsStr) -> anyhow::Result<()> {
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(_)), None) => Ok(()),
        _ => Err(anyhow::anyhow!(
            "FUSE child name must be a single path component"
        )),
    }
}

fn ensure_no_symlink_components(path: &Path) -> anyhow::Result<()> {
    let mut checked = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                checked.push(component.as_os_str());
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                return Err(anyhow::anyhow!(
                    "paths exposed through shadox FUSE must not contain parent components"
                ));
            }
            std::path::Component::Normal(value) => {
                checked.push(value);
                let metadata = fs::symlink_metadata(&checked)?;
                if metadata.file_type().is_symlink() {
                    return Err(anyhow::anyhow!(
                        "symlinks are not exposed through shadox FUSE"
                    ));
                }
            }
        }
    }
    Ok(())
}

fn ensure_regular_file(path: &Path) -> anyhow::Result<()> {
    let metadata = metadata_without_symlink(path)?;
    if !metadata.is_file() {
        return Err(anyhow::anyhow!(
            "path is not a regular file: {}",
            path.display()
        ));
    }
    Ok(())
}

fn ensure_directory_without_symlink(path: &Path) -> anyhow::Result<()> {
    let metadata = metadata_without_symlink(path)?;
    if !metadata.is_dir() {
        return Err(anyhow::anyhow!(
            "path is not a directory: {}",
            path.display()
        ));
    }
    Ok(())
}

fn ensure_parent_directory_without_symlink(path: &Path) -> anyhow::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        ensure_directory_without_symlink(parent)?;
    }
    Ok(())
}

fn ensure_no_symlink_leaf(path: &Path) -> anyhow::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(anyhow::anyhow!(
            "symlinks are not exposed through shadox FUSE"
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn open_regular_file_for_read(path: &Path) -> anyhow::Result<fs::File> {
    ensure_regular_file(path)?;
    Ok(OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?)
}

fn open_regular_file_for_write(path: &Path) -> anyhow::Result<fs::File> {
    ensure_regular_file(path)?;
    Ok(OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?)
}

fn sync_regular_file_no_follow(path: &Path) -> anyhow::Result<()> {
    match open_regular_file_for_read(path) {
        Ok(file) => Ok(file.sync_all()?),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied) =>
        {
            Ok(open_regular_file_for_write(path)?.sync_all()?)
        }
        Err(error) => Err(error),
    }
}

fn creation_mode(mode: u32, umask: u32) -> u32 {
    chmod_mode(mode & !umask)
}

fn chmod_mode(mode: u32) -> u32 {
    mode & 0o7777
}

fn create_new_regular_file_no_follow(
    path: &Path,
    mode: u32,
    umask: u32,
) -> anyhow::Result<fs::File> {
    ensure_parent_directory_without_symlink(path)?;
    ensure_no_symlink_leaf(path)?;
    let mode = creation_mode(mode, umask);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    Ok(file)
}

fn create_directory_no_follow(path: &Path, mode: u32, umask: u32) -> anyhow::Result<()> {
    ensure_parent_directory_without_symlink(path)?;
    ensure_no_symlink_leaf(path)?;
    let mode = creation_mode(mode, umask);
    fs::DirBuilder::new().mode(mode).create(path)?;
    ensure_directory_without_symlink(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn remove_empty_directory_no_follow(path: &Path) -> anyhow::Result<()> {
    ensure_directory_without_symlink(path)?;
    Ok(fs::remove_dir(path)?)
}

fn remove_regular_file_no_follow(path: &Path) -> anyhow::Result<()> {
    ensure_regular_file(path)?;
    Ok(fs::remove_file(path)?)
}

fn rename_path_no_follow(source: &Path, target: &Path, flags: RenameFlags) -> anyhow::Result<()> {
    validate_rename_flags(flags)?;
    metadata_without_symlink(source)?;
    ensure_parent_directory_without_symlink(target)?;
    ensure_no_symlink_leaf(target)?;
    if flags.contains(RenameFlags::RENAME_NOREPLACE) && path_exists_without_following(target)? {
        return Err(std::io::Error::from_raw_os_error(libc::EEXIST).into());
    }
    Ok(fs::rename(source, target)?)
}

fn validate_rename_flags(flags: RenameFlags) -> anyhow::Result<()> {
    let known =
        RenameFlags::RENAME_NOREPLACE | RenameFlags::RENAME_EXCHANGE | RenameFlags::RENAME_WHITEOUT;
    let unknown = flags.bits() & !known.bits();
    if unknown != 0 {
        return Err(anyhow::anyhow!(
            "unsupported FUSE rename flags: 0x{unknown:x}"
        ));
    }
    if flags.intersects(RenameFlags::RENAME_EXCHANGE | RenameFlags::RENAME_WHITEOUT) {
        return Err(anyhow::anyhow!("unsupported FUSE rename flags: {flags}"));
    }
    Ok(())
}

fn path_exists_without_following(path: &Path) -> anyhow::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn file_kind(metadata: &fs::Metadata) -> anyhow::Result<FileType> {
    if metadata.file_type().is_symlink() {
        return Err(anyhow::anyhow!(
            "symlinks are not exposed through shadox FUSE"
        ));
    }
    FileType::from_std(metadata.file_type()).ok_or_else(|| anyhow::anyhow!("unsupported file type"))
}

fn relative_to_string(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            std::path::Component::Normal(value) => Some(value.to_string_lossy().to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn unsupported_posix_errno() -> Errno {
    Errno::from_i32(libc::EOPNOTSUPP)
}

fn unsupported_posix_error<T>() -> anyhow::Result<T> {
    Err(std::io::Error::from_raw_os_error(libc::EOPNOTSUPP).into())
}

fn errno_for_error(error: &anyhow::Error) -> Errno {
    if let Some(error) = error.downcast_ref::<std::io::Error>() {
        return errno_for_io_error(error);
    }
    let message = error.to_string();
    if message.contains("symlinks are not exposed") {
        Errno::from_i32(libc::ELOOP)
    } else if message.contains("unsupported FUSE rename flags") {
        Errno::from_i32(libc::EOPNOTSUPP)
    } else if message.contains("single path component")
        || message.contains("parent components")
        || message.contains("must not be empty")
    {
        Errno::from_i32(libc::EINVAL)
    } else if message.contains("unknown inode") {
        Errno::ENOENT
    } else if message.contains("path is not a regular file") {
        Errno::EISDIR
    } else if message.contains("path is not a directory") {
        Errno::from_i32(libc::ENOTDIR)
    } else {
        Errno::EIO
    }
}

fn errno_for_io_error(error: &std::io::Error) -> Errno {
    if let Some(raw) = error.raw_os_error() {
        return Errno::from_i32(raw);
    }
    match error.kind() {
        std::io::ErrorKind::NotFound => Errno::ENOENT,
        std::io::ErrorKind::PermissionDenied => Errno::EACCES,
        std::io::ErrorKind::AlreadyExists => Errno::from_i32(libc::EEXIST),
        std::io::ErrorKind::InvalidInput => Errno::from_i32(libc::EINVAL),
        std::io::ErrorKind::DirectoryNotEmpty => Errno::from_i32(libc::ENOTEMPTY),
        std::io::ErrorKind::NotADirectory => Errno::from_i32(libc::ENOTDIR),
        std::io::ErrorKind::IsADirectory => Errno::EISDIR,
        _ => Errno::EIO,
    }
}

fn reply_from_unit(result: anyhow::Result<()>, reply: ReplyEmpty) {
    match result {
        Ok(()) => reply.ok(),
        Err(error) => reply.error(errno_for_error(&error)),
    }
}

fn reply_from_entry_error(result: anyhow::Result<()>, reply: ReplyEntry) {
    match result {
        Ok(()) => reply.error(unsupported_posix_errno()),
        Err(error) => reply.error(errno_for_error(&error)),
    }
}

fn reply_from_xattr_error(result: anyhow::Result<()>, reply: ReplyXattr) {
    match result {
        Ok(()) => reply.error(unsupported_posix_errno()),
        Err(error) => reply.error(errno_for_error(&error)),
    }
}

fn reply_from_lock_error(result: anyhow::Result<()>, reply: ReplyLock) {
    match result {
        Ok(()) => reply.error(unsupported_posix_errno()),
        Err(error) => reply.error(errno_for_error(&error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_fs::{
        AgentFsControlKnobs, read_agent_fs_metrics, write_agent_fs_control_profile,
    };
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    const PROCESS_UMASK_CHILD_ENV: &str = "SHADOX_FUSE_ADAPTER_PROCESS_UMASK_CHILD";

    #[test]
    fn file_attr_rejects_symlink_leaf_without_following_target() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        let link = dir.path().join("link.txt");
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = file_attr(INodeNo(2), &link).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
    }

    #[test]
    fn file_attr_accepts_regular_file() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("file.txt");
        fs::write(&file, "payload").unwrap();

        let attr = file_attr(INodeNo(2), &file).unwrap();
        let metadata = metadata_without_symlink(&file).unwrap();

        assert_eq!(attr.kind, FileType::RegularFile);
        assert_eq!(attr.size, 7);
        assert_eq!(attr.ctime, metadata_change_time(&metadata));
    }

    #[test]
    fn system_time_from_unix_parts_handles_negative_seconds_with_nanos() {
        let time = system_time_from_unix_parts(-1, 500_000_000);

        assert_eq!(
            SystemTime::UNIX_EPOCH.duration_since(time).unwrap(),
            Duration::from_millis(500)
        );
    }

    #[test]
    fn ensure_safe_child_name_accepts_single_component() {
        ensure_safe_child_name(OsStr::new("file.txt")).unwrap();
    }

    #[test]
    fn ensure_safe_child_name_rejects_path_components() {
        for name in [
            OsStr::new(""),
            OsStr::new("."),
            OsStr::new(".."),
            OsStr::new("dir/file.txt"),
            OsStr::new("/absolute"),
        ] {
            let error = ensure_safe_child_name(name).unwrap_err();
            assert!(
                error.to_string().contains("single path component"),
                "{error:?}"
            );
        }
    }

    #[test]
    fn chmod_mode_strips_file_type_bits_and_keeps_permission_bits() {
        assert_eq!(chmod_mode(0o100755), 0o755);
        assert_eq!(chmod_mode(0o40755), 0o755);
        assert_eq!(chmod_mode(0o104755), 0o4755);
    }

    #[test]
    fn errno_for_error_preserves_raw_os_errno() {
        let error: anyhow::Error = std::io::Error::from_raw_os_error(libc::EEXIST).into();

        assert_eq!(errno_for_error(&error).code(), libc::EEXIST);
    }

    #[test]
    fn errno_for_error_maps_common_io_error_kinds() {
        let not_found: anyhow::Error =
            std::io::Error::new(std::io::ErrorKind::NotFound, "missing").into();
        let invalid: anyhow::Error =
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "bad").into();

        assert_eq!(errno_for_error(&not_found).code(), libc::ENOENT);
        assert_eq!(errno_for_error(&invalid).code(), libc::EINVAL);
    }

    #[test]
    fn errno_for_error_maps_fuse_guardrail_errors() {
        let symlink = anyhow::anyhow!("symlinks are not exposed through shadox FUSE");
        let bad_name = anyhow::anyhow!("FUSE child name must be a single path component");
        let unsupported_rename = anyhow::anyhow!("unsupported FUSE rename flags: 2");

        assert_eq!(errno_for_error(&symlink).code(), libc::ELOOP);
        assert_eq!(errno_for_error(&bad_name).code(), libc::EINVAL);
        assert_eq!(
            errno_for_error(&unsupported_rename).code(),
            libc::EOPNOTSUPP
        );
    }

    #[test]
    fn unsupported_posix_errno_uses_eopnotsupp() {
        assert_eq!(unsupported_posix_errno().code(), libc::EOPNOTSUPP);
    }

    #[test]
    fn control_runtime_applies_delay_and_injected_error() {
        let dir = tempdir().unwrap();
        let run_id = Uuid::new_v4().to_string();
        let profile = AgentFsControlProfile::from_knobs(
            &run_id,
            AgentFsControlKnobs {
                op: Some("write".to_string()),
                path_contains: Some("src/".to_string()),
                delay_ms: Some(2),
                error_errno: Some(libc::EIO),
                ..Default::default()
            },
        )
        .unwrap();
        write_agent_fs_control_profile(dir.path(), &profile).unwrap();
        let runtime = FuseControlRuntime::new(dir.path().to_path_buf(), run_id);

        let outcome = runtime.apply("write", Some("src/lib.rs"), 0, 8);

        assert_eq!(outcome.error_errno, Some(libc::EIO));
        assert!(outcome.injected_error);
        assert!(outcome.injected_delay_ms >= 2);
        assert_eq!(
            runtime.apply("read", Some("src/lib.rs"), 8, 0).error_errno,
            None
        );
    }

    #[test]
    fn metrics_state_writes_snapshot() {
        let dir = tempdir().unwrap();
        let run_id = Uuid::new_v4().to_string();
        let metrics = FuseMetricsState::new(dir.path(), &run_id);
        let started = metrics.begin();
        metrics.finish(
            "write",
            started,
            FuseMetricFinish {
                ok: true,
                read_bytes: 0,
                write_bytes: 8,
                throttle_sleep_ms: 3,
                injected_delay_ms: 2,
                freeze_wait_ms: 0,
                injected_error: false,
            },
        );

        let snapshot = read_agent_fs_metrics(dir.path(), &run_id).unwrap();

        assert_eq!(snapshot.total.ops, 1);
        assert_eq!(snapshot.total.ok, 1);
        assert_eq!(snapshot.total.bytes_written, 8);
        assert_eq!(snapshot.total.throttle_sleep_ms, 3);
        assert_eq!(snapshot.by_op["write"].injected_delay_ms, 2);
    }

    #[test]
    fn create_new_regular_file_no_follow_rejects_symlink_leaf() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        let link = dir.path().join("link.txt");
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = create_new_regular_file_no_follow(&link, 0o666, 0).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
    }

    #[test]
    fn create_new_regular_file_no_follow_rejects_symlink_ancestor() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside");
        let link = dir.path().join("link");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, &link).unwrap();

        let error =
            create_new_regular_file_no_follow(&link.join("created.txt"), 0o666, 0).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert!(!outside.join("created.txt").exists());
    }

    #[test]
    fn create_new_regular_file_no_follow_rejects_existing_file() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("target.txt");
        fs::write(&target, "keep").unwrap();

        let error = create_new_regular_file_no_follow(&target, 0o666, 0).unwrap_err();

        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::AlreadyExists)
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
    }

    #[test]
    fn create_new_regular_file_no_follow_applies_mode_and_umask() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("target.txt");

        create_new_regular_file_no_follow(&target, 0o764, 0o027).unwrap();

        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o740);
    }

    #[test]
    fn create_no_follow_applies_exact_modes_after_process_umask() {
        if let Some(root) = std::env::var_os(PROCESS_UMASK_CHILD_ENV) {
            run_create_no_follow_process_umask_child(Path::new(&root));
            return;
        }

        let dir = tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("create_no_follow_applies_exact_modes_after_process_umask")
            .arg("--nocapture")
            .env(PROCESS_UMASK_CHILD_ENV, dir.path())
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "child test failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::metadata(dir.path().join("created.txt")).unwrap().mode() & 0o777,
            0o664
        );
        assert_eq!(
            fs::metadata(dir.path().join("created-dir")).unwrap().mode() & 0o777,
            0o775
        );
    }

    fn run_create_no_follow_process_umask_child(root: &Path) {
        let previous = unsafe { libc::umask(0o077) };
        let result = (|| {
            let file = create_new_regular_file_no_follow(&root.join("created.txt"), 0o664, 0o000)?;
            drop(file);
            create_directory_no_follow(&root.join("created-dir"), 0o775, 0o000)?;
            anyhow::Ok(())
        })();
        unsafe {
            libc::umask(previous);
        }
        result.unwrap();
    }

    #[test]
    fn open_regular_file_for_write_rejects_symlink_leaf() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        let link = dir.path().join("link.txt");
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = open_regular_file_for_write(&link).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
    }

    #[test]
    fn open_regular_file_for_write_rejects_symlink_ancestor() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside");
        let link = dir.path().join("link");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("target.txt"), "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = open_regular_file_for_write(&link.join("target.txt")).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert_eq!(
            fs::read_to_string(outside.join("target.txt")).unwrap(),
            "outside"
        );
    }

    #[test]
    fn open_regular_file_for_read_rejects_symlink_leaf() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        let link = dir.path().join("link.txt");
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = open_regular_file_for_read(&link).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
    }

    #[test]
    fn sync_regular_file_no_follow_accepts_write_only_file() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("write-only.txt");
        fs::write(&file, "payload").unwrap();
        let mut permissions = fs::metadata(&file).unwrap().permissions();
        permissions.set_mode(0o200);
        fs::set_permissions(&file, permissions).unwrap();

        sync_regular_file_no_follow(&file).unwrap();
    }

    #[test]
    fn sync_regular_file_no_follow_rejects_symlink_leaf() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        let link = dir.path().join("link.txt");
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = sync_regular_file_no_follow(&link).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
    }

    #[test]
    fn create_directory_no_follow_rejects_existing_directory() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("target");
        fs::create_dir(&target).unwrap();

        let error = create_directory_no_follow(&target, 0o777, 0).unwrap_err();

        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::AlreadyExists)
        );
        assert!(target.is_dir());
    }

    #[test]
    fn create_directory_no_follow_rejects_symlink_leaf() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside");
        let link = dir.path().join("link");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, &link).unwrap();

        let error = create_directory_no_follow(&link, 0o777, 0).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert!(outside.is_dir());
    }

    #[test]
    fn create_directory_no_follow_rejects_symlink_ancestor() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside");
        let link = dir.path().join("link");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, &link).unwrap();

        let error = create_directory_no_follow(&link.join("created"), 0o777, 0).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert!(!outside.join("created").exists());
    }

    #[test]
    fn create_directory_no_follow_applies_mode_and_umask() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("target");

        create_directory_no_follow(&target, 0o775, 0o022).unwrap();

        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o755);
    }

    #[test]
    fn ensure_directory_without_symlink_rejects_symlink_ancestor() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside");
        let link = dir.path().join("link");
        fs::create_dir(&outside).unwrap();
        fs::create_dir(outside.join("child")).unwrap();
        symlink(&outside, &link).unwrap();

        let error = ensure_directory_without_symlink(&link.join("child")).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
    }

    #[test]
    fn remove_empty_directory_no_follow_rejects_non_empty_directory() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("child.txt"), "keep").unwrap();

        let error = remove_empty_directory_no_follow(&target).unwrap_err();

        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::DirectoryNotEmpty)
        );
        assert_eq!(
            fs::read_to_string(target.join("child.txt")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn remove_empty_directory_no_follow_rejects_symlink_leaf() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside");
        let link = dir.path().join("link");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, &link).unwrap();

        let error = remove_empty_directory_no_follow(&link).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert!(outside.is_dir());
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn remove_empty_directory_no_follow_rejects_regular_file() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("file.txt");
        fs::write(&file, "payload").unwrap();

        let error = remove_empty_directory_no_follow(&file).unwrap_err();

        assert!(error.to_string().contains("path is not a directory"));
        assert_eq!(fs::read_to_string(&file).unwrap(), "payload");
    }

    #[test]
    fn remove_regular_file_no_follow_rejects_symlink_leaf() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        let link = dir.path().join("link.txt");
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = remove_regular_file_no_follow(&link).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn remove_regular_file_no_follow_rejects_symlink_ancestor() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside");
        let link = dir.path().join("link");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("target.txt"), "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = remove_regular_file_no_follow(&link.join("target.txt")).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert_eq!(
            fs::read_to_string(outside.join("target.txt")).unwrap(),
            "outside"
        );
    }

    #[test]
    fn rename_path_no_follow_rejects_symlink_source_leaf() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        let link = dir.path().join("link.txt");
        let target = dir.path().join("target.txt");
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = rename_path_no_follow(&link, &target, RenameFlags::empty()).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert!(!target.exists());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn rename_path_no_follow_rejects_symlink_source_ancestor() {
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside");
        let link = dir.path().join("link");
        let target = dir.path().join("target.txt");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("source.txt"), "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = rename_path_no_follow(&link.join("source.txt"), &target, RenameFlags::empty())
            .unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert!(!target.exists());
        assert_eq!(
            fs::read_to_string(outside.join("source.txt")).unwrap(),
            "outside"
        );
    }

    #[test]
    fn rename_path_no_follow_rejects_symlink_target_leaf() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("source.txt");
        let outside = dir.path().join("outside.txt");
        let link = dir.path().join("link.txt");
        fs::write(&source, "source").unwrap();
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, &link).unwrap();

        let error = rename_path_no_follow(&source, &link, RenameFlags::empty()).unwrap_err();

        assert!(error.to_string().contains("symlinks are not exposed"));
        assert_eq!(fs::read_to_string(&source).unwrap(), "source");
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn rename_path_no_follow_replaces_existing_target_by_default() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("source.txt");
        let target = dir.path().join("target.txt");
        fs::write(&source, "source").unwrap();
        fs::write(&target, "target").unwrap();

        rename_path_no_follow(&source, &target, RenameFlags::empty()).unwrap();

        assert!(!source.exists());
        assert_eq!(fs::read_to_string(&target).unwrap(), "source");
    }

    #[test]
    fn rename_path_no_follow_honors_noreplace_flag() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("source.txt");
        let target = dir.path().join("target.txt");
        fs::write(&source, "source").unwrap();
        fs::write(&target, "target").unwrap();

        let error =
            rename_path_no_follow(&source, &target, RenameFlags::RENAME_NOREPLACE).unwrap_err();

        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::raw_os_error),
            Some(libc::EEXIST)
        );
        assert_eq!(fs::read_to_string(&source).unwrap(), "source");
        assert_eq!(fs::read_to_string(&target).unwrap(), "target");
    }

    #[test]
    fn rename_path_no_follow_rejects_unsupported_exchange_flag() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("source.txt");
        let target = dir.path().join("target.txt");
        fs::write(&source, "source").unwrap();
        fs::write(&target, "target").unwrap();

        let error =
            rename_path_no_follow(&source, &target, RenameFlags::RENAME_EXCHANGE).unwrap_err();

        assert!(error.to_string().contains("unsupported FUSE rename flags"));
        assert_eq!(fs::read_to_string(&source).unwrap(), "source");
        assert_eq!(fs::read_to_string(&target).unwrap(), "target");
    }

    #[test]
    fn inode_table_forgets_directory_subtree() {
        let mut table = InodeTable::default();
        let next_ino = AtomicU64::new(2);
        let dir = table.remember_path(PathBuf::from("dir"), &next_ino);
        let child = table.remember_path(PathBuf::from("dir/file.txt"), &next_ino);
        let sibling = table.remember_path(PathBuf::from("sibling.txt"), &next_ino);

        table.forget_subtree(Path::new("dir"));

        assert!(!table.by_path.contains_key(Path::new("dir")));
        assert!(!table.by_path.contains_key(Path::new("dir/file.txt")));
        assert!(!table.by_ino.contains_key(&dir));
        assert!(!table.by_ino.contains_key(&child));
        assert_eq!(table.by_path.get(Path::new("sibling.txt")), Some(&sibling));
        assert_eq!(
            table.by_ino.get(&sibling).map(PathBuf::as_path),
            Some(Path::new("sibling.txt"))
        );
    }

    #[test]
    fn inode_table_parent_ino_tracks_direct_parent() {
        let mut table = InodeTable::default();
        let next_ino = AtomicU64::new(2);
        table.by_ino.insert(ROOT_INO, PathBuf::new());
        table.by_path.insert(PathBuf::new(), ROOT_INO);
        let dir = table.remember_path(PathBuf::from("dir"), &next_ino);
        let child_dir = table.remember_path(PathBuf::from("dir/child"), &next_ino);

        assert_eq!(table.parent_ino_for(Path::new("dir"), &next_ino), ROOT_INO);
        assert_eq!(table.parent_ino_for(Path::new("dir/child"), &next_ino), dir);
        assert_eq!(
            table.parent_ino_for(Path::new("dir/child/file.txt"), &next_ino),
            child_dir
        );
    }

    #[test]
    fn inode_table_moves_directory_subtree_and_drops_target_stale_paths() {
        let mut table = InodeTable::default();
        let next_ino = AtomicU64::new(2);
        let dir = table.remember_path(PathBuf::from("dir"), &next_ino);
        let child = table.remember_path(PathBuf::from("dir/file.txt"), &next_ino);
        let stale = table.remember_path(PathBuf::from("moved/old.txt"), &next_ino);

        table.move_subtree(Path::new("dir"), Path::new("moved"));

        assert!(!table.by_path.contains_key(Path::new("dir")));
        assert!(!table.by_path.contains_key(Path::new("dir/file.txt")));
        assert!(!table.by_path.contains_key(Path::new("moved/old.txt")));
        assert!(!table.by_ino.contains_key(&stale));
        assert_eq!(table.by_path.get(Path::new("moved")), Some(&dir));
        assert_eq!(table.by_path.get(Path::new("moved/file.txt")), Some(&child));
        assert_eq!(
            table.by_ino.get(&dir).map(PathBuf::as_path),
            Some(Path::new("moved"))
        );
        assert_eq!(
            table.by_ino.get(&child).map(PathBuf::as_path),
            Some(Path::new("moved/file.txt"))
        );
    }
}
