use crate::metadata::SCHEMA_VERSION;
use anyhow::Context;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
#[cfg(test)]
use std::cell::RefCell;
use std::collections::HashMap;
#[cfg(test)]
use std::collections::VecDeque;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const STORE_DIR: &str = ".shadox/fs";
const OBJECT_DIR: &str = "objects";
const CHECKPOINT_DIR: &str = "checkpoints";
const JOURNAL_DIR: &str = "journals";
const OPERATION_JOURNAL_DIR: &str = "operation-journals";
const COMPACTED_DIR: &str = "compacted";
const RESTORE_DIR: &str = "restores";
const REF_DIR: &str = "refs";
const HEAD_REF: &str = "head";
const LOCK_FILE: &str = "lock";
const ROLLBACK_MARKER: &str = "rollback-in-progress";
const IGNORED_DIRS: &[&str] = &[".git", ".shadox", "target", "node_modules"];
const FS_JOURNAL_SCHEMA_VERSION: u32 = 1;
const FS_OPERATION_JOURNAL_SCHEMA_VERSION: u32 = 1;

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AtomicWriteFault {
    AfterTempSync,
    AfterInstallBeforeParentSync,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
struct AtomicWriteFaultSpec {
    phase: AtomicWriteFault,
    path_fragment: Option<&'static str>,
}

#[cfg(test)]
thread_local! {
    static ATOMIC_WRITE_FAULTS: RefCell<VecDeque<AtomicWriteFaultSpec>> =
        const { RefCell::new(VecDeque::new()) };
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceCheckpoint {
    pub checkpoint_id: String,
    pub parent: Option<String>,
    pub created_at: u128,
    pub message: Option<String>,
    pub source_run_id: Option<Uuid>,
    pub root: PathBuf,
    #[serde(default)]
    pub entries: BTreeMap<String, WorkspaceEntry>,
}

impl WorkspaceCheckpoint {
    pub fn summary(&self) -> WorkspaceCheckpointSummary {
        WorkspaceCheckpointSummary {
            checkpoint_id: self.checkpoint_id.clone(),
            parent: self.parent.clone(),
            created_at: self.created_at,
            message: self.message.clone(),
            source_run_id: self.source_run_id,
            entry_count: self.entries.len(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceCheckpointSummary {
    pub checkpoint_id: String,
    pub parent: Option<String>,
    pub created_at: u128,
    pub message: Option<String>,
    pub source_run_id: Option<Uuid>,
    pub entry_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkspaceEntry {
    File {
        size: u64,
        hash: String,
        object: String,
        readonly: bool,
    },
    Directory,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceDiff {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub changes: Vec<WorkspaceChange>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceChange {
    pub kind: WorkspaceChangeKind,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    pub before: Option<WorkspaceEntry>,
    pub after: Option<WorkspaceEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
    TypeChanged,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceRollbackReport {
    pub checkpoint_id: String,
    pub restored_files: usize,
    pub restored_dirs: usize,
    pub removed_paths: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceVerifyReport {
    pub ok: bool,
    pub checkpoint_count: usize,
    pub object_count: usize,
    #[serde(default)]
    pub invalid_checkpoints: Vec<String>,
    #[serde(default)]
    pub invalid_refs: Vec<String>,
    #[serde(default)]
    pub invalid_journals: Vec<String>,
    #[serde(default)]
    pub missing_objects: Vec<String>,
    #[serde(default)]
    pub corrupt_objects: Vec<String>,
    /// Non-empty when a previous `rollback` was interrupted mid-mutation. The
    /// live workspace may be in a half-restored state; re-running `rollback`
    /// (idempotent) or `repair` completes recovery. Per-file content restores
    /// are atomic, so no individual file is ever torn.
    #[serde(default)]
    pub interrupted_rollback: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceGcReport {
    pub referenced_objects: usize,
    pub removed_objects: usize,
    pub removed_bytes: u64,
    pub removed_invalid_objects: usize,
    pub removed_temp_files: usize,
    pub removed_temp_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspacePruneReport {
    pub keep_last: usize,
    #[serde(default)]
    pub retained_checkpoints: Vec<String>,
    #[serde(default)]
    pub removed_checkpoints: Vec<String>,
    #[serde(default)]
    pub rewritten_checkpoints: Vec<String>,
    pub gc: WorkspaceGcReport,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceRepairReport {
    pub repaired: bool,
    pub verify_before: WorkspaceVerifyReport,
    pub verify_after: WorkspaceVerifyReport,
    #[serde(default)]
    pub rewritten_checkpoints: Vec<String>,
    #[serde(default)]
    pub removed_checkpoints: Vec<String>,
    #[serde(default)]
    pub recovered_objects: Vec<String>,
    #[serde(default)]
    pub rewritten_journals: Vec<String>,
    #[serde(default)]
    pub removed_journals: Vec<String>,
    pub repaired_head: Option<String>,
    pub cleared_head: bool,
    pub gc: WorkspaceGcReport,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceInitReport {
    pub schema_version: u32,
    pub kind: String,
    pub initialized: bool,
    pub head: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceCommitReport {
    pub checkpoint_id: String,
    pub source_run_id: Option<Uuid>,
    pub compacted_journals: usize,
    pub journal_path: Option<PathBuf>,
    pub operation_journal_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceCheckpointCreateReport {
    pub checkpoint: WorkspaceCheckpoint,
    pub commit: Option<WorkspaceCommitReport>,
}

impl WorkspaceCheckpointCreateReport {
    pub fn summary(&self) -> WorkspaceCheckpointCreateSummaryReport {
        WorkspaceCheckpointCreateSummaryReport {
            schema_version: SCHEMA_VERSION,
            kind: "shadox.fs_checkpoint".to_string(),
            checkpoint: self.checkpoint.summary(),
            compact: self.commit.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceCheckpointCreateSummaryReport {
    pub schema_version: u32,
    pub kind: String,
    pub checkpoint: WorkspaceCheckpointSummary,
    pub compact: Option<WorkspaceCommitReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceMaterializeReport {
    pub checkpoint_id: String,
    pub destination: PathBuf,
    pub restored_files: usize,
    pub restored_dirs: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceStatusReport {
    pub head: Option<String>,
    pub dirty: bool,
    #[serde(default)]
    pub changes: Vec<WorkspaceChange>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceReplayReport {
    pub run_id: String,
    pub checkpoint_id: String,
    pub until_seq: Option<usize>,
    pub until_ts: Option<u128>,
    pub applied_events: usize,
    pub destination: PathBuf,
    pub restored_files: usize,
    pub restored_dirs: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceOperationReplayReport {
    pub run_id: String,
    pub base_checkpoint: String,
    pub until_seq: Option<usize>,
    pub until_ts: Option<u128>,
    pub applied_events: usize,
    pub destination: PathBuf,
    pub restored_files: usize,
    pub restored_dirs: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceOperationRecorderOutcome {
    pub workspace: PathBuf,
    pub run_id: Uuid,
    pub base_checkpoint: String,
    pub checkpoint_after: String,
    pub journal_path: PathBuf,
    pub operation_count: usize,
    pub committed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceJournalEvent {
    pub schema_version: u32,
    pub seq: usize,
    pub ts: u128,
    pub run_id: Uuid,
    pub op: WorkspaceJournalOp,
    pub path: String,
    #[serde(default)]
    pub source_path: Option<String>,
    pub base_checkpoint: String,
    pub target_checkpoint: String,
    pub before: Option<WorkspaceEntry>,
    pub after: Option<WorkspaceEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceJournalOp {
    CreateFile,
    WriteFile,
    DeletePath,
    RenamePath,
    TypeChange,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceOperationEvent {
    pub schema_version: u32,
    pub seq: usize,
    pub ts: u128,
    pub run_id: Uuid,
    pub base_checkpoint: String,
    #[serde(flatten)]
    pub op: WorkspaceOperation,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WorkspaceOperation {
    CreateFile {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<u32>,
    },
    CreateDir {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<u32>,
    },
    Write {
        path: String,
        offset: u64,
        object: String,
        len: u64,
    },
    Truncate {
        path: String,
        len: u64,
    },
    DeletePath {
        path: String,
    },
    RenamePath {
        source_path: String,
        path: String,
    },
    Chmod {
        path: String,
        readonly: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<u32>,
    },
    Fsync {
        path: String,
    },
}

pub struct WorkspaceOperationRecorder {
    store: WorkspaceStore,
    run_id: Uuid,
    base_checkpoint: String,
}

impl WorkspaceOperationRecorder {
    pub fn begin(
        root: impl AsRef<Path>,
        run_id: Uuid,
    ) -> anyhow::Result<(Self, WorkspaceCheckpoint)> {
        let store = WorkspaceStore::open(root)?;
        let checkpoint = store.create_checkpoint(
            Some(format!("operation base {run_id}")),
            Some(run_id),
            false,
        )?;
        let recorder = Self {
            store,
            run_id,
            base_checkpoint: checkpoint.checkpoint_id.clone(),
        };
        Ok((recorder, checkpoint))
    }

    pub fn from_checkpoint(
        root: impl AsRef<Path>,
        run_id: Uuid,
        base_checkpoint: impl Into<String>,
    ) -> anyhow::Result<Self> {
        let store = WorkspaceStore::open(root)?;
        let base_checkpoint = base_checkpoint.into();
        store.load_checkpoint(&base_checkpoint)?;
        Ok(Self {
            store,
            run_id,
            base_checkpoint,
        })
    }

    pub fn workspace(&self) -> &Path {
        self.store.root()
    }

    pub fn run_id(&self) -> Uuid {
        self.run_id
    }

    pub fn base_checkpoint(&self) -> &str {
        &self.base_checkpoint
    }

    pub fn record(&self, op: WorkspaceOperation) -> anyhow::Result<WorkspaceOperationEvent> {
        self.store
            .append_operation_event(self.run_id, self.base_checkpoint.clone(), op)
    }

    pub fn record_create_file(
        &self,
        path: impl Into<String>,
    ) -> anyhow::Result<WorkspaceOperationEvent> {
        self.record(WorkspaceOperation::CreateFile {
            path: path.into(),
            mode: None,
        })
    }

    pub fn record_create_file_with_mode(
        &self,
        path: impl Into<String>,
        mode: u32,
    ) -> anyhow::Result<WorkspaceOperationEvent> {
        self.record(WorkspaceOperation::CreateFile {
            path: path.into(),
            mode: Some(chmod_mode(mode)),
        })
    }

    pub fn record_create_dir(
        &self,
        path: impl Into<String>,
    ) -> anyhow::Result<WorkspaceOperationEvent> {
        self.record(WorkspaceOperation::CreateDir {
            path: path.into(),
            mode: None,
        })
    }

    pub fn record_create_dir_with_mode(
        &self,
        path: impl Into<String>,
        mode: u32,
    ) -> anyhow::Result<WorkspaceOperationEvent> {
        self.record(WorkspaceOperation::CreateDir {
            path: path.into(),
            mode: Some(chmod_mode(mode)),
        })
    }

    pub fn record_write(
        &self,
        path: impl Into<String>,
        offset: u64,
        bytes: &[u8],
    ) -> anyhow::Result<WorkspaceOperationEvent> {
        self.store.append_write_operation(
            self.run_id,
            self.base_checkpoint.clone(),
            path,
            offset,
            bytes,
        )
    }

    pub fn record_truncate(
        &self,
        path: impl Into<String>,
        len: u64,
    ) -> anyhow::Result<WorkspaceOperationEvent> {
        self.record(WorkspaceOperation::Truncate {
            path: path.into(),
            len,
        })
    }

    pub fn record_delete_path(
        &self,
        path: impl Into<String>,
    ) -> anyhow::Result<WorkspaceOperationEvent> {
        self.record(WorkspaceOperation::DeletePath { path: path.into() })
    }

    pub fn record_rename_path(
        &self,
        source_path: impl Into<String>,
        path: impl Into<String>,
    ) -> anyhow::Result<WorkspaceOperationEvent> {
        self.record(WorkspaceOperation::RenamePath {
            source_path: source_path.into(),
            path: path.into(),
        })
    }

    pub fn record_chmod(
        &self,
        path: impl Into<String>,
        mode: u32,
    ) -> anyhow::Result<WorkspaceOperationEvent> {
        let mode = chmod_mode(mode);
        self.record(WorkspaceOperation::Chmod {
            path: path.into(),
            readonly: mode & 0o222 == 0,
            mode: Some(mode),
        })
    }

    pub fn record_fsync(&self, path: impl Into<String>) -> anyhow::Result<WorkspaceOperationEvent> {
        self.record(WorkspaceOperation::Fsync { path: path.into() })
    }

    pub fn events(&self) -> anyhow::Result<Vec<WorkspaceOperationEvent>> {
        self.store.list_operation_journal(&self.run_id.to_string())
    }

    pub fn finish(self, commit: bool) -> anyhow::Result<WorkspaceOperationRecorderOutcome> {
        let checkpoint_after = self.store.create_checkpoint(
            Some(format!("operation after {}", self.run_id)),
            Some(self.run_id),
            false,
        )?;
        let run_id = self.run_id.to_string();
        let mut journal_path = self.store.operation_journal_path(&run_id);
        let operation_count = if path_exists_no_follow(&journal_path)?
            || path_exists_no_follow(&self.store.compacted_operation_journal_path(&run_id))?
        {
            self.events()?.len()
        } else {
            0
        };
        if commit {
            let report = self
                .store
                .commit_with_report(&checkpoint_after.checkpoint_id)?;
            if let Some(path) = report.operation_journal_path {
                journal_path = path;
            }
        }
        Ok(WorkspaceOperationRecorderOutcome {
            workspace: self.store.root.clone(),
            run_id: self.run_id,
            base_checkpoint: self.base_checkpoint,
            checkpoint_after: checkpoint_after.checkpoint_id,
            journal_path,
            operation_count,
            committed: commit,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VersionedRunSession {
    pub workspace: PathBuf,
    pub checkpoint_before: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VersionedRunOutcome {
    pub workspace: PathBuf,
    pub checkpoint_before: String,
    pub checkpoint_after: String,
    pub journal_path: PathBuf,
    pub changed_files: usize,
    pub changes: Vec<WorkspaceChange>,
    pub committed: bool,
    pub rolled_back: bool,
    pub rollback: Option<WorkspaceRollbackReport>,
}

pub struct WorkspaceTransaction {
    store: WorkspaceStore,
    session: Option<VersionedRunSession>,
    run_id: Uuid,
}

impl WorkspaceTransaction {
    pub fn begin(
        root: impl AsRef<Path>,
        run_id: Uuid,
    ) -> anyhow::Result<(Self, WorkspaceCheckpoint)> {
        let (store, session, checkpoint) = WorkspaceStore::begin_run(root, run_id)?;
        Ok((
            Self {
                store,
                session: Some(session),
                run_id,
            },
            checkpoint,
        ))
    }

    pub fn workspace(&self) -> &Path {
        self.store.root()
    }

    pub fn checkpoint_before(&self) -> Option<&str> {
        self.session
            .as_ref()
            .map(|session| session.checkpoint_before.as_str())
    }

    pub fn finish(
        mut self,
        command_succeeded: bool,
        rollback_on_failure: bool,
        commit_on_success: bool,
    ) -> anyhow::Result<VersionedRunOutcome> {
        let session = self
            .session
            .take()
            .ok_or_else(|| anyhow::anyhow!("workspace transaction was already finished"))?;
        self.store.finish_run(
            session,
            self.run_id,
            command_succeeded,
            rollback_on_failure,
            commit_on_success,
        )
    }

    pub fn into_parts(mut self) -> anyhow::Result<(WorkspaceStore, VersionedRunSession, Uuid)> {
        let session = self
            .session
            .take()
            .ok_or_else(|| anyhow::anyhow!("workspace transaction was already finished"))?;
        Ok((self.store, session, self.run_id))
    }
}

pub struct WorkspaceStore {
    root: PathBuf,
    store: PathBuf,
    lock: Option<WorkspaceLock>,
    /// In-memory operation-journal sequence counters, keyed by run id, so an
    /// append never has to read or rewrite the growing journal. Seeded lazily
    /// from the on-disk journal the first time a run is appended to.
    operation_seq_cache: Mutex<HashMap<String, (usize, String)>>,
}

/// Process-wide registry of held workspace locks, keyed by canonical store path.
/// The flock on the lock file serializes access *across processes*; this registry
/// makes the lock *shared within a single process* so cooperative users — for
/// example a run's snapshot-diff transaction and its FUSE operation recorder —
/// can both open the same workspace. The flock is acquired by the first opener in
/// the process and released when the last holder drops.
fn workspace_lock_registry() -> &'static Mutex<HashMap<PathBuf, Arc<File>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<File>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

struct WorkspaceLock {
    key: PathBuf,
    file: Arc<File>,
}

impl WorkspaceLock {
    fn acquire(store: &Path) -> anyhow::Result<Self> {
        let path = store.join(LOCK_FILE);
        let key = fs::canonicalize(store).unwrap_or_else(|_| store.to_path_buf());
        ensure_lock_file_installable(&path)?;
        let mut registry = workspace_lock_registry()
            .lock()
            .expect("workspace lock registry poisoned");
        if let Some(file) = registry.get(&key) {
            // Same process already holds this workspace; share the flock.
            return Ok(Self {
                key,
                file: Arc::clone(file),
            });
        }
        let file = open_lock_file(&path)
            .with_context(|| format!("failed to open workspace lock {}", path.display()))?;
        file.try_lock_exclusive().with_context(|| {
            format!(
                "workspace is already locked by another shadox process: {}",
                path.display()
            )
        })?;
        let file = Arc::new(file);
        registry.insert(key.clone(), Arc::clone(&file));
        Ok(Self { key, file })
    }
}

#[cfg(target_os = "linux")]
fn open_lock_file(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(not(target_os = "linux"))]
fn open_lock_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

fn ensure_lock_file_installable(path: &Path) -> anyhow::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(anyhow::anyhow!(
            "workspace metadata lock is not a regular file: {}",
            path.display()
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotADirectory => Err(anyhow::anyhow!(
            "workspace metadata lock parent is not a directory: {}",
            path.display()
        )),
        Err(err) => Err(err.into()),
    }
}

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        let mut registry = workspace_lock_registry()
            .lock()
            .expect("workspace lock registry poisoned");
        // self.file holds one strong reference and the registry holds another.
        // When we are the last user (only those two remain), drop the registry
        // entry so its Arc — and with it the file descriptor and flock — is
        // released. self.file then drops for the final reference.
        if Arc::strong_count(&self.file) <= 2 {
            registry.remove(&self.key);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JournalKind {
    Run,
    Operation,
}

enum ObjectReadError {
    Missing,
    NotFile,
    Io(anyhow::Error),
}

impl WorkspaceStore {
    pub fn open(root: impl AsRef<Path>) -> anyhow::Result<Self> {
        let root = normalize_root(root.as_ref())?;
        let store = root.join(STORE_DIR);
        ensure_metadata_store_directories(&root, &store)?;
        let lock = Some(WorkspaceLock::acquire(&store)?);
        Ok(Self {
            root,
            store,
            lock,
            operation_seq_cache: Mutex::new(HashMap::new()),
        })
    }

    pub fn open_read_only(root: impl AsRef<Path>) -> anyhow::Result<Self> {
        let root = normalize_existing_root(root.as_ref())?;
        let store = root.join(STORE_DIR);
        validate_metadata_store_root(&root, &store)?;
        Ok(Self {
            root,
            store,
            lock: None,
            operation_seq_cache: Mutex::new(HashMap::new()),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn ensure_mutable(&self) -> anyhow::Result<()> {
        if self.lock.is_some() {
            Ok(())
        } else {
            Err(anyhow::anyhow!(
                "workspace store was opened read-only; reopen with WorkspaceStore::open for mutating operations"
            ))
        }
    }

    pub fn init_report(&self) -> anyhow::Result<WorkspaceInitReport> {
        Ok(WorkspaceInitReport {
            schema_version: SCHEMA_VERSION,
            kind: "shadox.fs_init".to_string(),
            initialized: true,
            head: self.head()?,
        })
    }

    pub fn create_checkpoint(
        &self,
        message: Option<String>,
        source_run_id: Option<Uuid>,
        update_head: bool,
    ) -> anyhow::Result<WorkspaceCheckpoint> {
        self.ensure_mutable()?;
        let checkpoint_id = new_checkpoint_id();
        let parent = self.head()?;
        let entries = self.snapshot_entries()?;
        let checkpoint = WorkspaceCheckpoint {
            checkpoint_id: checkpoint_id.clone(),
            parent,
            created_at: epoch_millis(),
            message,
            source_run_id,
            root: self.root.clone(),
            entries,
        };
        self.write_checkpoint(&checkpoint)?;
        if update_head {
            self.commit(&checkpoint_id)?;
        }
        Ok(checkpoint)
    }

    pub fn create_checkpoint_with_commit_report(
        &self,
        message: Option<String>,
        source_run_id: Option<Uuid>,
    ) -> anyhow::Result<WorkspaceCheckpointCreateReport> {
        let commit_after_create = source_run_id.is_some();
        let checkpoint = self.create_checkpoint(message, source_run_id, !commit_after_create)?;
        let commit = commit_after_create
            .then(|| self.commit_with_report(&checkpoint.checkpoint_id))
            .transpose()?;
        Ok(WorkspaceCheckpointCreateReport { checkpoint, commit })
    }

    pub fn load_checkpoint(&self, checkpoint_id: &str) -> anyhow::Result<WorkspaceCheckpoint> {
        validate_store_file_stem("checkpoint id", checkpoint_id)?;
        let path = self.checkpoint_path(checkpoint_id);
        let text = read_regular_file_to_string(&path)
            .map_err(|err| anyhow::anyhow!("failed to read checkpoint {checkpoint_id}: {err}"))?;
        let checkpoint = serde_json::from_str(&text)
            .map_err(|err| anyhow::anyhow!("failed to parse checkpoint {checkpoint_id}: {err}"))?;
        validate_checkpoint(&checkpoint)?;
        validate_checkpoint_file_id(checkpoint_id, &checkpoint)?;
        Ok(checkpoint)
    }

    pub fn diff_checkpoints(&self, from: &str, to: &str) -> anyhow::Result<WorkspaceDiff> {
        let from_checkpoint = self.load_checkpoint(from)?;
        let to_checkpoint = self.load_checkpoint(to)?;
        Ok(diff_manifests(&from_checkpoint, &to_checkpoint))
    }

    pub fn rollback(&self, checkpoint_id: &str) -> anyhow::Result<WorkspaceRollbackReport> {
        self.ensure_mutable()?;
        let checkpoint = self.load_checkpoint(checkpoint_id)?;
        self.validate_checkpoint_objects(&checkpoint)?;
        self.ensure_head_ref_installable()?;
        // Mark the intent before any live-workspace mutation so a crash leaves a
        // detectable signal. Rollback is idempotent, so re-running it (or
        // repair) completes the recovery and clears the marker.
        self.write_rollback_marker(checkpoint_id)?;
        let current_paths = self.snapshot_existing_paths()?;
        let target_paths = checkpoint.entries.keys().cloned().collect::<BTreeSet<_>>();
        let mut removed_paths = 0;

        let mut removable = current_paths
            .into_iter()
            .filter(|path| !target_paths.contains(path))
            .collect::<Vec<_>>();
        removable.sort_by_key(|path| std::cmp::Reverse(path_depth(path)));
        for relative in removable {
            let path = self.root.join(relative_path(&relative));
            if remove_workspace_path(&path)? {
                removed_paths += 1;
            }
        }

        let mut dirs = checkpoint
            .entries
            .iter()
            .filter_map(|(path, entry)| {
                matches!(entry, WorkspaceEntry::Directory).then_some(path.clone())
            })
            .collect::<Vec<_>>();
        dirs.sort_by_key(|path| path_depth(path));
        for relative in &dirs {
            let destination = checked_restore_target_path(&self.root, relative)?;
            remove_non_dir_restore_target(&destination)?;
            create_dir_all_with_default_permissions(&destination)?;
        }

        let mut restored_files = 0;
        for (relative, entry) in &checkpoint.entries {
            let WorkspaceEntry::File {
                size,
                object,
                readonly,
                ..
            } = entry
            else {
                continue;
            };
            let destination = checked_restore_target_path(&self.root, relative)?;
            self.restore_object_to_path(object, *size, *readonly, &destination)?;
            restored_files += 1;
        }

        self.write_head_ref(checkpoint_id)?;
        // Best-effort: HEAD is already authoritative, so a failure to clear the
        // marker must not turn a completed rollback into an error. A leftover
        // marker just makes verify report an interrupt that re-running rollback
        // or repair will clear.
        let _ = self.clear_rollback_marker();

        Ok(WorkspaceRollbackReport {
            checkpoint_id: checkpoint_id.to_string(),
            restored_files,
            restored_dirs: dirs.len(),
            removed_paths,
        })
    }

    pub fn materialize(
        &self,
        checkpoint_id: &str,
        destination: impl AsRef<Path>,
        force: bool,
    ) -> anyhow::Result<WorkspaceMaterializeReport> {
        self.materialize_with_destination_policy(checkpoint_id, destination, force, true)
    }

    fn materialize_with_destination_policy(
        &self,
        checkpoint_id: &str,
        destination: impl AsRef<Path>,
        force: bool,
        protect_destination: bool,
    ) -> anyhow::Result<WorkspaceMaterializeReport> {
        let checkpoint = self.load_checkpoint(checkpoint_id)?;
        self.validate_checkpoint_objects(&checkpoint)?;
        let destination = if protect_destination {
            self.validate_external_destination(destination.as_ref())?
        } else {
            destination.as_ref().to_path_buf()
        };
        prepare_destination_dir(&destination, force)?;
        let (restored_files, restored_dirs) =
            self.write_checkpoint_to_root(&checkpoint, &destination)?;
        Ok(WorkspaceMaterializeReport {
            checkpoint_id: checkpoint_id.to_string(),
            destination: fs::canonicalize(&destination)?,
            restored_files,
            restored_dirs,
        })
    }

    pub fn status(&self) -> anyhow::Result<WorkspaceStatusReport> {
        let Some(head) = self.head()? else {
            return Ok(WorkspaceStatusReport {
                head: None,
                dirty: false,
                changes: Vec::new(),
            });
        };
        let head_checkpoint = self.load_checkpoint(&head)?;
        let current = WorkspaceCheckpoint {
            checkpoint_id: "workspace".to_string(),
            parent: Some(head.clone()),
            created_at: epoch_millis(),
            message: Some("current workspace".to_string()),
            source_run_id: None,
            root: self.root.clone(),
            entries: self.snapshot_entries_without_objects()?,
        };
        let diff = diff_manifests(&head_checkpoint, &current);
        Ok(WorkspaceStatusReport {
            head: Some(head),
            dirty: !diff.changes.is_empty(),
            changes: diff.changes,
        })
    }

    pub fn replay_journal(
        &self,
        run_id: &str,
        until_seq: Option<usize>,
        until_ts: Option<u128>,
        destination: impl AsRef<Path>,
        force: bool,
    ) -> anyhow::Result<WorkspaceReplayReport> {
        let events = self.read_journal(run_id)?;
        let Some(first) = events.first() else {
            return Err(anyhow::anyhow!(
                "journal {run_id} has no change events to replay"
            ));
        };
        let base_checkpoint_id = first.base_checkpoint.clone();
        let source_run_id = first.run_id;
        let base = self.load_checkpoint(&base_checkpoint_id)?;
        let mut entries = base.entries.clone();
        let mut applied_events = 0;

        for event in events {
            if !journal_event_within_limit(&event, until_seq, until_ts) {
                break;
            }
            apply_journal_event(&mut entries, &event)?;
            applied_events += 1;
        }

        let replay = WorkspaceCheckpoint {
            checkpoint_id: format!(
                "{}_replay_{}",
                base.checkpoint_id,
                replay_checkpoint_suffix(until_seq, until_ts)
            ),
            parent: Some(base.checkpoint_id.clone()),
            created_at: epoch_millis(),
            message: Some(format!("replay journal {run_id}")),
            source_run_id: Some(source_run_id),
            root: self.root.clone(),
            entries,
        };
        self.validate_checkpoint_objects(&replay)?;

        let destination = self.validate_external_destination(destination.as_ref())?;
        prepare_destination_dir(&destination, force)?;
        let (restored_files, restored_dirs) =
            self.write_checkpoint_to_root(&replay, &destination)?;

        Ok(WorkspaceReplayReport {
            run_id: run_id.to_string(),
            checkpoint_id: replay.checkpoint_id,
            until_seq,
            until_ts,
            applied_events,
            destination: fs::canonicalize(&destination)?,
            restored_files,
            restored_dirs,
        })
    }

    pub fn append_operation_event(
        &self,
        run_id: Uuid,
        base_checkpoint: impl Into<String>,
        op: WorkspaceOperation,
    ) -> anyhow::Result<WorkspaceOperationEvent> {
        self.append_operation_event_fast(run_id, base_checkpoint.into(), op, None)
    }

    pub fn append_write_operation(
        &self,
        run_id: Uuid,
        base_checkpoint: impl Into<String>,
        path: impl Into<String>,
        offset: u64,
        bytes: &[u8],
    ) -> anyhow::Result<WorkspaceOperationEvent> {
        let object = content_id(bytes);
        let op = WorkspaceOperation::Write {
            path: path.into(),
            offset,
            object,
            len: bytes.len() as u64,
        };
        self.append_operation_event_fast(run_id, base_checkpoint.into(), op, Some(bytes))
    }

    /// Append an operation event in O(1): one line written via `O_APPEND` plus
    /// an fsync, with the sequence number supplied by an in-memory counter so
    /// the growing journal is never re-read or rewritten. The counter is seeded
    /// from the existing journal the first time a run is appended to in this
    /// store. The seed-append-bump sequence runs under the cache lock so
    /// concurrent appends cannot interleave or reuse a sequence number.
    fn append_operation_event_fast(
        &self,
        run_id: Uuid,
        base_checkpoint: String,
        op: WorkspaceOperation,
        store_payload: Option<&[u8]>,
    ) -> anyhow::Result<WorkspaceOperationEvent> {
        self.ensure_mutable()?;
        self.load_checkpoint(&base_checkpoint)?;
        validate_operation(&op)?;
        let run_id_string = run_id.to_string();
        if path_exists_no_follow(&self.compacted_operation_journal_path(&run_id_string))? {
            return Err(anyhow::anyhow!(
                "operation journal {run_id} is compacted and cannot be appended"
            ));
        }
        let journal_path = self.operation_journal_path(&run_id_string);
        let mut cache = self
            .operation_seq_cache
            .lock()
            .expect("operation seq cache poisoned");
        // Validate base-checkpoint consistency and reserve the sequence number
        // BEFORE storing the payload, so a rejected append leaves no object.
        let seq = self.seed_operation_seq_locked(
            &mut cache,
            &run_id_string,
            &journal_path,
            run_id,
            &base_checkpoint,
        )?;
        // Store the content-addressed payload before journaling so a failure
        // here leaves no dangling journal reference. Content addressing makes
        // this idempotent and safe across retries.
        if let Some(bytes) = store_payload {
            self.store_bytes(bytes)?;
        }
        let event = WorkspaceOperationEvent {
            schema_version: FS_OPERATION_JOURNAL_SCHEMA_VERSION,
            seq,
            ts: epoch_millis(),
            run_id,
            base_checkpoint: base_checkpoint.clone(),
            op,
        };
        append_operation_journal_line(&journal_path, &event)?;
        cache.insert(run_id_string, (seq + 1, base_checkpoint));
        Ok(event)
    }

    /// Resolve the next sequence number for a run and check base-checkpoint
    /// consistency. The warm path returns the cached counter after verifying
    /// the caller's base matches the base the journal was opened with; the cold
    /// path reads the existing journal once to seed the counter and validates
    /// that the file's first event matches the caller's run id and base
    /// checkpoint, matching the previous full-read behavior.
    fn seed_operation_seq_locked(
        &self,
        cache: &mut HashMap<String, (usize, String)>,
        run_id_string: &str,
        journal_path: &Path,
        run_id: Uuid,
        base_checkpoint: &str,
    ) -> anyhow::Result<usize> {
        if let Some((next, cached_base)) = cache.get(run_id_string) {
            if cached_base.as_str() != base_checkpoint {
                return Err(anyhow::anyhow!(
                    "operation journal {run_id} already uses base checkpoint {cached_base}"
                ));
            }
            return Ok(*next);
        }
        let next = if path_exists_no_follow(journal_path)? {
            let events = self.read_operation_journal(run_id_string)?;
            if let Some(first) = events.first() {
                if first.run_id != run_id {
                    return Err(anyhow::anyhow!(
                        "operation journal file name and event run_id do not match"
                    ));
                }
                if first.base_checkpoint != base_checkpoint {
                    return Err(anyhow::anyhow!(
                        "operation journal {run_id} already uses base checkpoint {}",
                        first.base_checkpoint
                    ));
                }
            }
            events.len() + 1
        } else {
            1
        };
        Ok(next)
    }

    /// Drop the cached sequence counter for a run, for use after maintenance
    /// operations (e.g. repair truncation) rewrite the journal out of band and
    /// would otherwise leave the counter stale.
    fn forget_operation_seq(&self, run_id_string: &str) {
        let mut cache = self
            .operation_seq_cache
            .lock()
            .expect("operation seq cache poisoned");
        cache.remove(run_id_string);
    }

    pub fn list_operation_journal(
        &self,
        run_id: &str,
    ) -> anyhow::Result<Vec<WorkspaceOperationEvent>> {
        self.read_operation_journal(run_id)
    }

    pub fn replay_operation_journal(
        &self,
        run_id: &str,
        until_seq: Option<usize>,
        until_ts: Option<u128>,
        destination: impl AsRef<Path>,
        force: bool,
    ) -> anyhow::Result<WorkspaceOperationReplayReport> {
        self.replay_operation_journal_with_destination_policy(
            run_id,
            until_seq,
            until_ts,
            destination,
            force,
            true,
        )
    }

    fn replay_operation_journal_with_destination_policy(
        &self,
        run_id: &str,
        until_seq: Option<usize>,
        until_ts: Option<u128>,
        destination: impl AsRef<Path>,
        force: bool,
        protect_destination: bool,
    ) -> anyhow::Result<WorkspaceOperationReplayReport> {
        let events = self.read_operation_journal(run_id)?;
        let Some(first) = events.first() else {
            return Err(anyhow::anyhow!(
                "operation journal {run_id} has no events to replay"
            ));
        };
        let base_checkpoint = first.base_checkpoint.clone();
        let materialized = self.materialize_with_destination_policy(
            &base_checkpoint,
            destination,
            force,
            protect_destination,
        )?;
        let mut applied_events = 0;

        for event in events {
            if !operation_event_within_limit(&event, until_seq, until_ts) {
                break;
            }
            apply_operation_event(self, &materialized.destination, &event)?;
            applied_events += 1;
        }

        Ok(WorkspaceOperationReplayReport {
            run_id: run_id.to_string(),
            base_checkpoint,
            until_seq,
            until_ts,
            applied_events,
            destination: materialized.destination,
            restored_files: materialized.restored_files,
            restored_dirs: materialized.restored_dirs,
        })
    }

    pub fn restore_operation_journal(
        &self,
        run_id: &str,
        until_seq: Option<usize>,
        until_ts: Option<u128>,
    ) -> anyhow::Result<WorkspaceOperationReplayReport> {
        self.ensure_mutable()?;
        let temp = self
            .store
            .join(RESTORE_DIR)
            .join(format!("restore_{}", Uuid::new_v4().simple()));
        let result = (|| -> anyhow::Result<WorkspaceOperationReplayReport> {
            let mut report = self.replay_operation_journal_with_destination_policy(
                run_id, until_seq, until_ts, &temp, false, false,
            )?;
            replace_workspace_from_dir(self, &temp)?;
            fs::remove_dir_all(&temp)?;
            report.destination = self.root.clone();
            Ok(report)
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(&temp);
        }
        result
    }

    pub fn commit(&self, checkpoint_id: &str) -> anyhow::Result<()> {
        self.commit_with_report(checkpoint_id).map(|_| ())
    }

    pub fn commit_with_report(&self, checkpoint_id: &str) -> anyhow::Result<WorkspaceCommitReport> {
        self.ensure_mutable()?;
        validate_store_file_stem("checkpoint id", checkpoint_id)?;
        let path = self.checkpoint_path(checkpoint_id);
        if !path_exists_no_follow(&path)? {
            return Err(anyhow::anyhow!("unknown checkpoint: {checkpoint_id}"));
        }
        let checkpoint = self.load_checkpoint(checkpoint_id)?;
        let mut compacted_journals = 0;
        let mut journal_path = None;
        let mut operation_journal_path = None;

        self.ensure_head_ref_installable()?;

        if let Some(run_id) = checkpoint.source_run_id {
            let report = self.compact_run_journals(run_id)?;
            compacted_journals = report.compacted_journals;
            journal_path = report.journal_path;
            operation_journal_path = report.operation_journal_path;
        }

        self.write_head_ref(checkpoint_id)?;

        Ok(WorkspaceCommitReport {
            checkpoint_id: checkpoint_id.to_string(),
            source_run_id: checkpoint.source_run_id,
            compacted_journals,
            journal_path,
            operation_journal_path,
        })
    }

    pub fn compact_run_journals(&self, run_id: Uuid) -> anyhow::Result<WorkspaceCommitReport> {
        let run_id_string = run_id.to_string();
        self.validate_journal_for_compaction(
            &run_id_string,
            self.journal_path(&run_id_string),
            self.compacted_journal_path(&run_id_string),
            JournalKind::Run,
        )?;
        self.validate_journal_for_compaction(
            &run_id_string,
            self.operation_journal_path(&run_id_string),
            self.compacted_operation_journal_path(&run_id_string),
            JournalKind::Operation,
        )?;
        let journal_path = self.compact_journal_file(
            self.journal_path(&run_id_string),
            self.compacted_journal_path(&run_id_string),
        )?;
        let operation_journal_path = self.compact_journal_file(
            self.operation_journal_path(&run_id_string),
            self.compacted_operation_journal_path(&run_id_string),
        )?;
        let compacted_journals =
            usize::from(journal_path.is_some()) + usize::from(operation_journal_path.is_some());
        Ok(WorkspaceCommitReport {
            checkpoint_id: String::new(),
            source_run_id: Some(run_id),
            compacted_journals,
            journal_path,
            operation_journal_path,
        })
    }

    pub fn head(&self) -> anyhow::Result<Option<String>> {
        let path = self.head_path();
        let Some(text) = read_optional_regular_file_to_string(&path)? else {
            return Ok(None);
        };
        let value = text.trim().to_string();
        if value.is_empty() {
            return Ok(None);
        }
        validate_store_file_stem("head checkpoint id", &value)?;
        Ok(Some(value))
    }

    pub fn list_checkpoints(&self) -> anyhow::Result<Vec<WorkspaceCheckpointSummary>> {
        let mut checkpoints = Vec::new();
        let checkpoint_dir = self.store.join(CHECKPOINT_DIR);
        let entries = match fs::read_dir(&checkpoint_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(checkpoints),
            Err(err) => return Err(err.into()),
        };
        for entry in entries {
            let entry = entry?;
            if entry.path().extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let path = entry.path();
            let expected = checkpoint_file_stem(&path)?;
            let text = read_regular_file_to_string(&path)?;
            let checkpoint = serde_json::from_str::<WorkspaceCheckpoint>(&text)?;
            validate_checkpoint(&checkpoint)?;
            validate_checkpoint_file_id(expected, &checkpoint)?;
            checkpoints.push(checkpoint.summary());
        }
        checkpoints.sort_by_key(|checkpoint| checkpoint.created_at);
        Ok(checkpoints)
    }

    pub fn list_journal(&self, run_id: &str) -> anyhow::Result<Vec<WorkspaceJournalEvent>> {
        self.read_journal(run_id)
    }

    pub fn verify(&self) -> anyhow::Result<WorkspaceVerifyReport> {
        let (checkpoints, mut invalid_checkpoints) = self.load_checkpoints_for_verify()?;
        let invalid_refs = self.invalid_refs_for_verify(&checkpoints);
        let invalid_journals = self.invalid_journals_for_verify(&checkpoints)?;
        let referenced = referenced_objects(&checkpoints);
        let mut missing_objects = Vec::new();
        let mut corrupt_objects = Vec::new();

        invalid_checkpoints.extend(checkpoint_parent_mismatches_for_verify(&checkpoints));
        for checkpoint in &checkpoints {
            invalid_checkpoints.extend(self.checkpoint_size_mismatches_for_verify(checkpoint)?);
        }

        for object in &referenced {
            match self.read_regular_object_bytes(object) {
                Ok(payload) if content_id(&payload) == *object => {}
                Ok(_) => corrupt_objects.push(object.clone()),
                Err(ObjectReadError::Missing) => missing_objects.push(object.clone()),
                Err(ObjectReadError::NotFile) => corrupt_objects.push(object.clone()),
                Err(ObjectReadError::Io(err)) => return Err(err),
            }
        }

        let object_count = self.valid_object_count()?;

        let mut interrupted_rollback = Vec::new();
        if let Some(target) = self.read_rollback_marker()? {
            interrupted_rollback.push(format!(
                "rollback to checkpoint {target} was interrupted; re-run `shadox fs rollback {target}` (idempotent) or `shadox fs repair` to recover"
            ));
        }

        Ok(WorkspaceVerifyReport {
            ok: invalid_checkpoints.is_empty()
                && invalid_refs.is_empty()
                && invalid_journals.is_empty()
                && missing_objects.is_empty()
                && corrupt_objects.is_empty()
                && interrupted_rollback.is_empty(),
            checkpoint_count: checkpoints.len(),
            object_count,
            invalid_checkpoints,
            invalid_refs,
            invalid_journals,
            missing_objects,
            corrupt_objects,
            interrupted_rollback,
        })
    }

    pub fn repair(&self) -> anyhow::Result<WorkspaceRepairReport> {
        self.ensure_mutable()?;
        let verify_before = self.verify()?;
        let mut rewritten_checkpoints = BTreeSet::new();
        let mut removed_checkpoints = BTreeSet::new();
        let mut recovered_objects = BTreeSet::new();
        let mut rewritten_journals = BTreeSet::new();
        let mut removed_journals = BTreeSet::new();
        let mut repaired_head = None;
        let mut cleared_head = false;

        let mut checkpoints =
            self.repair_checkpoint_files(&mut removed_checkpoints, &mut rewritten_checkpoints)?;
        self.repair_checkpoint_parent_chains(&mut checkpoints, &mut rewritten_checkpoints)?;
        self.repair_checkpoint_sizes(&mut checkpoints, &mut rewritten_checkpoints)?;

        let mut needed_objects = referenced_objects(&checkpoints);
        needed_objects.extend(self.operation_journal_write_objects()?);
        self.recover_objects_from_workspace(&needed_objects, &mut recovered_objects)?;

        self.remove_unrestorable_checkpoints(&mut checkpoints, &mut removed_checkpoints)?;
        self.repair_checkpoint_parent_chains(&mut checkpoints, &mut rewritten_checkpoints)?;
        self.repair_head_ref(&checkpoints, &mut repaired_head, &mut cleared_head)?;

        let checkpoint_ids = checkpoints
            .iter()
            .map(|checkpoint| checkpoint.checkpoint_id.as_str())
            .collect::<BTreeSet<_>>();
        self.repair_journal_directory(
            JOURNAL_DIR,
            JournalKind::Run,
            &checkpoint_ids,
            &mut rewritten_journals,
            &mut removed_journals,
        )?;
        self.repair_journal_directory(
            OPERATION_JOURNAL_DIR,
            JournalKind::Operation,
            &checkpoint_ids,
            &mut rewritten_journals,
            &mut removed_journals,
        )?;

        let gc = self.gc()?;
        let verify_after = self.verify()?;
        let repaired = !rewritten_checkpoints.is_empty()
            || !removed_checkpoints.is_empty()
            || !recovered_objects.is_empty()
            || !rewritten_journals.is_empty()
            || !removed_journals.is_empty()
            || repaired_head.is_some()
            || cleared_head
            || gc.removed_objects > 0
            || gc.removed_invalid_objects > 0
            || gc.removed_temp_files > 0;

        Ok(WorkspaceRepairReport {
            repaired,
            verify_before,
            verify_after,
            rewritten_checkpoints: rewritten_checkpoints.into_iter().collect(),
            removed_checkpoints: removed_checkpoints.into_iter().collect(),
            recovered_objects: recovered_objects.into_iter().collect(),
            rewritten_journals: rewritten_journals.into_iter().collect(),
            removed_journals: removed_journals.into_iter().collect(),
            repaired_head,
            cleared_head,
            gc,
        })
    }

    pub fn prune_checkpoints(&self, keep_last: usize) -> anyhow::Result<WorkspacePruneReport> {
        self.ensure_mutable()?;
        if keep_last == 0 {
            return Err(anyhow::anyhow!("keep_last must be greater than 0"));
        }
        let verify = self.verify()?;
        if !verify.ok {
            return Err(anyhow::anyhow!(
                "workspace store must pass verify before pruning; run shadox fs repair first"
            ));
        }

        let mut checkpoints = self.load_all_checkpoints()?;
        checkpoints.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.checkpoint_id.cmp(&right.checkpoint_id))
        });
        let parent_by_id = checkpoints
            .iter()
            .map(|checkpoint| (checkpoint.checkpoint_id.clone(), checkpoint.parent.clone()))
            .collect::<BTreeMap<_, _>>();
        let mut retain_ids = checkpoints
            .iter()
            .rev()
            .take(keep_last)
            .map(|checkpoint| checkpoint.checkpoint_id.clone())
            .collect::<BTreeSet<_>>();
        if let Some(head) = self.head()? {
            retain_ids.insert(head);
        }

        let mut retained_checkpoints = Vec::new();
        let mut removed_checkpoints = Vec::new();
        let mut rewritten_checkpoints = Vec::new();
        for mut checkpoint in checkpoints {
            if !retain_ids.contains(&checkpoint.checkpoint_id) {
                let path = self.checkpoint_path(&checkpoint.checkpoint_id);
                self.remove_metadata_path(&path)?;
                removed_checkpoints.push(checkpoint.checkpoint_id);
                continue;
            }

            let repaired_parent =
                nearest_retained_parent(&checkpoint.checkpoint_id, &parent_by_id, &retain_ids);
            if checkpoint.parent != repaired_parent {
                checkpoint.parent = repaired_parent;
                self.write_checkpoint(&checkpoint)?;
                rewritten_checkpoints.push(checkpoint.checkpoint_id.clone());
            }
            retained_checkpoints.push(checkpoint.checkpoint_id);
        }
        retained_checkpoints.sort();
        removed_checkpoints.sort();
        rewritten_checkpoints.sort();

        let gc = self.gc()?;
        Ok(WorkspacePruneReport {
            keep_last,
            retained_checkpoints,
            removed_checkpoints,
            rewritten_checkpoints,
            gc,
        })
    }

    pub fn gc(&self) -> anyhow::Result<WorkspaceGcReport> {
        self.ensure_mutable()?;
        let checkpoints = self.load_all_checkpoints()?;
        let mut referenced = referenced_objects(&checkpoints);
        // An object may be referenced only by an uncommitted operation journal
        // (e.g. an in-flight FUSE session). Keep those too, or GC could delete
        // payload objects still needed for op-replay/restore.
        referenced.extend(self.operation_journal_write_objects()?);
        let mut removed_objects = 0;
        let mut removed_bytes = 0;
        let mut removed_invalid_objects = 0;

        for entry in fs::read_dir(self.store.join(OBJECT_DIR))? {
            let entry = entry?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if !metadata.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if validate_content_id(name).is_err() {
                if is_shadox_temp_file_name(name) {
                    continue;
                }
                let len = metadata.len();
                fs::remove_file(path)?;
                removed_invalid_objects += 1;
                removed_bytes += len;
                continue;
            }
            if referenced.contains(name) {
                continue;
            }
            let len = metadata.len();
            fs::remove_file(path)?;
            removed_objects += 1;
            removed_bytes += len;
        }
        let (removed_temp_files, removed_temp_bytes) = self.remove_stale_temp_files()?;

        Ok(WorkspaceGcReport {
            referenced_objects: referenced.len(),
            removed_objects,
            removed_bytes,
            removed_invalid_objects,
            removed_temp_files,
            removed_temp_bytes,
        })
    }

    pub fn begin_run(
        root: impl AsRef<Path>,
        run_id: Uuid,
    ) -> anyhow::Result<(Self, VersionedRunSession, WorkspaceCheckpoint)> {
        let store = Self::open(root)?;
        let checkpoint =
            store.create_checkpoint(Some(format!("before run {run_id}")), Some(run_id), false)?;
        let session = VersionedRunSession {
            workspace: store.root.clone(),
            checkpoint_before: checkpoint.checkpoint_id.clone(),
        };
        Ok((store, session, checkpoint))
    }

    pub fn finish_run(
        &self,
        session: VersionedRunSession,
        run_id: Uuid,
        command_succeeded: bool,
        rollback_on_failure: bool,
        commit_on_success: bool,
    ) -> anyhow::Result<VersionedRunOutcome> {
        let after =
            self.create_checkpoint(Some(format!("after run {run_id}")), Some(run_id), false)?;
        let diff = self.diff_checkpoints(&session.checkpoint_before, &after.checkpoint_id)?;
        let journal_path = self.write_journal(run_id, &diff)?;
        let mut journal_path = journal_path;

        let committed = command_succeeded && commit_on_success;
        if committed {
            let report = self.commit_with_report(&after.checkpoint_id)?;
            if let Some(path) = report.journal_path {
                journal_path = path;
            }
        }

        let rolled_back = !command_succeeded && rollback_on_failure;
        let rollback = if rolled_back {
            Some(self.rollback(&session.checkpoint_before)?)
        } else {
            None
        };

        Ok(VersionedRunOutcome {
            workspace: self.root.clone(),
            checkpoint_before: session.checkpoint_before,
            checkpoint_after: after.checkpoint_id,
            journal_path,
            changed_files: diff
                .changes
                .iter()
                .filter(|change| !matches!(change.after, Some(WorkspaceEntry::Directory)))
                .count(),
            changes: diff.changes,
            committed,
            rolled_back,
            rollback,
        })
    }

    fn snapshot_entries(&self) -> anyhow::Result<BTreeMap<String, WorkspaceEntry>> {
        let mut entries = BTreeMap::new();
        self.walk_entries(&self.root, true, &mut entries)?;
        Ok(entries)
    }

    fn snapshot_entries_without_objects(&self) -> anyhow::Result<BTreeMap<String, WorkspaceEntry>> {
        let mut entries = BTreeMap::new();
        self.walk_entries(&self.root, false, &mut entries)?;
        Ok(entries)
    }

    fn snapshot_existing_paths(&self) -> anyhow::Result<Vec<String>> {
        let mut paths = Vec::new();
        self.walk_existing_paths(&self.root, &mut paths)?;
        Ok(paths)
    }

    fn walk_entries(
        &self,
        dir: &Path,
        store_objects: bool,
        entries: &mut BTreeMap<String, WorkspaceEntry>,
    ) -> anyhow::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let relative = relative_string(&self.root, &path)?;
            if should_ignore(&relative) {
                continue;
            }
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                entries.insert(relative.clone(), WorkspaceEntry::Directory);
                self.walk_entries(&path, store_objects, entries)?;
            } else if metadata.is_file() {
                let object = if store_objects {
                    self.store_object(&path)?
                } else {
                    file_fingerprint(&path)?
                };
                entries.insert(
                    relative,
                    WorkspaceEntry::File {
                        size: metadata.len(),
                        hash: object.clone(),
                        object,
                        readonly: metadata.permissions().readonly(),
                    },
                );
            } else {
                return Err(anyhow::anyhow!(
                    "unsupported workspace file type: {}",
                    path.display()
                ));
            }
        }
        Ok(())
    }

    fn walk_existing_paths(&self, dir: &Path, paths: &mut Vec<String>) -> anyhow::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let relative = relative_string(&self.root, &path)?;
            if should_ignore(&relative) {
                continue;
            }
            let metadata = fs::symlink_metadata(&path)?;
            paths.push(relative);
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                self.walk_existing_paths(&path, paths)?;
            }
        }
        Ok(())
    }

    fn store_object(&self, path: &Path) -> anyhow::Result<String> {
        let mut file = File::open(path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        self.store_bytes(&bytes)
    }

    fn store_bytes(&self, bytes: &[u8]) -> anyhow::Result<String> {
        let object = content_id(bytes);
        let object_path = self.object_path(&object);
        match self.read_regular_object_bytes(&object) {
            Ok(existing) => {
                if content_id(&existing) == object {
                    return Ok(object);
                }
            }
            Err(ObjectReadError::Missing) => {}
            Err(ObjectReadError::NotFile) => {
                remove_workspace_path(&object_path)?;
            }
            Err(ObjectReadError::Io(err)) => {
                return Err(anyhow::anyhow!("failed to read object {object}: {err}"));
            }
        }
        atomic_write(&object_path, bytes)?;
        Ok(object)
    }

    fn restore_object_to_path(
        &self,
        object: &str,
        size: u64,
        readonly: bool,
        destination: &Path,
    ) -> anyhow::Result<()> {
        let payload = self.read_object_payload(object, size)?;
        remove_non_file_restore_target(destination)?;
        atomic_write(destination, &payload)?;
        let mut permissions = fs::metadata(destination)?.permissions();
        permissions.set_readonly(readonly);
        fs::set_permissions(destination, permissions)?;
        Ok(())
    }

    fn read_object_payload(&self, object: &str, expected_len: u64) -> anyhow::Result<Vec<u8>> {
        validate_content_id(object)?;
        let payload = self
            .read_regular_object_bytes(object)
            .map_err(|err| match err {
                ObjectReadError::Missing => {
                    anyhow::anyhow!("failed to read object {object}: not found")
                }
                ObjectReadError::NotFile => {
                    anyhow::anyhow!("corrupt object content: {object} is not a regular file")
                }
                ObjectReadError::Io(err) => {
                    anyhow::anyhow!("failed to read object {object}: {err}")
                }
            })?;
        if content_id(&payload) != object {
            return Err(anyhow::anyhow!("corrupt object content: {object}"));
        }
        if payload.len() as u64 != expected_len {
            return Err(anyhow::anyhow!(
                "object {object} size mismatch: expected {}, found {}",
                expected_len,
                payload.len()
            ));
        }
        Ok(payload)
    }

    fn read_regular_object_bytes(&self, object: &str) -> Result<Vec<u8>, ObjectReadError> {
        let path = self.object_path(object);
        let metadata = fs::symlink_metadata(&path).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                ObjectReadError::Missing
            } else {
                ObjectReadError::Io(err.into())
            }
        })?;
        if !metadata.is_file() {
            return Err(ObjectReadError::NotFile);
        }
        fs::read(path).map_err(|err| ObjectReadError::Io(err.into()))
    }

    fn validate_checkpoint_objects(&self, checkpoint: &WorkspaceCheckpoint) -> anyhow::Result<()> {
        for entry in checkpoint.entries.values() {
            if let WorkspaceEntry::File { size, object, .. } = entry {
                self.read_object_payload(object, *size)?;
            }
        }
        Ok(())
    }

    fn invalid_refs_for_verify(&self, checkpoints: &[WorkspaceCheckpoint]) -> Vec<String> {
        let head_path = self.head_path();
        let text = match read_optional_regular_file_to_string(&head_path) {
            Ok(Some(text)) => text,
            Ok(None) => return Vec::new(),
            Err(err) => return vec![format!("head: failed to read ref: {err}")],
        };
        let head = text.trim();
        if head.is_empty() {
            return Vec::new();
        }
        if let Err(err) = validate_store_file_stem("head checkpoint id", head) {
            return vec![format!("head: {err}")];
        }
        if !checkpoints
            .iter()
            .any(|checkpoint| checkpoint.checkpoint_id == head)
        {
            return vec![format!("head: missing checkpoint {head}")];
        }
        Vec::new()
    }

    fn invalid_journals_for_verify(
        &self,
        checkpoints: &[WorkspaceCheckpoint],
    ) -> anyhow::Result<Vec<String>> {
        let checkpoint_ids = checkpoints
            .iter()
            .map(|checkpoint| checkpoint.checkpoint_id.as_str())
            .collect::<BTreeSet<_>>();
        let mut invalid = Vec::new();
        invalid.extend(self.journal_conflicts_for_verify(JOURNAL_DIR)?);
        invalid.extend(self.journal_conflicts_for_verify(OPERATION_JOURNAL_DIR)?);
        for path in self.journal_files_for_verify(JOURNAL_DIR)? {
            invalid.extend(self.run_journal_errors_for_verify(&path, &checkpoint_ids)?);
        }
        for path in self.journal_files_for_verify(OPERATION_JOURNAL_DIR)? {
            invalid.extend(self.operation_journal_errors_for_verify(&path, &checkpoint_ids)?);
        }
        Ok(invalid)
    }

    fn journal_files_for_verify(&self, dir_name: &str) -> anyhow::Result<Vec<PathBuf>> {
        let mut paths = Vec::new();
        for dir in [
            self.store.join(dir_name),
            self.store.join(dir_name).join(COMPACTED_DIR),
        ] {
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            };
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                if path.extension().and_then(|value| value.to_str()) == Some("jsonl") {
                    paths.push(path);
                }
            }
        }
        paths.sort();
        Ok(paths)
    }

    fn journal_conflicts_for_verify(&self, dir_name: &str) -> anyhow::Result<Vec<String>> {
        let active_dir = self.store.join(dir_name);
        let compacted_dir = active_dir.join(COMPACTED_DIR);
        let mut invalid = Vec::new();
        let entries = match fs::read_dir(&active_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(invalid),
            Err(err) => return Err(err.into()),
        };
        for entry in entries {
            let entry = entry?;
            let active = entry.path();
            if active.extension().and_then(|value| value.to_str()) != Some("jsonl") {
                continue;
            }
            let compacted = compacted_dir.join(entry.file_name());
            if !path_exists_no_follow(&compacted)? {
                continue;
            }
            let active_bytes = match read_regular_file_bytes(&active) {
                Ok(bytes) => bytes,
                Err(err) => {
                    invalid.push(format!("{}: {err}", self.store_relative_label(&active)));
                    continue;
                }
            };
            let compacted_bytes = match read_regular_file_bytes(&compacted) {
                Ok(bytes) => bytes,
                Err(err) => {
                    invalid.push(format!("{}: {err}", self.store_relative_label(&compacted)));
                    continue;
                }
            };
            if active_bytes != compacted_bytes {
                invalid.push(format!(
                    "{} and {} conflict",
                    self.store_relative_label(&active),
                    self.store_relative_label(&compacted)
                ));
            }
        }
        Ok(invalid)
    }

    fn run_journal_errors_for_verify(
        &self,
        path: &Path,
        checkpoint_ids: &BTreeSet<&str>,
    ) -> anyhow::Result<Vec<String>> {
        let label = self.store_relative_label(path);
        let run_id = match journal_file_stem(path) {
            Ok(run_id) => run_id.to_string(),
            Err(err) => return Ok(vec![format!("{label}: {err}")]),
        };
        if let Err(err) = validate_store_file_stem("journal run id", &run_id) {
            return Ok(vec![format!("{label}: {err}")]);
        }
        let events = match self.read_journal_path(&run_id, path) {
            Ok(events) => events,
            Err(err) => return Ok(vec![format!("{label}: {err}")]),
        };
        let mut invalid = Vec::new();
        for event in events {
            if !checkpoint_ids.contains(event.base_checkpoint.as_str()) {
                invalid.push(format!(
                    "{label}: missing base checkpoint {} at seq {}",
                    event.base_checkpoint, event.seq
                ));
            }
            if !checkpoint_ids.contains(event.target_checkpoint.as_str()) {
                invalid.push(format!(
                    "{label}: missing target checkpoint {} at seq {}",
                    event.target_checkpoint, event.seq
                ));
            }
        }
        Ok(invalid)
    }

    fn operation_journal_errors_for_verify(
        &self,
        path: &Path,
        checkpoint_ids: &BTreeSet<&str>,
    ) -> anyhow::Result<Vec<String>> {
        let label = self.store_relative_label(path);
        let run_id = match journal_file_stem(path) {
            Ok(run_id) => run_id.to_string(),
            Err(err) => return Ok(vec![format!("{label}: {err}")]),
        };
        if let Err(err) = validate_store_file_stem("operation journal run id", &run_id) {
            return Ok(vec![format!("{label}: {err}")]);
        }
        let events = match self.read_operation_journal_path(&run_id, path) {
            Ok(events) => events,
            Err(err) => return Ok(vec![format!("{label}: {err}")]),
        };
        let mut invalid = Vec::new();
        for event in events {
            if !checkpoint_ids.contains(event.base_checkpoint.as_str()) {
                invalid.push(format!(
                    "{label}: missing base checkpoint {} at seq {}",
                    event.base_checkpoint, event.seq
                ));
            }
            if let WorkspaceOperation::Write { object, len, .. } = &event.op
                && let Err(err) = self.read_object_payload(object, *len)
            {
                invalid.push(format!(
                    "{label}: invalid write object {object} at seq {}: {err}",
                    event.seq
                ));
            }
        }
        Ok(invalid)
    }

    fn checkpoint_size_mismatches_for_verify(
        &self,
        checkpoint: &WorkspaceCheckpoint,
    ) -> anyhow::Result<Vec<String>> {
        let mut mismatches = Vec::new();
        for (relative, entry) in &checkpoint.entries {
            let WorkspaceEntry::File { size, object, .. } = entry else {
                continue;
            };
            match self.read_regular_object_bytes(object) {
                Ok(payload) if content_id(&payload) == *object => {
                    if payload.len() as u64 != *size {
                        mismatches.push(format!(
                            "{}: file {relative} size mismatch for object {object}: expected {}, found {}",
                            checkpoint.checkpoint_id,
                            size,
                            payload.len()
                        ));
                    }
                }
                Ok(_) | Err(ObjectReadError::Missing | ObjectReadError::NotFile) => {}
                Err(ObjectReadError::Io(err)) => return Err(err),
            }
        }
        Ok(mismatches)
    }

    fn write_checkpoint(&self, checkpoint: &WorkspaceCheckpoint) -> anyhow::Result<()> {
        let path = self.checkpoint_path(&checkpoint.checkpoint_id);
        let mut contents = serde_json::to_vec_pretty(checkpoint)?;
        contents.push(b'\n');
        atomic_write(&path, &contents)
    }

    fn write_checkpoint_to_root(
        &self,
        checkpoint: &WorkspaceCheckpoint,
        root: &Path,
    ) -> anyhow::Result<(usize, usize)> {
        let mut dirs = checkpoint
            .entries
            .iter()
            .filter_map(|(path, entry)| {
                matches!(entry, WorkspaceEntry::Directory).then_some(path.clone())
            })
            .collect::<Vec<_>>();
        dirs.sort_by_key(|path| path_depth(path));
        for relative in &dirs {
            let destination = checked_restore_target_path(root, relative)?;
            remove_non_dir_restore_target(&destination)?;
            create_dir_all_with_default_permissions(&destination)?;
        }

        let mut restored_files = 0;
        for (relative, entry) in &checkpoint.entries {
            let WorkspaceEntry::File {
                size,
                object,
                readonly,
                ..
            } = entry
            else {
                continue;
            };
            let destination = checked_restore_target_path(root, relative)?;
            self.restore_object_to_path(object, *size, *readonly, &destination)?;
            restored_files += 1;
        }

        Ok((restored_files, dirs.len()))
    }

    fn write_journal(&self, run_id: Uuid, diff: &WorkspaceDiff) -> anyhow::Result<PathBuf> {
        let path = self.journal_path(&run_id.to_string());
        let mut contents = Vec::new();
        for (index, change) in diff.changes.iter().enumerate() {
            let event = WorkspaceJournalEvent {
                schema_version: FS_JOURNAL_SCHEMA_VERSION,
                seq: index + 1,
                ts: epoch_millis(),
                run_id,
                op: WorkspaceJournalOp::from(&change.kind),
                path: change.path.clone(),
                source_path: change.source_path.clone(),
                base_checkpoint: diff.from.clone(),
                target_checkpoint: diff.to.clone(),
                before: change.before.clone(),
                after: change.after.clone(),
            };
            let event = serde_json::json!({
                "seq": index + 1,
                "schema_version": event.schema_version,
                "ts": event.ts,
                "run_id": event.run_id,
                "op": event.op,
                "path": event.path,
                "source_path": event.source_path,
                "base_checkpoint": event.base_checkpoint,
                "target_checkpoint": event.target_checkpoint,
                "before": event.before,
                "after": event.after,
            });
            serde_json::to_writer(&mut contents, &event)?;
            contents.write_all(b"\n")?;
        }
        atomic_write(&path, &contents)?;
        Ok(path)
    }

    fn checkpoint_path(&self, checkpoint_id: &str) -> PathBuf {
        self.store
            .join(CHECKPOINT_DIR)
            .join(format!("{checkpoint_id}.json"))
    }

    fn object_path(&self, object: &str) -> PathBuf {
        self.store.join(OBJECT_DIR).join(object)
    }

    fn journal_path(&self, run_id: &str) -> PathBuf {
        self.store.join(JOURNAL_DIR).join(format!("{run_id}.jsonl"))
    }

    fn compacted_journal_path(&self, run_id: &str) -> PathBuf {
        self.store
            .join(JOURNAL_DIR)
            .join(COMPACTED_DIR)
            .join(format!("{run_id}.jsonl"))
    }

    fn operation_journal_path(&self, run_id: &str) -> PathBuf {
        self.store
            .join(OPERATION_JOURNAL_DIR)
            .join(format!("{run_id}.jsonl"))
    }

    fn compacted_operation_journal_path(&self, run_id: &str) -> PathBuf {
        self.store
            .join(OPERATION_JOURNAL_DIR)
            .join(COMPACTED_DIR)
            .join(format!("{run_id}.jsonl"))
    }

    fn write_head_ref(&self, checkpoint_id: &str) -> anyhow::Result<()> {
        validate_store_file_stem("checkpoint id", checkpoint_id)?;
        let path = self.checkpoint_path(checkpoint_id);
        if !path_exists_no_follow(&path)? {
            return Err(anyhow::anyhow!("unknown checkpoint: {checkpoint_id}"));
        }
        self.load_checkpoint(checkpoint_id)?;
        self.ensure_head_ref_installable()?;
        atomic_write(&self.head_path(), format!("{checkpoint_id}\n").as_bytes())
    }

    fn ensure_head_ref_installable(&self) -> anyhow::Result<()> {
        let path = self.head_path();
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => Ok(()),
            Ok(_) => Err(anyhow::anyhow!(
                "workspace metadata head ref is not a regular file: {}",
                path.display()
            )),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotADirectory => Err(anyhow::anyhow!(
                "workspace metadata head ref parent is not a directory: {}",
                path.display()
            )),
            Err(err) => Err(err.into()),
        }
    }

    fn compact_journal_file(
        &self,
        active: PathBuf,
        compacted: PathBuf,
    ) -> anyhow::Result<Option<PathBuf>> {
        if path_exists_no_follow(&active)? {
            if let Some(parent) = compacted.parent() {
                fs::create_dir_all(parent)?;
            }
            if path_exists_no_follow(&compacted)? {
                let active_bytes = read_regular_file_bytes(&active)?;
                let compacted_bytes = read_regular_file_bytes(&compacted)?;
                if active_bytes != compacted_bytes {
                    return Err(anyhow::anyhow!(
                        "active and compacted journal conflict: {} and {}",
                        active.display(),
                        compacted.display()
                    ));
                }
                fs::remove_file(&active)?;
                sync_parent_dir(&active)?;
                return Ok(Some(compacted));
            }
            fs::rename(&active, &compacted)?;
            sync_parent_dir(&active)?;
            sync_parent_dir(&compacted)?;
            Ok(Some(compacted))
        } else if path_exists_no_follow(&compacted)? {
            Ok(Some(compacted))
        } else {
            Ok(None)
        }
    }

    fn validate_journal_for_compaction(
        &self,
        run_id: &str,
        active: PathBuf,
        compacted: PathBuf,
        kind: JournalKind,
    ) -> anyhow::Result<()> {
        match kind {
            JournalKind::Run => {
                if path_exists_no_follow(&active)? {
                    self.read_journal_path(run_id, &active)?;
                }
                if path_exists_no_follow(&compacted)? {
                    self.read_journal_path(run_id, &compacted)?;
                }
            }
            JournalKind::Operation => {
                if path_exists_no_follow(&active)? {
                    self.read_operation_journal_path(run_id, &active)?;
                }
                if path_exists_no_follow(&compacted)? {
                    self.read_operation_journal_path(run_id, &compacted)?;
                }
            }
        }
        Ok(())
    }

    fn head_path(&self) -> PathBuf {
        self.store.join(REF_DIR).join(HEAD_REF)
    }

    fn rollback_marker_path(&self) -> PathBuf {
        self.store.join(REF_DIR).join(ROLLBACK_MARKER)
    }

    /// Record the target checkpoint before mutating the live workspace so an
    /// interrupted rollback is detectable. Rollback is idempotent, so finding
    /// a stale marker just means a prior attempt did not finish.
    fn write_rollback_marker(&self, checkpoint_id: &str) -> anyhow::Result<()> {
        atomic_write(
            &self.rollback_marker_path(),
            format!("{checkpoint_id}\n").as_bytes(),
        )
    }

    fn clear_rollback_marker(&self) -> anyhow::Result<()> {
        match fs::remove_file(self.rollback_marker_path()) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    fn read_rollback_marker(&self) -> anyhow::Result<Option<String>> {
        let Some(text) = read_optional_regular_file_to_string(&self.rollback_marker_path())? else {
            return Ok(None);
        };
        let value = text.trim().to_string();
        if value.is_empty() {
            return Ok(None);
        }
        Ok(Some(value))
    }

    fn valid_object_count(&self) -> anyhow::Result<usize> {
        let object_dir = self.store.join(OBJECT_DIR);
        let entries = match fs::read_dir(&object_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err.into()),
        };
        Ok(entries
            .filter_map(Result::ok)
            .filter(|entry| {
                fs::symlink_metadata(entry.path()).is_ok_and(|metadata| metadata.is_file())
            })
            .filter(|entry| {
                entry
                    .path()
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| validate_content_id(name).is_ok())
            })
            .count())
    }

    fn load_all_checkpoints(&self) -> anyhow::Result<Vec<WorkspaceCheckpoint>> {
        let mut checkpoints = Vec::new();
        let checkpoint_dir = self.store.join(CHECKPOINT_DIR);
        let entries = match fs::read_dir(&checkpoint_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(checkpoints),
            Err(err) => return Err(err.into()),
        };
        for entry in entries {
            let entry = entry?;
            if entry.path().extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let path = entry.path();
            let expected = checkpoint_file_stem(&path)?;
            let text = read_regular_file_to_string(&path)?;
            let checkpoint = serde_json::from_str::<WorkspaceCheckpoint>(&text)?;
            validate_checkpoint(&checkpoint)?;
            validate_checkpoint_file_id(expected, &checkpoint)?;
            checkpoints.push(checkpoint);
        }
        Ok(checkpoints)
    }

    fn load_checkpoints_for_verify(
        &self,
    ) -> anyhow::Result<(Vec<WorkspaceCheckpoint>, Vec<String>)> {
        let mut checkpoints = Vec::new();
        let mut invalid_checkpoints = Vec::new();
        let checkpoint_dir = self.store.join(CHECKPOINT_DIR);
        let entries = match fs::read_dir(&checkpoint_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok((checkpoints, invalid_checkpoints));
            }
            Err(err) => return Err(err.into()),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let label = path
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("<unknown>");
            let expected = match checkpoint_file_stem(&path) {
                Ok(expected) => expected.to_string(),
                Err(err) => {
                    invalid_checkpoints.push(format!("{label}: {err}"));
                    continue;
                }
            };
            let text = match read_regular_file_to_string(&path) {
                Ok(text) => text,
                Err(err) => {
                    invalid_checkpoints.push(format!("{label}: failed to read checkpoint: {err}"));
                    continue;
                }
            };
            let checkpoint = match serde_json::from_str::<WorkspaceCheckpoint>(&text) {
                Ok(checkpoint) => checkpoint,
                Err(err) => {
                    invalid_checkpoints.push(format!("{label}: failed to parse checkpoint: {err}"));
                    continue;
                }
            };
            if let Err(err) = validate_checkpoint(&checkpoint) {
                invalid_checkpoints.push(format!("{}: {err}", checkpoint.checkpoint_id));
                continue;
            }
            if let Err(err) = validate_checkpoint_file_id(&expected, &checkpoint) {
                invalid_checkpoints.push(format!("{label}: {err}"));
                continue;
            }
            checkpoints.push(checkpoint);
        }
        Ok((checkpoints, invalid_checkpoints))
    }

    fn read_journal(&self, run_id: &str) -> anyhow::Result<Vec<WorkspaceJournalEvent>> {
        let path = self
            .existing_journal_path(run_id)
            .map_err(|err| anyhow::anyhow!("failed to read journal {run_id}: {err}"))?;
        self.read_journal_path(run_id, &path)
    }

    fn read_journal_path(
        &self,
        run_id: &str,
        path: &Path,
    ) -> anyhow::Result<Vec<WorkspaceJournalEvent>> {
        let text = read_regular_file_to_string(path)
            .map_err(|err| anyhow::anyhow!("failed to read journal {run_id}: {err}"))?;
        let mut events = Vec::new();
        let mut base_checkpoint = None::<String>;
        let mut target_checkpoint = None::<String>;
        let mut previous_ts = None::<u128>;
        for (index, line) in text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .enumerate()
        {
            let event = serde_json::from_str::<WorkspaceJournalEvent>(line).map_err(|err| {
                anyhow::anyhow!("failed to parse journal {run_id} line {}: {err}", index + 1)
            })?;
            if event.run_id.to_string() != run_id {
                return Err(anyhow::anyhow!(
                    "journal {run_id} line {} run_id does not match file name: {}",
                    index + 1,
                    event.run_id
                ));
            }
            let expected_seq = index + 1;
            if event.seq != expected_seq {
                return Err(anyhow::anyhow!(
                    "journal {run_id} line {} expected seq {}, found {}",
                    index + 1,
                    expected_seq,
                    event.seq
                ));
            }
            validate_journal_event(&event).map_err(|err| {
                anyhow::anyhow!("invalid journal {run_id} line {}: {err}", index + 1)
            })?;
            if let Some(previous) = previous_ts
                && event.ts < previous
            {
                return Err(anyhow::anyhow!(
                    "journal {run_id} line {} timestamp went backwards: previous {}, found {}",
                    index + 1,
                    previous,
                    event.ts
                ));
            }
            previous_ts = Some(event.ts);
            match &base_checkpoint {
                Some(expected) if expected != &event.base_checkpoint => {
                    return Err(anyhow::anyhow!(
                        "journal {run_id} line {} base checkpoint mismatch: expected {}, found {}",
                        index + 1,
                        expected,
                        event.base_checkpoint
                    ));
                }
                None => base_checkpoint = Some(event.base_checkpoint.clone()),
                _ => {}
            }
            match &target_checkpoint {
                Some(expected) if expected != &event.target_checkpoint => {
                    return Err(anyhow::anyhow!(
                        "journal {run_id} line {} target checkpoint mismatch: expected {}, found {}",
                        index + 1,
                        expected,
                        event.target_checkpoint
                    ));
                }
                None => target_checkpoint = Some(event.target_checkpoint.clone()),
                _ => {}
            }
            events.push(event);
        }
        Ok(events)
    }

    fn read_operation_journal(&self, run_id: &str) -> anyhow::Result<Vec<WorkspaceOperationEvent>> {
        let path = self
            .existing_operation_journal_path(run_id)
            .map_err(|err| anyhow::anyhow!("failed to read operation journal {run_id}: {err}"))?;
        self.read_operation_journal_path(run_id, &path)
    }

    fn read_operation_journal_path(
        &self,
        run_id: &str,
        path: &Path,
    ) -> anyhow::Result<Vec<WorkspaceOperationEvent>> {
        let text = read_regular_file_to_string(path)
            .map_err(|err| anyhow::anyhow!("failed to read operation journal {run_id}: {err}"))?;
        let mut events = Vec::new();
        let mut base_checkpoint = None::<String>;
        let mut previous_ts = None::<u128>;
        for (index, line) in text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .enumerate()
        {
            let event = serde_json::from_str::<WorkspaceOperationEvent>(line).map_err(|err| {
                anyhow::anyhow!(
                    "failed to parse operation journal {run_id} line {}: {err}",
                    index + 1
                )
            })?;
            if event.run_id.to_string() != run_id {
                return Err(anyhow::anyhow!(
                    "operation journal {run_id} line {} run_id does not match file name: {}",
                    index + 1,
                    event.run_id
                ));
            }
            let expected_seq = index + 1;
            if event.seq != expected_seq {
                return Err(anyhow::anyhow!(
                    "operation journal {run_id} line {} expected seq {}, found {}",
                    index + 1,
                    expected_seq,
                    event.seq
                ));
            }
            validate_operation_event(&event).map_err(|err| {
                anyhow::anyhow!(
                    "invalid operation journal {run_id} line {}: {err}",
                    index + 1
                )
            })?;
            if let Some(previous) = previous_ts
                && event.ts < previous
            {
                return Err(anyhow::anyhow!(
                    "operation journal {run_id} line {} timestamp went backwards: previous {}, found {}",
                    index + 1,
                    previous,
                    event.ts
                ));
            }
            previous_ts = Some(event.ts);
            match &base_checkpoint {
                Some(expected) if expected != &event.base_checkpoint => {
                    return Err(anyhow::anyhow!(
                        "operation journal {run_id} line {} base checkpoint mismatch: expected {}, found {}",
                        index + 1,
                        expected,
                        event.base_checkpoint
                    ));
                }
                None => base_checkpoint = Some(event.base_checkpoint.clone()),
                _ => {}
            }
            events.push(event);
        }
        Ok(events)
    }

    fn existing_journal_path(&self, run_id: &str) -> anyhow::Result<PathBuf> {
        validate_store_file_stem("journal run id", run_id)?;
        let active = self.journal_path(run_id);
        if path_exists_no_follow(&active)? {
            return Ok(active);
        }
        let compacted = self.compacted_journal_path(run_id);
        if path_exists_no_follow(&compacted)? {
            return Ok(compacted);
        }
        Err(anyhow::anyhow!("journal {run_id} does not exist"))
    }

    fn existing_operation_journal_path(&self, run_id: &str) -> anyhow::Result<PathBuf> {
        validate_store_file_stem("operation journal run id", run_id)?;
        let active = self.operation_journal_path(run_id);
        if path_exists_no_follow(&active)? {
            return Ok(active);
        }
        let compacted = self.compacted_operation_journal_path(run_id);
        if path_exists_no_follow(&compacted)? {
            return Ok(compacted);
        }
        Err(anyhow::anyhow!("operation journal {run_id} does not exist"))
    }

    fn validate_external_destination(&self, destination: &Path) -> anyhow::Result<PathBuf> {
        let destination = canonical_candidate_path(destination)?;
        let root = fs::canonicalize(&self.root)?;
        let metadata_root = fs::canonicalize(self.root.join(".shadox"))
            .unwrap_or_else(|_| self.root.join(".shadox"));

        if destination == metadata_root || destination.starts_with(&metadata_root) {
            return Err(anyhow::anyhow!(
                "destination must not be inside shadox metadata: {}",
                destination.display()
            ));
        }
        if destination == root || destination.starts_with(&root) || root.starts_with(&destination) {
            return Err(anyhow::anyhow!(
                "destination must be outside the workspace: {}",
                destination.display()
            ));
        }
        Ok(destination)
    }

    fn repair_checkpoint_files(
        &self,
        removed_checkpoints: &mut BTreeSet<String>,
        rewritten_checkpoints: &mut BTreeSet<String>,
    ) -> anyhow::Result<Vec<WorkspaceCheckpoint>> {
        let mut checkpoints = Vec::new();
        let checkpoint_dir = self.store.join(CHECKPOINT_DIR);
        let entries = match fs::read_dir(&checkpoint_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(checkpoints),
            Err(err) => return Err(err.into()),
        };

        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let label = self.store_relative_label(&path);
            let checkpoint = match self.read_checkpoint_file_for_repair(&path) {
                Ok(checkpoint) => checkpoint,
                Err(_) => {
                    self.remove_metadata_path(&path)?;
                    removed_checkpoints.insert(label);
                    continue;
                }
            };
            checkpoints.push(checkpoint);
        }

        checkpoints.sort_by_key(|checkpoint| checkpoint.created_at);
        self.repair_duplicate_checkpoint_ids(&mut checkpoints, removed_checkpoints)?;
        self.repair_checkpoint_sizes(checkpoints.as_mut_slice(), rewritten_checkpoints)?;
        Ok(checkpoints)
    }

    fn read_checkpoint_file_for_repair(&self, path: &Path) -> anyhow::Result<WorkspaceCheckpoint> {
        let expected = checkpoint_file_stem(path)?;
        let text = read_regular_file_to_string(path)?;
        let checkpoint = serde_json::from_str::<WorkspaceCheckpoint>(&text)?;
        validate_checkpoint(&checkpoint)?;
        validate_checkpoint_file_id(expected, &checkpoint)?;
        Ok(checkpoint)
    }

    fn repair_duplicate_checkpoint_ids(
        &self,
        checkpoints: &mut Vec<WorkspaceCheckpoint>,
        removed_checkpoints: &mut BTreeSet<String>,
    ) -> anyhow::Result<()> {
        let mut seen = BTreeSet::new();
        let mut retained = Vec::new();
        for checkpoint in checkpoints.drain(..) {
            if seen.insert(checkpoint.checkpoint_id.clone()) {
                retained.push(checkpoint);
            } else {
                let path = self.checkpoint_path(&checkpoint.checkpoint_id);
                self.remove_metadata_path(&path)?;
                removed_checkpoints.insert(self.store_relative_label(&path));
            }
        }
        *checkpoints = retained;
        Ok(())
    }

    fn repair_checkpoint_parent_chains(
        &self,
        checkpoints: &mut [WorkspaceCheckpoint],
        rewritten_checkpoints: &mut BTreeSet<String>,
    ) -> anyhow::Result<()> {
        let parent_by_id = checkpoints
            .iter()
            .map(|checkpoint| (checkpoint.checkpoint_id.clone(), checkpoint.parent.clone()))
            .collect::<BTreeMap<_, _>>();

        for checkpoint in checkpoints {
            let Some(parent) = checkpoint.parent.as_deref() else {
                continue;
            };
            if checkpoint_parent_is_invalid(&checkpoint.checkpoint_id, parent, &parent_by_id) {
                checkpoint.parent = None;
                self.write_checkpoint(checkpoint)?;
                rewritten_checkpoints.insert(checkpoint.checkpoint_id.clone());
            }
        }
        Ok(())
    }

    fn repair_checkpoint_sizes(
        &self,
        checkpoints: &mut [WorkspaceCheckpoint],
        rewritten_checkpoints: &mut BTreeSet<String>,
    ) -> anyhow::Result<()> {
        for checkpoint in checkpoints {
            let mut changed = false;
            for entry in checkpoint.entries.values_mut() {
                let WorkspaceEntry::File { size, object, .. } = entry else {
                    continue;
                };
                let payload = match self.read_regular_object_bytes(object) {
                    Ok(payload) if content_id(&payload) == *object => payload,
                    Ok(_) | Err(ObjectReadError::Missing | ObjectReadError::NotFile) => continue,
                    Err(ObjectReadError::Io(err)) => return Err(err),
                };
                let actual_size = payload.len() as u64;
                if *size != actual_size {
                    *size = actual_size;
                    changed = true;
                }
            }
            if changed {
                self.write_checkpoint(checkpoint)?;
                rewritten_checkpoints.insert(checkpoint.checkpoint_id.clone());
            }
        }
        Ok(())
    }

    /// Collect every content-addressed object referenced by `Write` events in
    /// any operation journal (active or compacted). Used by GC and repair so an
    /// object referenced only by an uncommitted operation journal is not
    /// reclaimed. Unparseable journals are skipped best-effort.
    fn operation_journal_write_objects(&self) -> anyhow::Result<BTreeSet<String>> {
        let mut objects = BTreeSet::new();
        for path in self.journal_files_for_verify(OPERATION_JOURNAL_DIR)? {
            let Ok(run_id) = journal_file_stem(&path) else {
                continue;
            };
            let Ok(events) = self.read_operation_journal_path(run_id, &path) else {
                continue;
            };
            for event in events {
                if let WorkspaceOperation::Write { object, .. } = event.op {
                    objects.insert(object);
                }
            }
        }
        Ok(objects)
    }

    fn recover_objects_from_workspace(
        &self,
        objects: &BTreeSet<String>,
        recovered_objects: &mut BTreeSet<String>,
    ) -> anyhow::Result<()> {
        let needed = objects
            .iter()
            .filter_map(|object| match self.object_needs_recovery(object) {
                Ok(true) => Some(Ok(object.clone())),
                Ok(false) => None,
                Err(err) => Some(Err(err)),
            })
            .collect::<anyhow::Result<BTreeSet<_>>>()?;
        if needed.is_empty() {
            return Ok(());
        }
        self.recover_objects_from_workspace_dir(&self.root, &needed, recovered_objects)
    }

    fn recover_objects_from_workspace_dir(
        &self,
        dir: &Path,
        needed: &BTreeSet<String>,
        recovered_objects: &mut BTreeSet<String>,
    ) -> anyhow::Result<()> {
        if needed
            .iter()
            .all(|object| recovered_objects.contains(object))
        {
            return Ok(());
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let relative = relative_string(&self.root, &path)?;
            if should_ignore(&relative) {
                continue;
            }
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                self.recover_objects_from_workspace_dir(&path, needed, recovered_objects)?;
            } else if metadata.is_file() {
                let mut file = File::open(&path)?;
                let mut payload = Vec::new();
                file.read_to_end(&mut payload)?;
                let object = content_id(&payload);
                if needed.contains(&object) && self.object_needs_recovery(&object)? {
                    self.store_bytes(&payload)?;
                    recovered_objects.insert(object);
                }
            }
        }
        Ok(())
    }

    fn object_needs_recovery(&self, object: &str) -> anyhow::Result<bool> {
        match self.read_regular_object_bytes(object) {
            Ok(payload) => Ok(content_id(&payload) != object),
            Err(ObjectReadError::Missing | ObjectReadError::NotFile) => Ok(true),
            Err(ObjectReadError::Io(err)) => Err(err),
        }
    }

    fn remove_unrestorable_checkpoints(
        &self,
        checkpoints: &mut Vec<WorkspaceCheckpoint>,
        removed_checkpoints: &mut BTreeSet<String>,
    ) -> anyhow::Result<()> {
        let mut retained = Vec::new();
        for checkpoint in checkpoints.drain(..) {
            if self.checkpoint_objects_are_restorable(&checkpoint)? {
                retained.push(checkpoint);
            } else {
                let path = self.checkpoint_path(&checkpoint.checkpoint_id);
                self.remove_metadata_path(&path)?;
                removed_checkpoints.insert(self.store_relative_label(&path));
            }
        }
        *checkpoints = retained;
        Ok(())
    }

    fn checkpoint_objects_are_restorable(
        &self,
        checkpoint: &WorkspaceCheckpoint,
    ) -> anyhow::Result<bool> {
        for entry in checkpoint.entries.values() {
            let WorkspaceEntry::File { size, object, .. } = entry else {
                continue;
            };
            match self.read_object_payload(object, *size) {
                Ok(_) => {}
                Err(err)
                    if err.to_string().contains("not found")
                        || err.to_string().contains("corrupt object content")
                        || err.to_string().contains("size mismatch") =>
                {
                    return Ok(false);
                }
                Err(err) => return Err(err),
            }
        }
        Ok(true)
    }

    fn repair_head_ref(
        &self,
        checkpoints: &[WorkspaceCheckpoint],
        repaired_head: &mut Option<String>,
        cleared_head: &mut bool,
    ) -> anyhow::Result<()> {
        let checkpoint_ids = checkpoints
            .iter()
            .map(|checkpoint| checkpoint.checkpoint_id.as_str())
            .collect::<BTreeSet<_>>();
        let head_path = self.head_path();
        let current_head = match read_optional_regular_file_to_string(&head_path) {
            Ok(Some(text)) => Some(text.trim().to_string()),
            Ok(None) => return Ok(()),
            Err(_) => Some(String::new()),
        };
        let Some(current_head) = current_head else {
            return Ok(());
        };
        let valid_head = !current_head.is_empty()
            && validate_store_file_stem("head checkpoint id", &current_head).is_ok()
            && checkpoint_ids.contains(current_head.as_str());
        if valid_head {
            return Ok(());
        }

        let replacement = checkpoints
            .iter()
            .max_by_key(|checkpoint| checkpoint.created_at)
            .map(|checkpoint| checkpoint.checkpoint_id.clone());
        self.remove_metadata_path(&head_path)?;
        if let Some(replacement) = replacement {
            atomic_write(&head_path, format!("{replacement}\n").as_bytes())?;
            *repaired_head = Some(replacement);
        } else {
            *cleared_head = true;
        }
        Ok(())
    }

    fn repair_journal_directory(
        &self,
        dir_name: &str,
        kind: JournalKind,
        checkpoint_ids: &BTreeSet<&str>,
        rewritten_journals: &mut BTreeSet<String>,
        removed_journals: &mut BTreeSet<String>,
    ) -> anyhow::Result<()> {
        let active_dir = self.store.join(dir_name);
        let compacted_dir = active_dir.join(COMPACTED_DIR);
        let entries = match fs::read_dir(&active_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };

        for entry in entries {
            let entry = entry?;
            let active = entry.path();
            if active.extension().and_then(|value| value.to_str()) != Some("jsonl") {
                continue;
            }
            let compacted = compacted_dir.join(entry.file_name());
            if path_exists_no_follow(&compacted)? {
                self.repair_journal_pair(
                    &active,
                    &compacted,
                    kind,
                    checkpoint_ids,
                    removed_journals,
                )?;
            }
        }

        for path in self.journal_files_for_verify(dir_name)? {
            if !path_exists_no_follow(&path)? {
                continue;
            }
            if !self.journal_file_is_valid_for_repair(&path, kind, checkpoint_ids)? {
                if self.rewrite_valid_journal_prefix_for_repair(&path, kind, checkpoint_ids)?
                    && self.journal_file_is_valid_for_repair(&path, kind, checkpoint_ids)?
                {
                    rewritten_journals.insert(self.store_relative_label(&path));
                    continue;
                }
                self.remove_metadata_path(&path)?;
                removed_journals.insert(self.store_relative_label(&path));
            }
        }
        Ok(())
    }

    fn repair_journal_pair(
        &self,
        active: &Path,
        compacted: &Path,
        kind: JournalKind,
        checkpoint_ids: &BTreeSet<&str>,
        removed_journals: &mut BTreeSet<String>,
    ) -> anyhow::Result<()> {
        let active_valid = self.journal_file_is_valid_for_repair(active, kind, checkpoint_ids)?;
        let compacted_valid =
            self.journal_file_is_valid_for_repair(compacted, kind, checkpoint_ids)?;
        let bytes_equal = match (
            read_regular_file_bytes(active),
            read_regular_file_bytes(compacted),
        ) {
            (Ok(active), Ok(compacted)) => active == compacted,
            _ => false,
        };

        let remove_active = if bytes_equal {
            true
        } else {
            compacted_valid || !active_valid
        };
        let remove_compacted = !bytes_equal && active_valid && !compacted_valid;

        if remove_active && path_exists_no_follow(active)? {
            self.remove_metadata_path(active)?;
            removed_journals.insert(self.store_relative_label(active));
        }
        if remove_compacted && path_exists_no_follow(compacted)? {
            self.remove_metadata_path(compacted)?;
            removed_journals.insert(self.store_relative_label(compacted));
        }
        Ok(())
    }

    fn journal_file_is_valid_for_repair(
        &self,
        path: &Path,
        kind: JournalKind,
        checkpoint_ids: &BTreeSet<&str>,
    ) -> anyhow::Result<bool> {
        let errors = match kind {
            JournalKind::Run => self.run_journal_errors_for_verify(path, checkpoint_ids)?,
            JournalKind::Operation => {
                self.operation_journal_errors_for_verify(path, checkpoint_ids)?
            }
        };
        Ok(errors.is_empty())
    }

    fn rewrite_valid_journal_prefix_for_repair(
        &self,
        path: &Path,
        kind: JournalKind,
        checkpoint_ids: &BTreeSet<&str>,
    ) -> anyhow::Result<bool> {
        match kind {
            JournalKind::Run => {
                self.rewrite_valid_run_journal_prefix_for_repair(path, checkpoint_ids)
            }
            JournalKind::Operation => {
                self.rewrite_valid_operation_journal_prefix_for_repair(path, checkpoint_ids)
            }
        }
    }

    fn rewrite_valid_run_journal_prefix_for_repair(
        &self,
        path: &Path,
        checkpoint_ids: &BTreeSet<&str>,
    ) -> anyhow::Result<bool> {
        let run_id = journal_file_stem(path)?;
        validate_store_file_stem("journal run id", run_id)?;
        let text = match read_regular_file_to_string(path) {
            Ok(text) => text,
            Err(_) => return Ok(false),
        };
        let lines = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect::<Vec<_>>();
        let mut events = Vec::new();
        let mut base_checkpoint = None::<String>;
        let mut target_checkpoint = None::<String>;
        let mut previous_ts = None::<u128>;

        for (index, line) in lines.iter().enumerate() {
            let Ok(event) = serde_json::from_str::<WorkspaceJournalEvent>(line) else {
                break;
            };
            if event.run_id.to_string() != run_id || event.seq != index + 1 {
                break;
            }
            if validate_journal_event(&event).is_err() {
                break;
            }
            if previous_ts.is_some_and(|previous| event.ts < previous) {
                break;
            }
            if base_checkpoint
                .as_ref()
                .is_some_and(|expected| expected != &event.base_checkpoint)
            {
                break;
            }
            if target_checkpoint
                .as_ref()
                .is_some_and(|expected| expected != &event.target_checkpoint)
            {
                break;
            }
            previous_ts = Some(event.ts);
            base_checkpoint.get_or_insert_with(|| event.base_checkpoint.clone());
            target_checkpoint.get_or_insert_with(|| event.target_checkpoint.clone());
            events.push(event);
        }

        if events.is_empty() || events.len() == lines.len() {
            return Ok(false);
        }
        if events.iter().any(|event| {
            !checkpoint_ids.contains(event.base_checkpoint.as_str())
                || !checkpoint_ids.contains(event.target_checkpoint.as_str())
        }) {
            return Ok(false);
        }
        write_run_journal_file(path, &events)?;
        Ok(true)
    }

    fn rewrite_valid_operation_journal_prefix_for_repair(
        &self,
        path: &Path,
        checkpoint_ids: &BTreeSet<&str>,
    ) -> anyhow::Result<bool> {
        let run_id = journal_file_stem(path)?;
        validate_store_file_stem("operation journal run id", run_id)?;
        let text = match read_regular_file_to_string(path) {
            Ok(text) => text,
            Err(_) => return Ok(false),
        };
        let lines = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect::<Vec<_>>();
        let mut events = Vec::new();
        let mut base_checkpoint = None::<String>;
        let mut previous_ts = None::<u128>;

        for (index, line) in lines.iter().enumerate() {
            let Ok(event) = serde_json::from_str::<WorkspaceOperationEvent>(line) else {
                break;
            };
            if event.run_id.to_string() != run_id || event.seq != index + 1 {
                break;
            }
            if validate_operation_event(&event).is_err() {
                break;
            }
            if previous_ts.is_some_and(|previous| event.ts < previous) {
                break;
            }
            if base_checkpoint
                .as_ref()
                .is_some_and(|expected| expected != &event.base_checkpoint)
            {
                break;
            }
            previous_ts = Some(event.ts);
            base_checkpoint.get_or_insert_with(|| event.base_checkpoint.clone());
            events.push(event);
        }

        if events.is_empty() || events.len() == lines.len() {
            return Ok(false);
        }
        if events
            .iter()
            .any(|event| !checkpoint_ids.contains(event.base_checkpoint.as_str()))
        {
            return Ok(false);
        }
        for event in &events {
            if let WorkspaceOperation::Write { object, len, .. } = &event.op
                && self.read_object_payload(object, *len).is_err()
            {
                return Ok(false);
            }
        }
        write_operation_journal_file(path, &events)?;
        self.forget_operation_seq(run_id);
        Ok(true)
    }

    fn remove_metadata_path(&self, path: &Path) -> anyhow::Result<bool> {
        let removed = remove_workspace_path(path)?;
        if removed {
            sync_parent_dir(path)?;
        }
        Ok(removed)
    }

    fn remove_stale_temp_files(&self) -> anyhow::Result<(usize, u64)> {
        let mut removed_files = 0;
        let mut removed_bytes = 0;
        self.remove_stale_temp_files_in_dir(&self.store, &mut removed_files, &mut removed_bytes)?;
        Ok((removed_files, removed_bytes))
    }

    fn remove_stale_temp_files_in_dir(
        &self,
        dir: &Path,
        removed_files: &mut usize,
        removed_bytes: &mut u64,
    ) -> anyhow::Result<()> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                self.remove_stale_temp_files_in_dir(&path, removed_files, removed_bytes)?;
                continue;
            }
            if !metadata.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !is_shadox_temp_file_name(name) {
                continue;
            }
            let len = metadata.len();
            fs::remove_file(&path)?;
            sync_parent_dir(&path)?;
            *removed_files += 1;
            *removed_bytes += len;
        }
        Ok(())
    }

    fn store_relative_label(&self, path: &Path) -> String {
        path.strip_prefix(&self.store)
            .ok()
            .map(path_to_slash_string)
            .unwrap_or_else(|| path.display().to_string())
    }
}

fn apply_journal_event(
    entries: &mut BTreeMap<String, WorkspaceEntry>,
    event: &WorkspaceJournalEvent,
) -> anyhow::Result<()> {
    validate_journal_event(event)?;
    match event.op {
        WorkspaceJournalOp::CreateFile
        | WorkspaceJournalOp::WriteFile
        | WorkspaceJournalOp::TypeChange => {
            if let Some(after) = &event.after {
                entries.insert(event.path.clone(), after.clone());
            } else {
                entries.remove(&event.path);
            }
        }
        WorkspaceJournalOp::DeletePath => {
            entries.remove(&event.path);
        }
        WorkspaceJournalOp::RenamePath => {
            let source = event.source_path.as_ref().ok_or_else(|| {
                anyhow::anyhow!(
                    "renamed journal event is missing source_path at seq {}",
                    event.seq
                )
            })?;
            entries.remove(source);
            if let Some(after) = &event.after {
                entries.insert(event.path.clone(), after.clone());
            }
        }
    }
    Ok(())
}

fn validate_checkpoint(checkpoint: &WorkspaceCheckpoint) -> anyhow::Result<()> {
    validate_store_file_stem("checkpoint id", &checkpoint.checkpoint_id)?;
    if let Some(parent) = &checkpoint.parent {
        validate_store_file_stem("checkpoint parent", parent)?;
    }
    for (path, entry) in &checkpoint.entries {
        checked_relative_path(path)?;
        validate_checkpoint_entry(entry)?;
    }
    Ok(())
}

fn validate_checkpoint_file_id(
    expected: &str,
    checkpoint: &WorkspaceCheckpoint,
) -> anyhow::Result<()> {
    if checkpoint.checkpoint_id == expected {
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "checkpoint file id {expected} does not match checkpoint_id {}",
            checkpoint.checkpoint_id
        ))
    }
}

fn validate_journal_event(event: &WorkspaceJournalEvent) -> anyhow::Result<()> {
    if event.schema_version != FS_JOURNAL_SCHEMA_VERSION {
        return Err(anyhow::anyhow!(
            "unsupported journal schema version: {}",
            event.schema_version
        ));
    }
    if event.seq == 0 {
        return Err(anyhow::anyhow!("journal event seq must be greater than 0"));
    }
    checked_relative_path(&event.path)?;
    if let Some(source_path) = &event.source_path {
        checked_relative_path(source_path)?;
    }
    validate_store_file_stem("journal event base checkpoint", &event.base_checkpoint)?;
    validate_store_file_stem("journal event target checkpoint", &event.target_checkpoint)?;
    if let Some(entry) = &event.before {
        validate_checkpoint_entry(entry)?;
    }
    if let Some(entry) = &event.after {
        validate_checkpoint_entry(entry)?;
    }
    Ok(())
}

fn validate_operation_event(event: &WorkspaceOperationEvent) -> anyhow::Result<()> {
    if event.schema_version != FS_OPERATION_JOURNAL_SCHEMA_VERSION {
        return Err(anyhow::anyhow!(
            "unsupported operation journal schema version: {}",
            event.schema_version
        ));
    }
    if event.seq == 0 {
        return Err(anyhow::anyhow!(
            "operation journal event seq must be greater than 0"
        ));
    }
    validate_store_file_stem("operation event base checkpoint", &event.base_checkpoint)?;
    validate_operation(&event.op)
}

fn validate_checkpoint_entry(entry: &WorkspaceEntry) -> anyhow::Result<()> {
    if let WorkspaceEntry::File { object, hash, .. } = entry {
        validate_content_id(object)?;
        validate_content_id(hash)?;
        if hash != object {
            return Err(anyhow::anyhow!(
                "checkpoint file hash must match object id: hash {hash}, object {object}"
            ));
        }
    }
    Ok(())
}

fn checkpoint_parent_is_invalid(
    checkpoint_id: &str,
    parent: &str,
    parent_by_id: &BTreeMap<String, Option<String>>,
) -> bool {
    if parent == checkpoint_id || !parent_by_id.contains_key(parent) {
        return true;
    }

    let mut seen = BTreeSet::new();
    seen.insert(checkpoint_id);
    let mut cursor = Some(parent);
    while let Some(current) = cursor {
        if !seen.insert(current) {
            return true;
        }
        cursor = parent_by_id
            .get(current)
            .and_then(|parent| parent.as_deref());
    }
    false
}

fn nearest_retained_parent(
    checkpoint_id: &str,
    parent_by_id: &BTreeMap<String, Option<String>>,
    retain_ids: &BTreeSet<String>,
) -> Option<String> {
    let mut seen = BTreeSet::new();
    seen.insert(checkpoint_id);
    let mut cursor = parent_by_id
        .get(checkpoint_id)
        .and_then(|parent| parent.as_deref());
    while let Some(parent) = cursor {
        if !seen.insert(parent) {
            return None;
        }
        if retain_ids.contains(parent) {
            return Some(parent.to_string());
        }
        cursor = parent_by_id
            .get(parent)
            .and_then(|parent| parent.as_deref());
    }
    None
}

fn checkpoint_parent_mismatches_for_verify(checkpoints: &[WorkspaceCheckpoint]) -> Vec<String> {
    let parent_by_id = checkpoints
        .iter()
        .map(|checkpoint| {
            (
                checkpoint.checkpoint_id.as_str(),
                checkpoint.parent.as_deref(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut invalid = Vec::new();
    for checkpoint in checkpoints {
        let Some(parent) = checkpoint.parent.as_deref() else {
            continue;
        };
        if parent == checkpoint.checkpoint_id {
            invalid.push(format!(
                "{}: checkpoint parent must not reference itself",
                checkpoint.checkpoint_id
            ));
            continue;
        }

        let mut seen = BTreeSet::new();
        seen.insert(checkpoint.checkpoint_id.as_str());
        let mut cursor = Some(parent);
        while let Some(parent) = cursor {
            if !parent_by_id.contains_key(parent) {
                invalid.push(format!(
                    "{}: missing parent checkpoint {}",
                    checkpoint.checkpoint_id, parent
                ));
                break;
            }
            if !seen.insert(parent) {
                invalid.push(format!(
                    "{}: checkpoint parent chain contains cycle at {}",
                    checkpoint.checkpoint_id, parent
                ));
                break;
            }
            cursor = parent_by_id.get(parent).copied().flatten();
        }
    }
    invalid
}

fn journal_event_within_limit(
    event: &WorkspaceJournalEvent,
    until_seq: Option<usize>,
    until_ts: Option<u128>,
) -> bool {
    until_seq.is_none_or(|limit| event.seq <= limit)
        && until_ts.is_none_or(|limit| event.ts <= limit)
}

fn operation_event_within_limit(
    event: &WorkspaceOperationEvent,
    until_seq: Option<usize>,
    until_ts: Option<u128>,
) -> bool {
    until_seq.is_none_or(|limit| event.seq <= limit)
        && until_ts.is_none_or(|limit| event.ts <= limit)
}

fn replay_checkpoint_suffix(until_seq: Option<usize>, until_ts: Option<u128>) -> String {
    match (until_seq, until_ts) {
        (Some(seq), Some(ts)) => format!("{seq}_ts_{ts}"),
        (Some(seq), None) => seq.to_string(),
        (None, Some(ts)) => format!("ts_{ts}"),
        (None, None) => "all".to_string(),
    }
}

fn apply_operation_event(
    store: &WorkspaceStore,
    destination: &Path,
    event: &WorkspaceOperationEvent,
) -> anyhow::Result<()> {
    match &event.op {
        WorkspaceOperation::CreateFile { path, mode } => {
            let path = checked_restore_target_path(destination, path)?;
            if let Some(parent) = path.parent() {
                create_dir_all_with_default_permissions(parent)?;
            }
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?;
            if mode.is_some() {
                apply_chmod_path(&path, false, *mode)?;
            } else {
                apply_default_file_permissions(&path)?;
            }
        }
        WorkspaceOperation::CreateDir { path, mode } => {
            let path = checked_restore_path(destination, path)?;
            if let Some(parent) = path.parent() {
                create_dir_all_with_default_permissions(parent)?;
            }
            fs::create_dir(&path)?;
            if mode.is_some() {
                apply_chmod_path(&path, false, *mode)?;
            } else {
                apply_default_dir_permissions(&path)?;
            }
        }
        WorkspaceOperation::Write {
            path,
            offset,
            object,
            len,
        } => {
            let payload = store.read_object_payload(object, *len)?;
            let path = checked_restore_target_path(destination, path)?;
            if let Some(parent) = path.parent() {
                create_dir_all_with_default_permissions(parent)?;
            }
            remove_non_file_restore_target(&path)?;
            let offset = usize::try_from(*offset)
                .map_err(|_| anyhow::anyhow!("write offset is too large at seq {}", event.seq))?;
            let end = offset
                .checked_add(payload.len())
                .ok_or_else(|| anyhow::anyhow!("write range overflow at seq {}", event.seq))?;
            let mut contents = if path.exists() {
                read_file_preserving_permissions(&path)?
            } else {
                Vec::new()
            };
            if contents.len() < offset {
                contents.resize(offset, 0);
            }
            if contents.len() < end {
                contents.resize(end, 0);
            }
            contents[offset..end].copy_from_slice(&payload);
            write_file_preserving_permissions(&path, &contents)?;
        }
        WorkspaceOperation::Truncate { path, len } => {
            let path = checked_restore_target_path(destination, path)?;
            if let Some(parent) = path.parent() {
                create_dir_all_with_default_permissions(parent)?;
            }
            remove_non_file_restore_target(&path)?;
            set_file_len_preserving_permissions(&path, *len)?;
        }
        WorkspaceOperation::DeletePath { path } => {
            let path = checked_restore_target_path(destination, path)?;
            remove_workspace_path(&path)?;
        }
        WorkspaceOperation::RenamePath { source_path, path } => {
            let source = checked_restore_path(destination, source_path)?;
            let target = checked_restore_target_path(destination, path)?;
            if source == target {
                return Ok(());
            }
            if let Some(parent) = target.parent() {
                create_dir_all_with_default_permissions(parent)?;
            }
            remove_workspace_path(&target)?;
            fs::rename(source, target)?;
        }
        WorkspaceOperation::Chmod {
            path,
            readonly,
            mode,
        } => {
            let path = checked_restore_path(destination, path)?;
            apply_chmod_path(&path, *readonly, *mode)?;
        }
        WorkspaceOperation::Fsync { path } => {
            let path = checked_restore_path(destination, path)?;
            sync_existing_file(&path)?;
        }
    }
    Ok(())
}

fn sync_existing_file(path: &Path) -> anyhow::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    if !metadata.is_file() {
        return Ok(());
    }
    match File::open(path).and_then(|file| file.sync_all()) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            Ok(OpenOptions::new().write(true).open(path)?.sync_all()?)
        }
        Err(err) => Err(err.into()),
    }
}

fn write_file_preserving_permissions(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let existing_file = regular_file_exists_no_follow(path)?;
    with_temporary_write_permission(path, || Ok(fs::write(path, contents)?))?;
    if !existing_file {
        apply_default_file_permissions(path)?;
    }
    Ok(())
}

fn read_file_preserving_permissions(path: &Path) -> anyhow::Result<Vec<u8>> {
    match fs::read(path) {
        Ok(contents) => Ok(contents),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            with_temporary_read_permission(path, || Ok(fs::read(path)?))
        }
        Err(error) => Err(error.into()),
    }
}

fn set_file_len_preserving_permissions(path: &Path, len: u64) -> anyhow::Result<()> {
    let existing_file = regular_file_exists_no_follow(path)?;
    with_temporary_write_permission(path, || {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path)?;
        Ok(file.set_len(len)?)
    })?;
    if !existing_file {
        apply_default_file_permissions(path)?;
    }
    Ok(())
}

fn regular_file_exists_no_follow(path: &Path) -> anyhow::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn create_dir_all_with_default_permissions(path: &Path) -> anyhow::Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }

    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(anyhow::anyhow!(
                    "path is not a directory: {}",
                    current.display()
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current)?;
                apply_default_dir_permissions(&current)?;
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn with_temporary_read_permission<F, T>(path: &Path, op: F) -> anyhow::Result<T>
where
    F: Fn() -> anyhow::Result<T>,
{
    with_temporary_permissions(path, readable_permissions, op)
}

fn with_temporary_write_permission<F>(path: &Path, op: F) -> anyhow::Result<()>
where
    F: Fn() -> anyhow::Result<()>,
{
    match op() {
        Ok(()) => Ok(()),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied) =>
        {
            with_temporary_permissions(path, writable_permissions, op)
        }
        Err(error) => Err(error),
    }
}

fn with_temporary_permissions<F, T, A>(path: &Path, adjust: A, op: F) -> anyhow::Result<T>
where
    F: Fn() -> anyhow::Result<T>,
    A: FnOnce(&fs::Permissions) -> fs::Permissions,
{
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(anyhow::anyhow!(
            "path is not a regular file: {}",
            path.display()
        ));
    }
    let original_permissions = metadata.permissions();
    fs::set_permissions(path, adjust(&original_permissions))?;
    let result = op();
    let restore_result = fs::set_permissions(path, original_permissions);
    if let Err(error) = restore_result {
        return Err(error.into());
    }
    result
}

#[cfg(unix)]
fn readable_permissions(permissions: &fs::Permissions) -> fs::Permissions {
    use std::os::unix::fs::PermissionsExt;

    let mut readable = permissions.clone();
    readable.set_mode(permissions.mode() | 0o400);
    readable
}

#[cfg(not(unix))]
fn readable_permissions(permissions: &fs::Permissions) -> fs::Permissions {
    let mut readable = permissions.clone();
    readable.set_readonly(false);
    readable
}

#[cfg(unix)]
fn writable_permissions(permissions: &fs::Permissions) -> fs::Permissions {
    use std::os::unix::fs::PermissionsExt;

    let mut writable = permissions.clone();
    writable.set_mode(permissions.mode() | 0o200);
    writable
}

#[cfg(not(unix))]
fn writable_permissions(permissions: &fs::Permissions) -> fs::Permissions {
    let mut writable = permissions.clone();
    writable.set_readonly(false);
    writable
}

fn chmod_mode(mode: u32) -> u32 {
    mode & 0o7777
}

fn apply_chmod_path(path: &Path, readonly: bool, mode: Option<u32>) -> anyhow::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    apply_chmod_permissions(&mut permissions, readonly, mode);
    Ok(fs::set_permissions(path, permissions)?)
}

fn apply_default_file_permissions(path: &Path) -> anyhow::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    set_default_file_permissions(&mut permissions);
    Ok(fs::set_permissions(path, permissions)?)
}

fn apply_default_dir_permissions(path: &Path) -> anyhow::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    set_default_dir_permissions(&mut permissions);
    Ok(fs::set_permissions(path, permissions)?)
}

#[cfg(unix)]
fn set_default_file_permissions(permissions: &mut fs::Permissions) {
    use std::os::unix::fs::PermissionsExt;

    permissions.set_mode(0o666);
}

#[cfg(unix)]
fn set_default_dir_permissions(permissions: &mut fs::Permissions) {
    use std::os::unix::fs::PermissionsExt;

    permissions.set_mode(0o777);
}

#[cfg(not(unix))]
fn set_default_file_permissions(permissions: &mut fs::Permissions) {
    permissions.set_readonly(false);
}

#[cfg(not(unix))]
fn set_default_dir_permissions(permissions: &mut fs::Permissions) {
    permissions.set_readonly(false);
}

#[cfg(unix)]
fn apply_chmod_permissions(permissions: &mut fs::Permissions, readonly: bool, mode: Option<u32>) {
    use std::os::unix::fs::PermissionsExt;

    if let Some(mode) = mode {
        permissions.set_mode(chmod_mode(mode));
    } else {
        permissions.set_readonly(readonly);
    }
}

#[cfg(not(unix))]
fn apply_chmod_permissions(permissions: &mut fs::Permissions, readonly: bool, _mode: Option<u32>) {
    permissions.set_readonly(readonly);
}

fn prepare_destination_dir(destination: &Path, force: bool) -> anyhow::Result<()> {
    let metadata = match fs::symlink_metadata(destination) {
        Ok(metadata) => Some(metadata),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    if let Some(metadata) = metadata {
        if metadata.is_dir() {
            if !force && destination.read_dir()?.next().is_some() {
                return Err(anyhow::anyhow!(
                    "destination is not empty; pass --force to replace it"
                ));
            }
            if force {
                fs::remove_dir_all(destination)?;
            }
        } else if force {
            remove_workspace_path(destination)?;
        } else {
            return Err(anyhow::anyhow!(
                "destination exists and is not a directory; pass --force to replace it"
            ));
        }
    }
    fs::create_dir_all(destination)?;
    Ok(())
}

fn replace_workspace_from_dir(store: &WorkspaceStore, source: &Path) -> anyhow::Result<()> {
    validate_copy_tree_source(source, source)?;
    let mut removable = store.snapshot_existing_paths()?;
    removable.sort_by_key(|path| std::cmp::Reverse(path_depth(path)));
    for relative in removable {
        let path = store.root.join(relative_path(&relative));
        remove_workspace_path(&path)?;
    }
    copy_tree(source, &store.root, source)
}

fn validate_copy_tree_source(source_root: &Path, dir: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let source = entry.path();
        let relative = source.strip_prefix(source_root)?;
        validate_relative_path_components(relative)?;
        let metadata = fs::symlink_metadata(&source)?;
        if metadata.file_type().is_symlink() {
            return Err(anyhow::anyhow!(
                "restore source path must not be a symlink: {}",
                source.display()
            ));
        } else if metadata.is_dir() {
            validate_copy_tree_source(source_root, &source)?;
        } else if !metadata.is_file() {
            return Err(anyhow::anyhow!(
                "unsupported restore source file type: {}",
                source.display()
            ));
        }
    }
    Ok(())
}

fn validate_relative_path_components(relative: &Path) -> anyhow::Result<()> {
    for component in relative.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            _ => {
                return Err(anyhow::anyhow!(
                    "restore source path must stay inside restore root: {}",
                    relative.display()
                ));
            }
        }
    }
    Ok(())
}

fn copy_tree(source_root: &Path, destination_root: &Path, dir: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let source = entry.path();
        let relative = source.strip_prefix(source_root)?;
        let destination = checked_child_path(destination_root, relative)?;
        let metadata = fs::symlink_metadata(&source)?;
        if metadata.file_type().is_symlink() {
            return Err(anyhow::anyhow!(
                "restore source path must not be a symlink: {}",
                source.display()
            ));
        } else if metadata.is_dir() {
            create_dir_all_with_default_permissions(&destination)?;
            copy_tree(source_root, destination_root, &source)?;
            fs::set_permissions(&destination, metadata.permissions())?;
        } else if metadata.is_file() {
            if let Some(parent) = destination.parent() {
                create_dir_all_with_default_permissions(parent)?;
            }
            fs::copy(&source, &destination)?;
            fs::set_permissions(&destination, metadata.permissions())?;
        } else {
            return Err(anyhow::anyhow!(
                "unsupported restore source file type: {}",
                source.display()
            ));
        }
    }
    Ok(())
}

fn validate_operation(op: &WorkspaceOperation) -> anyhow::Result<()> {
    match op {
        WorkspaceOperation::CreateFile { path, mode }
        | WorkspaceOperation::CreateDir { path, mode } => {
            checked_relative_path(path)?;
            validate_mode(*mode)?;
        }
        WorkspaceOperation::Truncate { path, .. }
        | WorkspaceOperation::DeletePath { path }
        | WorkspaceOperation::Fsync { path } => {
            checked_relative_path(path)?;
        }
        WorkspaceOperation::Chmod { path, mode, .. } => {
            checked_relative_path(path)?;
            validate_mode(*mode)?;
        }
        WorkspaceOperation::Write { path, object, .. } => {
            checked_relative_path(path)?;
            validate_content_id(object)?;
        }
        WorkspaceOperation::RenamePath { source_path, path } => {
            checked_relative_path(source_path)?;
            checked_relative_path(path)?;
        }
    }
    Ok(())
}

fn validate_mode(mode: Option<u32>) -> anyhow::Result<()> {
    if let Some(mode) = mode
        && mode != chmod_mode(mode)
    {
        return Err(anyhow::anyhow!(
            "operation mode must only contain permission bits: {mode:o}"
        ));
    }
    Ok(())
}

impl From<&WorkspaceChangeKind> for WorkspaceJournalOp {
    fn from(kind: &WorkspaceChangeKind) -> Self {
        match kind {
            WorkspaceChangeKind::Added => Self::CreateFile,
            WorkspaceChangeKind::Modified => Self::WriteFile,
            WorkspaceChangeKind::Deleted => Self::DeletePath,
            WorkspaceChangeKind::Renamed => Self::RenamePath,
            WorkspaceChangeKind::TypeChanged => Self::TypeChange,
        }
    }
}

fn diff_manifests(from: &WorkspaceCheckpoint, to: &WorkspaceCheckpoint) -> WorkspaceDiff {
    let mut paths = from.entries.keys().cloned().collect::<BTreeSet<_>>();
    paths.extend(to.entries.keys().cloned());

    let changes = detect_renames(
        paths
            .into_iter()
            .filter_map(|path| {
                let before = from.entries.get(&path);
                let after = to.entries.get(&path);
                let kind = match (before, after) {
                    (None, Some(_)) => WorkspaceChangeKind::Added,
                    (Some(_), None) => WorkspaceChangeKind::Deleted,
                    (Some(WorkspaceEntry::File { .. }), Some(WorkspaceEntry::Directory))
                    | (Some(WorkspaceEntry::Directory), Some(WorkspaceEntry::File { .. })) => {
                        WorkspaceChangeKind::TypeChanged
                    }
                    (Some(before), Some(after)) if before != after => WorkspaceChangeKind::Modified,
                    _ => return None,
                };
                Some(WorkspaceChange {
                    kind,
                    path,
                    source_path: None,
                    before: before.cloned(),
                    after: after.cloned(),
                })
            })
            .collect(),
    );

    WorkspaceDiff {
        from: from.checkpoint_id.clone(),
        to: to.checkpoint_id.clone(),
        changes,
    }
}

fn detect_renames(changes: Vec<WorkspaceChange>) -> Vec<WorkspaceChange> {
    let mut added_by_fingerprint = BTreeMap::<String, Vec<usize>>::new();
    for (index, change) in changes.iter().enumerate() {
        if change.kind == WorkspaceChangeKind::Added
            && let Some(entry) = &change.after
            && let Some(fingerprint) = entry_fingerprint(entry)
        {
            added_by_fingerprint
                .entry(fingerprint)
                .or_default()
                .push(index);
        }
    }

    let mut consumed_added = BTreeSet::new();
    let mut consumed_deleted = BTreeSet::new();
    let mut renames = Vec::new();
    for (index, change) in changes.iter().enumerate() {
        if change.kind != WorkspaceChangeKind::Deleted {
            continue;
        }
        let Some(entry) = &change.before else {
            continue;
        };
        let Some(fingerprint) = entry_fingerprint(entry) else {
            continue;
        };
        let Some(added_indices) = added_by_fingerprint.get(&fingerprint) else {
            continue;
        };
        let Some(added_index) = added_indices
            .iter()
            .copied()
            .find(|candidate| !consumed_added.contains(candidate))
        else {
            continue;
        };
        let added = &changes[added_index];
        consumed_added.insert(added_index);
        consumed_deleted.insert(index);
        renames.push(WorkspaceChange {
            kind: WorkspaceChangeKind::Renamed,
            path: added.path.clone(),
            source_path: Some(change.path.clone()),
            before: change.before.clone(),
            after: added.after.clone(),
        });
    }

    let mut output = changes
        .into_iter()
        .enumerate()
        .filter_map(|(index, change)| {
            (!consumed_added.contains(&index) && !consumed_deleted.contains(&index))
                .then_some(change)
        })
        .collect::<Vec<_>>();
    output.extend(renames);
    output.sort_by(|left, right| {
        left.path
            .cmp(&right.path)
            .then(left.source_path.cmp(&right.source_path))
    });
    output
}

fn entry_fingerprint(entry: &WorkspaceEntry) -> Option<String> {
    match entry {
        WorkspaceEntry::File { size, hash, .. } => Some(format!("file:{size}:{hash}")),
        WorkspaceEntry::Directory => None,
    }
}

fn referenced_objects(checkpoints: &[WorkspaceCheckpoint]) -> BTreeSet<String> {
    checkpoints
        .iter()
        .flat_map(|checkpoint| checkpoint.entries.values())
        .filter_map(|entry| match entry {
            WorkspaceEntry::File { object, .. } => Some(object.clone()),
            WorkspaceEntry::Directory => None,
        })
        .collect()
}

fn normalize_root(root: &Path) -> anyhow::Result<PathBuf> {
    if !root.exists() {
        fs::create_dir_all(root)?;
    }
    normalize_existing_root(root)
}

fn normalize_existing_root(root: &Path) -> anyhow::Result<PathBuf> {
    let metadata = match fs::metadata(root) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(anyhow::anyhow!(
                "workspace root does not exist: {}",
                root.display()
            ));
        }
        Err(err) => return Err(err.into()),
    };
    if !metadata.is_dir() {
        return Err(anyhow::anyhow!(
            "workspace root is not a directory: {}",
            root.display()
        ));
    }
    Ok(fs::canonicalize(root)?)
}

fn validate_metadata_store_root(root: &Path, store: &Path) -> anyhow::Result<()> {
    ensure_optional_real_directory(&root.join(".shadox"), "workspace metadata directory")?;
    ensure_optional_real_directory(store, "workspace metadata root")?;
    validate_metadata_store_subdirectories(store)
}

fn ensure_metadata_store_directories(root: &Path, store: &Path) -> anyhow::Result<()> {
    ensure_real_directory(&root.join(".shadox"), "workspace metadata directory")?;
    ensure_real_directory(store, "workspace metadata root")?;
    ensure_real_metadata_store_subdirectories(store)
}

fn validate_metadata_store_subdirectories(store: &Path) -> anyhow::Result<()> {
    ensure_optional_real_directory(
        &store.join(OBJECT_DIR),
        "workspace metadata objects directory",
    )?;
    ensure_optional_real_directory(
        &store.join(CHECKPOINT_DIR),
        "workspace metadata checkpoints directory",
    )?;
    ensure_optional_real_directory(
        &store.join(JOURNAL_DIR),
        "workspace metadata journals directory",
    )?;
    ensure_optional_real_directory(
        &store.join(JOURNAL_DIR).join(COMPACTED_DIR),
        "workspace metadata compacted journals directory",
    )?;
    ensure_optional_real_directory(
        &store.join(OPERATION_JOURNAL_DIR),
        "workspace metadata operation journals directory",
    )?;
    ensure_optional_real_directory(
        &store.join(OPERATION_JOURNAL_DIR).join(COMPACTED_DIR),
        "workspace metadata compacted operation journals directory",
    )?;
    ensure_optional_real_directory(
        &store.join(RESTORE_DIR),
        "workspace metadata restores directory",
    )?;
    ensure_optional_real_directory(&store.join(REF_DIR), "workspace metadata refs directory")
}

fn ensure_real_metadata_store_subdirectories(store: &Path) -> anyhow::Result<()> {
    ensure_real_directory(
        &store.join(OBJECT_DIR),
        "workspace metadata objects directory",
    )?;
    ensure_real_directory(
        &store.join(CHECKPOINT_DIR),
        "workspace metadata checkpoints directory",
    )?;
    ensure_real_directory(
        &store.join(JOURNAL_DIR),
        "workspace metadata journals directory",
    )?;
    ensure_real_directory(
        &store.join(JOURNAL_DIR).join(COMPACTED_DIR),
        "workspace metadata compacted journals directory",
    )?;
    ensure_real_directory(
        &store.join(OPERATION_JOURNAL_DIR),
        "workspace metadata operation journals directory",
    )?;
    ensure_real_directory(
        &store.join(OPERATION_JOURNAL_DIR).join(COMPACTED_DIR),
        "workspace metadata compacted operation journals directory",
    )?;
    ensure_real_directory(
        &store.join(RESTORE_DIR),
        "workspace metadata restores directory",
    )?;
    ensure_real_directory(&store.join(REF_DIR), "workspace metadata refs directory")
}

fn ensure_optional_real_directory(path: &Path, label: &str) -> anyhow::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(()),
        Ok(_) => Err(anyhow::anyhow!(
            "{label} is not a directory: {}",
            path.display()
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotADirectory => Err(anyhow::anyhow!(
            "{label} is not a directory: {}",
            path.display()
        )),
        Err(err) => Err(err.into()),
    }
}

fn ensure_real_directory(path: &Path, label: &str) -> anyhow::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(()),
        Ok(_) => Err(anyhow::anyhow!(
            "{label} is not a directory: {}",
            path.display()
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(path)?;
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotADirectory => Err(anyhow::anyhow!(
            "{label} is not a directory: {}",
            path.display()
        )),
        Err(err) => Err(err.into()),
    }
}

fn relative_string(root: &Path, path: &Path) -> anyhow::Result<String> {
    let relative = path.strip_prefix(root)?;
    let parts = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(value) => Some(value.to_string_lossy().to_string()),
            _ => None,
        })
        .collect::<Vec<_>>();
    Ok(parts.join("/"))
}

fn relative_path(relative: &str) -> PathBuf {
    relative.split('/').collect()
}

fn checked_relative_path(relative: &str) -> anyhow::Result<PathBuf> {
    if relative.is_empty() {
        return Err(anyhow::anyhow!("operation path must not be empty"));
    }
    let mut path = PathBuf::new();
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(value) => path.push(value),
            Component::CurDir => {}
            _ => {
                return Err(anyhow::anyhow!(
                    "operation path must be relative and stay inside the workspace: {relative}"
                ));
            }
        }
    }
    if path.as_os_str().is_empty() {
        return Err(anyhow::anyhow!("operation path must not be empty"));
    }
    Ok(path)
}

fn checked_restore_path(root: &Path, relative: &str) -> anyhow::Result<PathBuf> {
    let relative = checked_relative_path(relative)?;
    checked_child_path_with_policy(root, &relative, false)
}

fn checked_restore_target_path(root: &Path, relative: &str) -> anyhow::Result<PathBuf> {
    let relative = checked_relative_path(relative)?;
    checked_child_path_with_policy(root, &relative, true)
}

fn checked_child_path(root: &Path, relative: &Path) -> anyhow::Result<PathBuf> {
    checked_child_path_with_policy(root, relative, false)
}

fn checked_child_path_with_policy(
    root: &Path,
    relative: &Path,
    allow_final_symlink: bool,
) -> anyhow::Result<PathBuf> {
    let parts = relative
        .components()
        .map(|component| match component {
            Component::Normal(name) => Ok(name.to_owned()),
            _ => Err(anyhow::anyhow!(
                "restore path must stay inside the destination: {}",
                relative.display()
            )),
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let mut path = root.to_path_buf();
    for (index, name) in parts.iter().enumerate() {
        path.push(name);
        if allow_final_symlink && index + 1 == parts.len() {
            continue;
        }
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(anyhow::anyhow!(
                    "restore path must not traverse symlink: {}",
                    path.display()
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(path)
}

fn remove_workspace_path(path: &Path) -> anyhow::Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(true)
}

fn remove_non_file_restore_target(path: &Path) -> anyhow::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    if !metadata.is_file() {
        remove_workspace_path(path)?;
    }
    Ok(())
}

fn remove_non_dir_restore_target(path: &Path) -> anyhow::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    if !metadata.is_dir() {
        remove_workspace_path(path)?;
    }
    Ok(())
}

fn validate_store_file_stem(kind: &str, value: &str) -> anyhow::Result<()> {
    let is_safe = !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'));
    if is_safe {
        Ok(())
    } else {
        Err(anyhow::anyhow!("{kind} must be a safe file name: {value}"))
    }
}

fn checkpoint_file_stem(path: &Path) -> anyhow::Result<&str> {
    path.file_stem()
        .and_then(|value| value.to_str())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "checkpoint file has no valid UTF-8 stem: {}",
                path.display()
            )
        })
}

fn journal_file_stem(path: &Path) -> anyhow::Result<&str> {
    path.file_stem()
        .and_then(|value| value.to_str())
        .ok_or_else(|| anyhow::anyhow!("journal file has no valid UTF-8 stem: {}", path.display()))
}

fn read_regular_file_to_string(path: &Path) -> anyhow::Result<String> {
    Ok(String::from_utf8(read_regular_file_bytes(path)?)?)
}

fn read_optional_regular_file_to_string(path: &Path) -> anyhow::Result<Option<String>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if !metadata.is_file() {
        return Err(anyhow::anyhow!(
            "path is not a regular file: {}",
            path.display()
        ));
    }
    Ok(Some(String::from_utf8(fs::read(path)?)?))
}

fn path_exists_no_follow(path: &Path) -> anyhow::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn read_regular_file_bytes(path: &Path) -> anyhow::Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(anyhow::anyhow!(
            "path is not a regular file: {}",
            path.display()
        ));
    }
    Ok(fs::read(path)?)
}

fn path_to_slash_string(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(value) => Some(value.to_string_lossy().to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn canonical_candidate_path(path: &Path) -> anyhow::Result<PathBuf> {
    let mut cursor = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    if cursor.exists() {
        return Ok(fs::canonicalize(cursor)?);
    }

    let mut missing = Vec::new();
    while !cursor.exists() {
        let Some(name) = cursor.file_name() else {
            break;
        };
        missing.push(name.to_owned());
        if !cursor.pop() {
            break;
        }
    }

    let mut normalized = fs::canonicalize(cursor)?;
    for component in missing.iter().rev() {
        normalized.push(component);
    }
    Ok(normalized)
}

fn write_run_journal_file(path: &Path, events: &[WorkspaceJournalEvent]) -> anyhow::Result<()> {
    let mut contents = Vec::new();
    for event in events {
        serde_json::to_writer(&mut contents, event)?;
        contents.write_all(b"\n")?;
    }
    atomic_write(path, &contents)
}

/// Append a single operation event as one JSONL line using `O_APPEND`, then
/// fsync. This is O(1) per event — no read of the existing journal and no
/// full rewrite — so operation journaling scales linearly with event count
/// instead of quadratically. Atomicity of the single `write_all` plus the
/// workspace exclusive lock make this safe against concurrent appenders.
fn append_operation_journal_line(
    path: &Path,
    event: &WorkspaceOperationEvent,
) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(test)]
    if take_atomic_write_fault(path, AtomicWriteFault::AfterTempSync) {
        return Err(anyhow::anyhow!(
            "injected atomic write fault before append: {}",
            path.display()
        ));
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| {
            format!(
                "failed to open operation journal for append: {}",
                path.display()
            )
        })?;
    let mut contents = Vec::new();
    serde_json::to_writer(&mut contents, event)?;
    contents.push(b'\n');
    file.write_all(&contents)?;
    file.sync_all()?;
    Ok(())
}

fn write_operation_journal_file(
    path: &Path,
    events: &[WorkspaceOperationEvent],
) -> anyhow::Result<()> {
    let mut contents = Vec::new();
    for event in events {
        serde_json::to_writer(&mut contents, event)?;
        contents.write_all(b"\n")?;
    }
    atomic_write(path, &contents)
}

#[cfg(test)]
fn push_atomic_write_fault_for(path_fragment: Option<&'static str>, fault: AtomicWriteFault) {
    ATOMIC_WRITE_FAULTS.with(|faults| {
        faults.borrow_mut().push_back(AtomicWriteFaultSpec {
            phase: fault,
            path_fragment,
        });
    });
}

#[cfg(test)]
fn take_atomic_write_fault(path: &Path, fault: AtomicWriteFault) -> bool {
    ATOMIC_WRITE_FAULTS.with(|faults| {
        let mut faults = faults.borrow_mut();
        let matches = faults.front().is_some_and(|spec| {
            spec.phase == fault
                && spec
                    .path_fragment
                    .is_none_or(|fragment| path.to_string_lossy().contains(fragment))
        });
        if matches {
            faults.pop_front();
            true
        } else {
            false
        }
    })
}

fn atomic_write(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let parent = writable_parent(path);
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("path has no file name: {}", path.display()))?;
    let temp = parent.join(format!(
        ".{}.{}.tmp",
        file_name.to_string_lossy(),
        Uuid::new_v4().simple()
    ));
    #[cfg(test)]
    let mut preserve_temp_on_error = false;
    #[cfg(not(test))]
    let preserve_temp_on_error = false;

    let result = (|| -> anyhow::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        #[cfg(test)]
        if take_atomic_write_fault(path, AtomicWriteFault::AfterTempSync) {
            preserve_temp_on_error = true;
            return Err(anyhow::anyhow!(
                "injected atomic write fault after temp sync: {}",
                path.display()
            ));
        }
        install_temp_file(&temp, path)?;
        #[cfg(test)]
        if take_atomic_write_fault(path, AtomicWriteFault::AfterInstallBeforeParentSync) {
            return Err(anyhow::anyhow!(
                "injected atomic write fault after install before parent sync: {}",
                path.display()
            ));
        }
        sync_parent_dir(path)?;
        Ok(())
    })();

    if result.is_err() && !preserve_temp_on_error {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn install_temp_file(temp: &Path, path: &Path) -> anyhow::Result<()> {
    match fs::rename(temp, path) {
        Ok(()) => Ok(()),
        Err(rename_err) if path_exists_no_follow(path)? => {
            fs::remove_file(path)?;
            fs::rename(temp, path).map_err(|err| {
                anyhow::anyhow!(
                    "failed to replace {} after removing existing target: {err}; original rename error: {rename_err}",
                    path.display()
                )
            })
        }
        Err(err) => Err(anyhow::anyhow!(
            "failed to install {} atomically: {err}",
            path.display()
        )),
    }
}

fn writable_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn is_shadox_temp_file_name(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".tmp")
}

#[cfg(unix)]
fn sync_parent_dir(path: &Path) -> anyhow::Result<()> {
    File::open(writable_parent(path))?.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_parent_dir(_path: &Path) -> anyhow::Result<()> {
    Ok(())
}

fn path_depth(relative: &str) -> usize {
    relative.split('/').count()
}

fn should_ignore(relative: &str) -> bool {
    relative
        .split('/')
        .next()
        .is_some_and(|part| IGNORED_DIRS.contains(&part))
}

fn file_fingerprint(path: &Path) -> anyhow::Result<String> {
    let mut file = File::open(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(content_id(&bytes))
}

fn content_id(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn validate_content_id(value: &str) -> anyhow::Result<()> {
    if value.len() == 64
        && value
            .chars()
            .all(|ch| ch.is_ascii_digit() || matches!(ch, 'a'..='f'))
    {
        Ok(())
    } else {
        Err(anyhow::anyhow!("invalid content object id: {value}"))
    }
}

fn new_checkpoint_id() -> String {
    format!("ckpt_{}", Uuid::new_v4().simple())
}

fn epoch_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[cfg(target_os = "linux")]
    const OPERATION_REPLAY_UMASK_CHILD_ENV: &str = "SHADOX_OPERATION_REPLAY_UMASK_CHILD";

    #[cfg(target_os = "linux")]
    const CHECKPOINT_RESTORE_UMASK_CHILD_ENV: &str = "SHADOX_CHECKPOINT_RESTORE_UMASK_CHILD";

    #[cfg(unix)]
    #[test]
    fn atomic_write_replaces_dangling_symlink_leaf() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let target = dir.path().join("target.txt");
        let missing = dir.path().join("missing-target.txt");
        symlink(&missing, &target).unwrap();

        assert!(path_exists_no_follow(&target).unwrap());
        assert!(!target.exists());

        atomic_write(&target, b"payload").unwrap();

        assert!(fs::symlink_metadata(&target).unwrap().is_file());
        assert_eq!(fs::read(&target).unwrap(), b"payload");
        assert!(fs::symlink_metadata(&missing).is_err());
    }

    #[test]
    fn gc_removes_checkpoint_temp_file_left_by_interrupted_atomic_write() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        push_atomic_write_fault_for(Some(CHECKPOINT_DIR), AtomicWriteFault::AfterTempSync);
        let error = store
            .create_checkpoint(Some("interrupted".to_string()), None, true)
            .unwrap_err();
        assert!(
            error.to_string().contains("injected atomic write fault"),
            "{error:?}"
        );

        let checkpoint_dir = store.store.join(CHECKPOINT_DIR);
        let temp_files = fs::read_dir(&checkpoint_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(is_shadox_temp_file_name)
            })
            .collect::<Vec<_>>();
        assert_eq!(temp_files.len(), 1);
        assert!(store.verify().unwrap().ok);

        let gc = store.gc().unwrap();

        assert_eq!(gc.removed_temp_files, 1);
        assert!(
            fs::read_dir(&checkpoint_dir)
                .unwrap()
                .filter_map(Result::ok)
                .all(|entry| entry
                    .file_name()
                    .to_str()
                    .is_none_or(|name| !is_shadox_temp_file_name(name)))
        );
        assert!(store.verify().unwrap().ok);
    }

    #[test]
    fn checkpoint_is_valid_after_install_before_parent_sync_fault() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        push_atomic_write_fault_for(
            Some(CHECKPOINT_DIR),
            AtomicWriteFault::AfterInstallBeforeParentSync,
        );
        let error = store
            .create_checkpoint(Some("installed".to_string()), None, true)
            .unwrap_err();
        assert!(
            error.to_string().contains("injected atomic write fault"),
            "{error:?}"
        );

        let checkpoints = store.list_checkpoints().unwrap();
        assert_eq!(checkpoints.len(), 1);
        assert_eq!(checkpoints[0].message.as_deref(), Some("installed"));
        assert_eq!(store.head().unwrap(), None);
        assert!(store.verify().unwrap().ok);
    }

    #[test]
    fn gc_removes_unreferenced_object_after_append_fault() {
        // Append-only journaling writes events via O_APPEND instead of an
        // atomic temp+rename, so a faulted append leaves no journal temp file;
        // it leaves only the already-stored payload object, now unreferenced.
        // GC must reclaim that orphan object.
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        push_atomic_write_fault_for(Some(OPERATION_JOURNAL_DIR), AtomicWriteFault::AfterTempSync);
        let error = store
            .append_write_operation(run_id, base.checkpoint_id, "a.txt", 6, b"rust")
            .unwrap_err();
        assert!(
            error.to_string().contains("injected atomic write fault"),
            "{error:?}"
        );

        let object = content_id(b"rust");
        assert!(store.object_path(&object).exists());
        assert!(!store.operation_journal_path(&run_id.to_string()).exists());

        let gc = store.gc().unwrap();

        assert_eq!(gc.removed_objects, 1);
        assert_eq!(gc.removed_temp_files, 0);
        assert!(!store.object_path(&object).exists());
        assert!(store.verify().unwrap().ok);
    }

    #[test]
    fn gc_preserves_objects_referenced_only_by_operation_journal() {
        // An object referenced solely by an uncommitted operation journal (for
        // example an in-flight FUSE session) must survive GC. Without counting
        // operation-journal references, GC would delete the payload and break a
        // later op-replay/restore.
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "base").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_write_operation(
                run_id,
                base.checkpoint_id,
                "a.txt",
                0,
                b"uncommitted payload",
            )
            .unwrap();
        let object = content_id(b"uncommitted payload");
        assert_ne!(object, content_id(b"base"));
        assert!(store.object_path(&object).exists());

        let gc = store.gc().unwrap();
        assert_eq!(gc.removed_objects, 0);
        assert!(
            store.object_path(&object).exists(),
            "GC deleted an object still referenced by an operation journal"
        );
    }

    #[test]
    fn mutable_workspace_store_shares_lock_within_process() {
        // The workspace flock serializes across processes but is *shared within
        // one process*, so a run's transaction can coexist with its FUSE
        // recorder. Cross-process exclusion is still enforced by the flock (the
        // first opener in each process calls try_lock_exclusive).
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();

        let first = WorkspaceStore::open(&workspace).unwrap();
        // A second open in the same process shares the lock rather than failing.
        let second = WorkspaceStore::open(&workspace).unwrap();
        let readonly = WorkspaceStore::open_read_only(&workspace).unwrap();
        assert!(readonly.status().unwrap().changes.is_empty());

        // While any holder remains, the shared lock is still held.
        drop(first);
        let third = WorkspaceStore::open(&workspace).unwrap();

        // After every holder drops, a fresh open reacquires cleanly.
        drop(second);
        drop(third);
        WorkspaceStore::open(&workspace).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn workspace_store_rejects_symlink_lock_file() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside-lock");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir_all(workspace.join(STORE_DIR)).unwrap();
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, workspace.join(STORE_DIR).join(LOCK_FILE)).unwrap();

        let error = match WorkspaceStore::open(&workspace) {
            Ok(_) => panic!("WorkspaceStore::open accepted a symlink lock file"),
            Err(error) => error,
        };

        assert!(
            error
                .to_string()
                .contains("workspace metadata lock is not a regular file"),
            "{error:?}"
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
    }

    #[test]
    fn read_only_workspace_store_rejects_mutating_operations() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        {
            let store = WorkspaceStore::open(&workspace).unwrap();
            store.init_report().unwrap();
        }

        let readonly = WorkspaceStore::open_read_only(&workspace).unwrap();
        let error = readonly
            .create_checkpoint(None, None, true)
            .expect_err("read-only store should reject checkpoint creation");
        assert!(error.to_string().contains("opened read-only"), "{error:?}");
    }

    #[cfg(unix)]
    #[test]
    fn workspace_replace_rejects_bad_restore_source_before_removing_live_files() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let source = dir.path().join("source");
        let outside = dir.path().join("outside.txt");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&source).unwrap();
        fs::write(workspace.join("keep.txt"), "live").unwrap();
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, source.join("bad-link")).unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let error = replace_workspace_from_dir(&store, &source).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("restore source path must not be a symlink"),
            "{error:?}"
        );
        assert_eq!(
            fs::read_to_string(workspace.join("keep.txt")).unwrap(),
            "live"
        );
    }

    #[test]
    fn checkpoint_diff_and_rollback_restore_workspace() {
        let dir = tempdir().unwrap();
        let workspace = dir.path();
        fs::write(workspace.join("a.txt"), "one").unwrap();
        fs::create_dir(workspace.join("src")).unwrap();
        fs::write(workspace.join("src/lib.rs"), "old").unwrap();

        let store = WorkspaceStore::open(workspace).unwrap();
        let before = store
            .create_checkpoint(Some("before".to_string()), None, true)
            .unwrap();

        fs::write(workspace.join("a.txt"), "two").unwrap();
        fs::write(workspace.join("new.txt"), "new").unwrap();
        fs::remove_file(workspace.join("src/lib.rs")).unwrap();

        let after = store
            .create_checkpoint(Some("after".to_string()), None, true)
            .unwrap();
        let diff = store
            .diff_checkpoints(&before.checkpoint_id, &after.checkpoint_id)
            .unwrap();

        assert_eq!(diff.changes.len(), 3);
        assert!(
            diff.changes
                .iter()
                .any(|change| change.kind == WorkspaceChangeKind::Modified)
        );
        assert_eq!(store.head().unwrap(), Some(after.checkpoint_id));

        let rollback = store.rollback(&before.checkpoint_id).unwrap();
        assert_eq!(rollback.restored_files, 2);
        assert_eq!(store.head().unwrap(), Some(before.checkpoint_id));
        assert_eq!(fs::read_to_string(workspace.join("a.txt")).unwrap(), "one");
        assert_eq!(
            fs::read_to_string(workspace.join("src/lib.rs")).unwrap(),
            "old"
        );
        assert!(!workspace.join("new.txt").exists());
    }

    #[test]
    fn rollback_replaces_directory_with_checkpoint_file() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();
        fs::remove_file(workspace.join("a.txt")).unwrap();
        fs::create_dir(workspace.join("a.txt")).unwrap();
        fs::write(workspace.join("a.txt/nested.txt"), "nested").unwrap();

        let report = store.rollback(&checkpoint.checkpoint_id).unwrap();

        assert_eq!(report.restored_files, 1);
        assert_eq!(fs::read_to_string(workspace.join("a.txt")).unwrap(), "one");
    }

    #[test]
    fn rollback_replaces_file_with_checkpoint_directory() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(workspace.join("src")).unwrap();
        fs::write(workspace.join("src/lib.rs"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();
        fs::remove_dir_all(workspace.join("src")).unwrap();
        fs::write(workspace.join("src"), "file placeholder").unwrap();

        let report = store.rollback(&checkpoint.checkpoint_id).unwrap();

        assert_eq!(report.restored_dirs, 1);
        assert_eq!(
            fs::read_to_string(workspace.join("src/lib.rs")).unwrap(),
            "one"
        );
    }

    #[test]
    fn rollback_clears_interrupt_marker_on_success() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();

        store.rollback(&checkpoint.checkpoint_id).unwrap();

        assert!(
            store.read_rollback_marker().unwrap().is_none(),
            "a completed rollback must clear its interrupt marker"
        );
        let verify = store.verify().unwrap();
        assert!(verify.ok, "verify should be ok after a completed rollback");
        assert!(verify.interrupted_rollback.is_empty());
    }

    #[test]
    fn verify_flags_interrupted_rollback_marker() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();
        // Simulate a crash that left the marker behind mid-rollback.
        store
            .write_rollback_marker(&checkpoint.checkpoint_id)
            .unwrap();

        let verify = store.verify().unwrap();
        assert!(
            !verify.ok,
            "an interrupted rollback marker must fail verify"
        );
        assert_eq!(verify.interrupted_rollback.len(), 1);
        assert!(
            verify.interrupted_rollback[0].contains(&checkpoint.checkpoint_id),
            "the advisory should name the target checkpoint: {:?}",
            verify.interrupted_rollback
        );
    }

    #[test]
    fn rollback_recovers_from_interrupt_marker() {
        // A crashed rollback leaves a marker; re-running rollback is idempotent
        // and must complete the recovery, clearing the marker and restoring ok.
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        store
            .write_rollback_marker(&checkpoint.checkpoint_id)
            .unwrap();

        store.rollback(&checkpoint.checkpoint_id).unwrap();
        assert!(
            store.read_rollback_marker().unwrap().is_none(),
            "re-running rollback must clear a stale interrupt marker"
        );
        assert!(store.verify().unwrap().ok);
        assert_eq!(fs::read_to_string(workspace.join("a.txt")).unwrap(), "one");
    }

    #[cfg(unix)]
    #[test]
    fn rollback_replaces_symlink_leaf_with_checkpoint_file_without_touching_target() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();
        fs::write(outside.join("target.txt"), "outside").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();
        fs::remove_file(workspace.join("a.txt")).unwrap();
        symlink(outside.join("target.txt"), workspace.join("a.txt")).unwrap();

        let report = store.rollback(&checkpoint.checkpoint_id).unwrap();

        assert_eq!(report.restored_files, 1);
        assert_eq!(fs::read_to_string(workspace.join("a.txt")).unwrap(), "one");
        assert_eq!(
            fs::read_to_string(outside.join("target.txt")).unwrap(),
            "outside"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rollback_replaces_symlink_leaf_with_checkpoint_directory_without_touching_target() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::create_dir(workspace.join("src")).unwrap();
        fs::write(workspace.join("src/lib.rs"), "one").unwrap();
        fs::write(outside.join("keep.txt"), "outside").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();
        fs::remove_dir_all(workspace.join("src")).unwrap();
        symlink(&outside, workspace.join("src")).unwrap();

        let report = store.rollback(&checkpoint.checkpoint_id).unwrap();

        assert_eq!(report.restored_dirs, 1);
        assert_eq!(
            fs::read_to_string(workspace.join("src/lib.rs")).unwrap(),
            "one"
        );
        assert_eq!(
            fs::read_to_string(outside.join("keep.txt")).unwrap(),
            "outside"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rollback_replaces_workspace_symlink_parent_without_touching_target() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::create_dir(workspace.join("link")).unwrap();
        fs::write(workspace.join("link/a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let mut checkpoint = store.create_checkpoint(None, None, true).unwrap();
        checkpoint.entries.remove("link");
        store.write_checkpoint(&checkpoint).unwrap();
        fs::remove_dir_all(workspace.join("link")).unwrap();
        symlink(&outside, workspace.join("link")).unwrap();

        let report = store.rollback(&checkpoint.checkpoint_id).unwrap();

        assert_eq!(report.restored_files, 1);
        assert_eq!(
            fs::read_to_string(workspace.join("link/a.txt")).unwrap(),
            "one"
        );
        assert!(!outside.join("a.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn rollback_removes_untracked_workspace_symlink_without_touching_target() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();
        fs::write(outside.join("keep.txt"), "keep").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();
        symlink(&outside, workspace.join("stray-link")).unwrap();

        let report = store.rollback(&checkpoint.checkpoint_id).unwrap();

        assert_eq!(report.removed_paths, 1);
        assert!(fs::symlink_metadata(workspace.join("stray-link")).is_err());
        assert_eq!(
            fs::read_to_string(outside.join("keep.txt")).unwrap(),
            "keep"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rollback_removes_untracked_special_file() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store
            .create_checkpoint(Some("base".to_string()), None, true)
            .unwrap();
        let fifo = workspace.join("events.fifo");
        let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        let result = unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) };
        assert_eq!(
            result,
            0,
            "mkfifo failed: {}",
            std::io::Error::last_os_error()
        );

        let report = store.rollback(&checkpoint.checkpoint_id).unwrap();

        assert_eq!(report.removed_paths, 1);
        assert!(!fifo.exists());
        assert!(fs::symlink_metadata(&fifo).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn checkpoint_restore_dirs_use_stable_default_mode_after_process_umask() {
        if let Some(root) = std::env::var_os(CHECKPOINT_RESTORE_UMASK_CHILD_ENV) {
            run_checkpoint_restore_umask_child(Path::new(&root));
            return;
        }

        let dir = tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("checkpoint_restore_dirs_use_stable_default_mode_after_process_umask")
            .arg("--nocapture")
            .env(CHECKPOINT_RESTORE_UMASK_CHILD_ENV, dir.path())
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "child test failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(target_os = "linux")]
    fn run_checkpoint_restore_umask_child(root: &Path) {
        use std::os::unix::fs::PermissionsExt;

        let previous = unsafe { libc::umask(0o077) };
        let result = (|| {
            let workspace = root.join("workspace");
            let view = root.join("view");
            fs::create_dir(&workspace)?;
            fs::create_dir_all(workspace.join("src/nested"))?;
            fs::write(workspace.join("src/nested/lib.rs"), "pub fn demo() {}\n")?;
            let store = WorkspaceStore::open(&workspace)?;
            let checkpoint = store.create_checkpoint(Some("base".to_string()), None, true)?;

            fs::remove_dir_all(workspace.join("src"))?;
            store.rollback(&checkpoint.checkpoint_id)?;
            store.materialize(&checkpoint.checkpoint_id, &view, false)?;

            for dir in [
                workspace.join("src"),
                workspace.join("src/nested"),
                view.join("src"),
                view.join("src/nested"),
            ] {
                assert_eq!(
                    fs::metadata(&dir)?.permissions().mode() & 0o777,
                    0o777,
                    "{}",
                    dir.display()
                );
            }
            anyhow::Ok(())
        })();
        unsafe {
            libc::umask(previous);
        }
        result.unwrap();
    }

    #[test]
    fn diff_detects_file_rename() {
        let dir = tempdir().unwrap();
        let workspace = dir.path();
        fs::write(workspace.join("old.txt"), "same").unwrap();

        let store = WorkspaceStore::open(workspace).unwrap();
        let before = store.create_checkpoint(None, None, true).unwrap();

        fs::rename(workspace.join("old.txt"), workspace.join("new.txt")).unwrap();
        let after = store.create_checkpoint(None, None, false).unwrap();
        let diff = store
            .diff_checkpoints(&before.checkpoint_id, &after.checkpoint_id)
            .unwrap();

        assert_eq!(diff.changes.len(), 1);
        assert_eq!(diff.changes[0].kind, WorkspaceChangeKind::Renamed);
        assert_eq!(diff.changes[0].source_path.as_deref(), Some("old.txt"));
        assert_eq!(diff.changes[0].path, "new.txt");
    }

    #[test]
    fn checkpoint_create_report_updates_head_without_source_run() {
        let dir = tempdir().unwrap();
        let workspace = dir.path();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(workspace).unwrap();
        let report = store
            .create_checkpoint_with_commit_report(Some("base".to_string()), None)
            .unwrap();

        assert_eq!(report.checkpoint.message.as_deref(), Some("base"));
        assert!(report.commit.is_none());
        let summary = report.summary();
        assert_eq!(summary.schema_version, SCHEMA_VERSION);
        assert_eq!(summary.kind, "shadox.fs_checkpoint");
        assert_eq!(summary.checkpoint.message.as_deref(), Some("base"));
        assert!(summary.compact.is_none());
        assert_eq!(
            store.head().unwrap().as_deref(),
            Some(report.checkpoint.checkpoint_id.as_str())
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn checkpoint_rejects_unsupported_special_file() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempdir().unwrap();
        let workspace = dir.path();
        let fifo = workspace.join("events.fifo");
        let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        let result = unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) };
        assert_eq!(
            result,
            0,
            "mkfifo failed: {}",
            std::io::Error::last_os_error()
        );
        let store = WorkspaceStore::open(workspace).unwrap();

        let error = store
            .create_checkpoint(Some("with fifo".to_string()), None, true)
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("unsupported workspace file type")
        );
        assert!(store.head().unwrap().is_none());
        assert!(fs::symlink_metadata(&fifo).is_ok());
    }

    #[test]
    fn verify_and_gc_report_store_health() {
        let dir = tempdir().unwrap();
        let workspace = dir.path();
        fs::write(workspace.join("keep.txt"), "keep").unwrap();

        let store = WorkspaceStore::open(workspace).unwrap();
        store.create_checkpoint(None, None, true).unwrap();

        let stray = store.store.join(OBJECT_DIR).join(content_id(b"stray"));
        fs::write(&stray, "stray").unwrap();
        let non_object = store.store.join(OBJECT_DIR).join("scratch.tmp");
        fs::write(&non_object, "keep").unwrap();
        let temp = store
            .store
            .join(CHECKPOINT_DIR)
            .join(".ckpt_partial.json.123.tmp");
        fs::write(&temp, "partial").unwrap();

        let verify = store.verify().unwrap();
        assert!(verify.ok);
        assert_eq!(verify.checkpoint_count, 1);
        assert_eq!(verify.object_count, 2);

        let gc = store.gc().unwrap();
        assert_eq!(gc.removed_objects, 1);
        assert_eq!(gc.removed_invalid_objects, 1);
        assert_eq!(gc.removed_temp_files, 1);
        assert_eq!(gc.removed_temp_bytes, "partial".len() as u64);
        assert!(!stray.exists());
        assert!(!non_object.exists());
        assert!(!temp.exists());
    }

    #[test]
    fn prune_checkpoints_keeps_latest_and_reclaims_old_objects() {
        let dir = tempdir().unwrap();
        let workspace = dir.path();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(workspace).unwrap();
        let first = store
            .create_checkpoint(Some("first".to_string()), None, true)
            .unwrap();
        while epoch_millis() <= first.created_at {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        fs::write(workspace.join("a.txt"), "two").unwrap();
        let second = store
            .create_checkpoint(Some("second".to_string()), None, true)
            .unwrap();
        while epoch_millis() <= second.created_at {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        fs::write(workspace.join("a.txt"), "three").unwrap();
        let third = store
            .create_checkpoint(Some("third".to_string()), None, true)
            .unwrap();

        let report = store.prune_checkpoints(1).unwrap();

        assert_eq!(report.keep_last, 1);
        assert_eq!(
            report.retained_checkpoints,
            vec![third.checkpoint_id.clone()]
        );
        assert_eq!(
            report
                .removed_checkpoints
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([first.checkpoint_id.clone(), second.checkpoint_id.clone()])
        );
        assert_eq!(
            report.rewritten_checkpoints,
            vec![third.checkpoint_id.clone()]
        );
        assert_eq!(report.gc.removed_objects, 2);
        assert!(!store.object_path(&content_id(b"one")).exists());
        assert!(!store.object_path(&content_id(b"two")).exists());
        assert!(store.object_path(&content_id(b"three")).exists());
        assert_eq!(store.head().unwrap(), Some(third.checkpoint_id));
        assert!(store.verify().unwrap().ok);
        assert_eq!(store.list_checkpoints().unwrap().len(), 1);
    }

    #[test]
    fn prune_checkpoints_always_retains_current_head() {
        let dir = tempdir().unwrap();
        let workspace = dir.path();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(workspace).unwrap();
        let head = store
            .create_checkpoint(Some("head".to_string()), None, true)
            .unwrap();
        while epoch_millis() <= head.created_at {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        fs::write(workspace.join("a.txt"), "two").unwrap();
        let candidate = store
            .create_checkpoint(Some("candidate".to_string()), None, false)
            .unwrap();

        let report = store.prune_checkpoints(1).unwrap();

        assert_eq!(
            report
                .retained_checkpoints
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([candidate.checkpoint_id.clone(), head.checkpoint_id.clone()])
        );
        assert!(report.removed_checkpoints.is_empty());
        assert_eq!(store.head().unwrap(), Some(head.checkpoint_id));
        assert!(store.verify().unwrap().ok);
    }

    #[test]
    fn open_read_only_does_not_initialize_empty_workspace() {
        let dir = tempdir().unwrap();
        let store = WorkspaceStore::open_read_only(dir.path()).unwrap();

        let status = store.status().unwrap();
        let checkpoints = store.list_checkpoints().unwrap();
        let verify = store.verify().unwrap();

        assert_eq!(status.head, None);
        assert!(!status.dirty);
        assert!(status.changes.is_empty());
        assert!(checkpoints.is_empty());
        assert!(verify.ok);
        assert_eq!(verify.checkpoint_count, 0);
        assert_eq!(verify.object_count, 0);
        assert!(!dir.path().join(".shadox/fs").exists());
    }

    #[test]
    fn workspace_store_rejects_file_workspace_root() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace-file");
        fs::write(&workspace, "not a directory").unwrap();

        let write_error = match WorkspaceStore::open(&workspace) {
            Ok(_) => panic!("WorkspaceStore::open accepted a file workspace root"),
            Err(err) => err,
        };
        assert!(
            write_error
                .to_string()
                .contains("workspace root is not a directory"),
            "{write_error:?}"
        );
        let read_error = match WorkspaceStore::open_read_only(&workspace) {
            Ok(_) => panic!("WorkspaceStore::open_read_only accepted a file workspace root"),
            Err(err) => err,
        };
        assert!(
            read_error
                .to_string()
                .contains("workspace root is not a directory"),
            "{read_error:?}"
        );
        assert!(!dir.path().join("workspace-file/.shadox").exists());
    }

    #[test]
    fn workspace_store_rejects_file_metadata_root() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(workspace.join(".shadox")).unwrap();
        fs::write(workspace.join(".shadox/fs"), "not a directory").unwrap();

        let write_error = match WorkspaceStore::open(&workspace) {
            Ok(_) => panic!("WorkspaceStore::open accepted a file metadata root"),
            Err(err) => err,
        };
        assert!(
            write_error
                .to_string()
                .contains("workspace metadata root is not a directory"),
            "{write_error:?}"
        );
        let read_error = match WorkspaceStore::open_read_only(&workspace) {
            Ok(_) => panic!("WorkspaceStore::open_read_only accepted a file metadata root"),
            Err(err) => err,
        };
        assert!(
            read_error
                .to_string()
                .contains("workspace metadata root is not a directory"),
            "{read_error:?}"
        );
        assert_eq!(
            fs::read_to_string(workspace.join(".shadox/fs")).unwrap(),
            "not a directory"
        );
    }

    #[test]
    fn workspace_store_rejects_file_metadata_directory() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join(".shadox"), "not a directory").unwrap();

        let write_error = match WorkspaceStore::open(&workspace) {
            Ok(_) => panic!("WorkspaceStore::open accepted a file metadata directory"),
            Err(err) => err,
        };
        assert!(
            write_error
                .to_string()
                .contains("workspace metadata directory is not a directory"),
            "{write_error:?}"
        );
        let read_error = match WorkspaceStore::open_read_only(&workspace) {
            Ok(_) => panic!("WorkspaceStore::open_read_only accepted a file metadata directory"),
            Err(err) => err,
        };
        assert!(
            read_error
                .to_string()
                .contains("workspace metadata directory is not a directory"),
            "{read_error:?}"
        );
        assert_eq!(
            fs::read_to_string(workspace.join(".shadox")).unwrap(),
            "not a directory"
        );
    }

    #[test]
    fn workspace_store_rejects_file_metadata_subdirectory() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir_all(workspace.join(".shadox/fs")).unwrap();
        fs::write(workspace.join(".shadox/fs/objects"), "not a directory").unwrap();

        let write_error = match WorkspaceStore::open(&workspace) {
            Ok(_) => panic!("WorkspaceStore::open accepted a file metadata subdirectory"),
            Err(err) => err,
        };
        assert!(
            write_error
                .to_string()
                .contains("workspace metadata objects directory is not a directory"),
            "{write_error:?}"
        );
        let read_error = match WorkspaceStore::open_read_only(&workspace) {
            Ok(_) => panic!("WorkspaceStore::open_read_only accepted a file metadata subdirectory"),
            Err(err) => err,
        };
        assert!(
            read_error
                .to_string()
                .contains("workspace metadata objects directory is not a directory"),
            "{read_error:?}"
        );
        assert_eq!(
            fs::read_to_string(workspace.join(".shadox/fs/objects")).unwrap(),
            "not a directory"
        );
    }

    #[test]
    fn workspace_store_rejects_file_compacted_metadata_subdirectory() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir_all(workspace.join(".shadox/fs/journals")).unwrap();
        fs::write(
            workspace.join(".shadox/fs/journals/compacted"),
            "not a directory",
        )
        .unwrap();

        let write_error = match WorkspaceStore::open(&workspace) {
            Ok(_) => panic!("WorkspaceStore::open accepted a file compacted metadata directory"),
            Err(err) => err,
        };
        assert!(
            write_error
                .to_string()
                .contains("workspace metadata compacted journals directory is not a directory"),
            "{write_error:?}"
        );
        let read_error = match WorkspaceStore::open_read_only(&workspace) {
            Ok(_) => {
                panic!(
                    "WorkspaceStore::open_read_only accepted a file compacted metadata directory"
                )
            }
            Err(err) => err,
        };
        assert!(
            read_error
                .to_string()
                .contains("workspace metadata compacted journals directory is not a directory"),
            "{read_error:?}"
        );
        assert_eq!(
            fs::read_to_string(workspace.join(".shadox/fs/journals/compacted")).unwrap(),
            "not a directory"
        );
    }

    #[cfg(unix)]
    #[test]
    fn workspace_store_rejects_symlink_metadata_root() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside-metadata");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::create_dir(workspace.join(".shadox")).unwrap();
        symlink(&outside, workspace.join(".shadox/fs")).unwrap();

        let write_error = match WorkspaceStore::open(&workspace) {
            Ok(_) => panic!("WorkspaceStore::open accepted a symlink metadata root"),
            Err(err) => err,
        };
        assert!(
            write_error
                .to_string()
                .contains("workspace metadata root is not a directory"),
            "{write_error:?}"
        );
        let read_error = match WorkspaceStore::open_read_only(&workspace) {
            Ok(_) => panic!("WorkspaceStore::open_read_only accepted a symlink metadata root"),
            Err(err) => err,
        };
        assert!(
            read_error
                .to_string()
                .contains("workspace metadata root is not a directory"),
            "{read_error:?}"
        );
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn workspace_store_rejects_symlink_metadata_directory() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside-metadata");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&outside).unwrap();
        symlink(&outside, workspace.join(".shadox")).unwrap();

        let write_error = match WorkspaceStore::open(&workspace) {
            Ok(_) => panic!("WorkspaceStore::open accepted a symlink metadata directory"),
            Err(err) => err,
        };
        assert!(
            write_error
                .to_string()
                .contains("workspace metadata directory is not a directory"),
            "{write_error:?}"
        );
        let read_error = match WorkspaceStore::open_read_only(&workspace) {
            Ok(_) => panic!("WorkspaceStore::open_read_only accepted a symlink metadata directory"),
            Err(err) => err,
        };
        assert!(
            read_error
                .to_string()
                .contains("workspace metadata directory is not a directory"),
            "{read_error:?}"
        );
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn workspace_store_rejects_symlink_metadata_subdirectory() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside-objects");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::create_dir_all(workspace.join(".shadox/fs")).unwrap();
        symlink(&outside, workspace.join(".shadox/fs/objects")).unwrap();

        let write_error = match WorkspaceStore::open(&workspace) {
            Ok(_) => panic!("WorkspaceStore::open accepted a symlink metadata subdirectory"),
            Err(err) => err,
        };
        assert!(
            write_error
                .to_string()
                .contains("workspace metadata objects directory is not a directory"),
            "{write_error:?}"
        );
        let read_error = match WorkspaceStore::open_read_only(&workspace) {
            Ok(_) => {
                panic!("WorkspaceStore::open_read_only accepted a symlink metadata subdirectory")
            }
            Err(err) => err,
        };
        assert!(
            read_error
                .to_string()
                .contains("workspace metadata objects directory is not a directory"),
            "{read_error:?}"
        );
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn workspace_store_rejects_symlink_compacted_metadata_subdirectory() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside-compacted-journals");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::create_dir_all(workspace.join(".shadox/fs/journals")).unwrap();
        symlink(&outside, workspace.join(".shadox/fs/journals/compacted")).unwrap();

        let write_error = match WorkspaceStore::open(&workspace) {
            Ok(_) => {
                panic!("WorkspaceStore::open accepted a symlink compacted metadata directory")
            }
            Err(err) => err,
        };
        assert!(
            write_error
                .to_string()
                .contains("workspace metadata compacted journals directory is not a directory"),
            "{write_error:?}"
        );
        let read_error = match WorkspaceStore::open_read_only(&workspace) {
            Ok(_) => {
                panic!(
                    "WorkspaceStore::open_read_only accepted a symlink compacted metadata directory"
                )
            }
            Err(err) => err,
        };
        assert!(
            read_error
                .to_string()
                .contains("workspace metadata compacted journals directory is not a directory"),
            "{read_error:?}"
        );
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn gc_ignores_object_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside-object");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("keep.txt"), "keep").unwrap();
        fs::write(&outside, "stray").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        store.create_checkpoint(None, None, true).unwrap();
        let stray_object = content_id(b"stray");
        let stray_path = store.object_path(&stray_object);
        symlink(&outside, &stray_path).unwrap();

        let gc = store.gc().unwrap();

        assert_eq!(gc.removed_objects, 0);
        assert!(
            fs::symlink_metadata(&stray_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "stray");
    }

    #[test]
    fn verify_reports_object_path_that_is_not_a_file() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        store.create_checkpoint(None, None, true).unwrap();
        let object = content_id(b"one");
        fs::remove_file(store.object_path(&object)).unwrap();
        fs::create_dir(store.object_path(&object)).unwrap();

        let verify = store.verify().unwrap();

        assert!(!verify.ok);
        assert!(verify.missing_objects.is_empty());
        assert_eq!(verify.corrupt_objects, vec![object]);
    }

    #[cfg(unix)]
    #[test]
    fn object_symlink_is_corrupt_and_not_restored() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let view = dir.path().join("view");
        let outside = dir.path().join("outside-object");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();
        fs::write(&outside, "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();
        let object = content_id(b"one");
        fs::remove_file(store.object_path(&object)).unwrap();
        symlink(&outside, store.object_path(&object)).unwrap();

        let verify = store.verify().unwrap();
        assert!(!verify.ok);
        assert!(verify.missing_objects.is_empty());
        assert_eq!(verify.corrupt_objects, vec![object]);
        assert_eq!(verify.object_count, 0);

        let error = store
            .materialize(&checkpoint.checkpoint_id, &view, false)
            .unwrap_err();
        assert!(
            error.to_string().contains("not a regular file"),
            "{error:?}"
        );
        assert!(!view.exists());
    }

    #[cfg(unix)]
    #[test]
    fn checkpoint_rewrites_object_symlink_to_regular_file() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside-object");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();
        fs::write(&outside, "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let object = content_id(b"one");
        symlink(&outside, store.object_path(&object)).unwrap();

        let checkpoint = store.create_checkpoint(None, None, true).unwrap();

        assert!(checkpoint.entries.contains_key("a.txt"));
        assert!(
            !fs::symlink_metadata(store.object_path(&object))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(store.object_path(&object)).unwrap(), b"one");
        assert!(store.verify().unwrap().ok);
    }

    #[test]
    fn checkpoint_rewrites_object_directory_to_regular_file() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let object = content_id(b"one");
        fs::create_dir(store.object_path(&object)).unwrap();
        fs::write(store.object_path(&object).join("nested"), "ignored").unwrap();

        let checkpoint = store.create_checkpoint(None, None, true).unwrap();

        assert!(checkpoint.entries.contains_key("a.txt"));
        assert!(store.object_path(&object).is_file());
        assert_eq!(fs::read(store.object_path(&object)).unwrap(), b"one");
        assert!(store.verify().unwrap().ok);
    }

    #[test]
    fn checkpoint_rewrites_corrupt_content_addressed_object() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let object = content_id(b"one");
        fs::write(store.object_path(&object), "corrupt").unwrap();

        let checkpoint = store.create_checkpoint(None, None, true).unwrap();

        assert!(checkpoint.entries.contains_key("a.txt"));
        assert_eq!(fs::read(store.object_path(&object)).unwrap(), b"one");
        assert!(store.verify().unwrap().ok);
    }

    #[test]
    fn rollback_rejects_corrupt_object_without_overwriting_workspace_file() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();
        let object = content_id(b"one");
        fs::write(workspace.join("a.txt"), "current").unwrap();
        fs::write(workspace.join("extra.txt"), "keep").unwrap();
        let after = store.create_checkpoint(None, None, true).unwrap();
        fs::write(store.object_path(&object), "corrupt").unwrap();

        let error = store.rollback(&checkpoint.checkpoint_id).unwrap_err();

        assert!(
            error.to_string().contains("corrupt object content"),
            "{error:?}"
        );
        assert_eq!(
            fs::read_to_string(workspace.join("a.txt")).unwrap(),
            "current"
        );
        assert_eq!(
            fs::read_to_string(workspace.join("extra.txt")).unwrap(),
            "keep"
        );
        assert_eq!(store.head().unwrap(), Some(after.checkpoint_id));
    }

    #[test]
    fn rollback_rejects_unwritable_head_ref_before_mutating_workspace() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();
        fs::write(workspace.join("a.txt"), "current").unwrap();
        fs::write(workspace.join("extra.txt"), "keep").unwrap();
        fs::remove_file(store.head_path()).unwrap();
        fs::create_dir(store.head_path()).unwrap();

        let error = store.rollback(&checkpoint.checkpoint_id).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("workspace metadata head ref is not a regular file"),
            "{error:?}"
        );
        assert_eq!(
            fs::read_to_string(workspace.join("a.txt")).unwrap(),
            "current"
        );
        assert_eq!(
            fs::read_to_string(workspace.join("extra.txt")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn materialize_rejects_corrupt_object_without_writing_bad_file() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let view = dir.path().join("view");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();
        fs::write(workspace.join("b.txt"), "two").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();
        let object = content_id(b"two");
        fs::write(store.object_path(&object), "corrupt").unwrap();

        let error = store
            .materialize(&checkpoint.checkpoint_id, &view, false)
            .unwrap_err();

        assert!(
            error.to_string().contains("corrupt object content"),
            "{error:?}"
        );
        assert!(!view.exists());
    }

    #[test]
    fn head_rejects_unsafe_checkpoint_ref() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        fs::write(store.head_path(), "../escape\n").unwrap();

        let error = store.head().unwrap_err();

        assert!(
            error
                .to_string()
                .contains("head checkpoint id must be a safe file name"),
            "{error:?}"
        );
    }

    #[test]
    fn verify_reports_unsafe_head_ref_without_failing() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        store.create_checkpoint(None, None, true).unwrap();
        fs::write(store.head_path(), "../escape\n").unwrap();

        let verify = store.verify().unwrap();

        assert!(!verify.ok);
        assert_eq!(verify.invalid_refs.len(), 1);
        assert!(
            verify.invalid_refs[0].contains("head checkpoint id must be a safe file name"),
            "{verify:?}"
        );
        assert!(verify.invalid_checkpoints.is_empty());
        assert!(verify.missing_objects.is_empty());
        assert!(verify.corrupt_objects.is_empty());
    }

    #[test]
    fn verify_reports_head_ref_path_that_is_not_a_file() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        store.create_checkpoint(None, None, true).unwrap();
        fs::remove_file(store.head_path()).unwrap();
        fs::create_dir(store.head_path()).unwrap();

        let head_error = store.head().unwrap_err();
        assert!(
            head_error.to_string().contains("not a regular file"),
            "{head_error:?}"
        );

        let verify = store.verify().unwrap();

        assert!(!verify.ok);
        assert_eq!(verify.invalid_refs.len(), 1);
        assert!(
            verify.invalid_refs[0].contains("not a regular file"),
            "{verify:?}"
        );
        assert!(verify.invalid_checkpoints.is_empty());
        assert!(verify.missing_objects.is_empty());
        assert!(verify.corrupt_objects.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn verify_reports_dangling_head_ref_symlink() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        store.create_checkpoint(None, None, true).unwrap();
        fs::remove_file(store.head_path()).unwrap();
        symlink(workspace.join("missing-head-target"), store.head_path()).unwrap();

        let head_error = store.head().unwrap_err();
        assert!(
            head_error.to_string().contains("not a regular file"),
            "{head_error:?}"
        );

        let verify = store.verify().unwrap();

        assert!(!verify.ok);
        assert_eq!(verify.invalid_refs.len(), 1);
        assert!(
            verify.invalid_refs[0].contains("not a regular file"),
            "{verify:?}"
        );
        assert!(verify.invalid_checkpoints.is_empty());
        assert!(verify.missing_objects.is_empty());
        assert!(verify.corrupt_objects.is_empty());
    }

    #[test]
    fn verify_reports_missing_head_checkpoint() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        store.create_checkpoint(None, None, true).unwrap();
        fs::write(store.head_path(), "ckpt_missing\n").unwrap();

        let verify = store.verify().unwrap();

        assert!(!verify.ok);
        assert_eq!(
            verify.invalid_refs,
            vec!["head: missing checkpoint ckpt_missing"]
        );
        assert!(verify.invalid_checkpoints.is_empty());
        assert!(verify.missing_objects.is_empty());
        assert!(verify.corrupt_objects.is_empty());
    }

    #[test]
    fn verify_reports_operation_journal_missing_write_object() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_write_operation(run_id, base.checkpoint_id, "a.txt", 6, b"rust")
            .unwrap();
        let object = content_id(b"rust");
        fs::remove_file(store.object_path(&object)).unwrap();

        let verify = store.verify().unwrap();

        assert!(!verify.ok);
        assert_eq!(verify.invalid_journals.len(), 1);
        assert!(
            verify.invalid_journals[0].contains("invalid write object"),
            "{verify:?}"
        );
        assert!(verify.invalid_checkpoints.is_empty());
        assert!(verify.invalid_refs.is_empty());
        assert!(verify.missing_objects.is_empty());
        assert!(verify.corrupt_objects.is_empty());
    }

    #[test]
    fn repair_recovers_missing_checkpoint_object_from_workspace() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        store.create_checkpoint(None, None, true).unwrap();
        let object = content_id(b"one");
        fs::remove_file(store.object_path(&object)).unwrap();

        let verify = store.verify().unwrap();
        assert!(!verify.ok);
        assert_eq!(verify.missing_objects, vec![object.clone()]);

        let repair = store.repair().unwrap();

        assert!(repair.repaired);
        assert_eq!(repair.recovered_objects, vec![object.clone()]);
        assert!(repair.verify_after.ok);
        assert_eq!(fs::read(store.object_path(&object)).unwrap(), b"one");
        assert!(store.verify().unwrap().ok);
    }

    #[test]
    fn repair_removes_unrecoverable_checkpoint_and_clears_head() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();
        let object = content_id(b"one");
        fs::write(workspace.join("a.txt"), "two").unwrap();
        fs::remove_file(store.object_path(&object)).unwrap();

        let repair = store.repair().unwrap();

        assert!(repair.repaired);
        assert!(repair.cleared_head);
        assert!(
            repair
                .removed_checkpoints
                .contains(&format!("checkpoints/{}.json", checkpoint.checkpoint_id)),
            "{repair:?}"
        );
        assert!(repair.verify_after.ok);
        assert_eq!(store.head().unwrap(), None);
        assert!(!store.checkpoint_path(&checkpoint.checkpoint_id).exists());
    }

    #[test]
    fn repair_removes_truncated_run_journal_after_interrupted_write() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let run_id = Uuid::new_v4();
        let (store, session, _) = WorkspaceStore::begin_run(&workspace, run_id).unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        store
            .finish_run(session, run_id, true, false, false)
            .unwrap();
        let journal = store.journal_path(&run_id.to_string());
        fs::write(&journal, b"{\"schema_version\":").unwrap();

        let verify = store.verify().unwrap();
        assert!(!verify.ok);
        assert_eq!(verify.invalid_journals.len(), 1);

        let repair = store.repair().unwrap();

        assert!(repair.repaired);
        assert!(
            repair
                .removed_journals
                .contains(&format!("journals/{run_id}.jsonl")),
            "{repair:?}"
        );
        assert!(repair.verify_after.ok);
        assert!(!journal.exists());
    }

    #[test]
    fn repair_truncates_run_journal_to_last_valid_event_after_half_write() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let run_id = Uuid::new_v4();
        let (store, session, _) = WorkspaceStore::begin_run(&workspace, run_id).unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        fs::write(workspace.join("b.txt"), "new").unwrap();
        store
            .finish_run(session, run_id, true, false, false)
            .unwrap();
        let journal = store.journal_path(&run_id.to_string());
        let text = fs::read_to_string(&journal).unwrap();
        let first = text.lines().next().unwrap();
        fs::write(&journal, format!("{first}\n{{\"schema_version\":")).unwrap();

        let repair = store.repair().unwrap();

        assert!(repair.repaired);
        assert!(
            repair
                .rewritten_journals
                .contains(&format!("journals/{run_id}.jsonl")),
            "{repair:?}"
        );
        assert!(repair.removed_journals.is_empty());
        assert!(repair.verify_after.ok);
        let events = store.list_journal(&run_id.to_string()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].seq, 1);
    }

    #[test]
    fn repair_severs_missing_parent_and_fixes_checkpoint_size() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let parent = store
            .create_checkpoint(Some("parent".to_string()), None, true)
            .unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        let mut child = store
            .create_checkpoint(Some("child".to_string()), None, true)
            .unwrap();
        let WorkspaceEntry::File { size, .. } = child.entries.get_mut("a.txt").unwrap() else {
            panic!("expected a.txt file entry");
        };
        *size = 99;
        store.write_checkpoint(&child).unwrap();
        fs::remove_file(store.checkpoint_path(&parent.checkpoint_id)).unwrap();

        let verify = store.verify().unwrap();
        assert!(!verify.ok);
        assert_eq!(verify.invalid_checkpoints.len(), 2);

        let repair = store.repair().unwrap();

        assert!(repair.repaired);
        assert!(repair.verify_after.ok);
        assert!(
            repair.rewritten_checkpoints.contains(&child.checkpoint_id),
            "{repair:?}"
        );
        let repaired_child = store.load_checkpoint(&child.checkpoint_id).unwrap();
        assert_eq!(repaired_child.parent, None);
        let WorkspaceEntry::File { size, .. } = repaired_child.entries.get("a.txt").unwrap() else {
            panic!("expected a.txt file entry");
        };
        assert_eq!(*size, 3);
    }

    #[test]
    fn verify_reports_journal_path_that_is_not_a_file() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        fs::create_dir(store.journal_path(&run_id.to_string())).unwrap();

        let verify = store.verify().unwrap();

        assert!(!verify.ok);
        assert_eq!(verify.invalid_journals.len(), 1);
        assert!(
            verify.invalid_journals[0].contains("not a regular file"),
            "{verify:?}"
        );
        assert!(verify.invalid_checkpoints.is_empty());
        assert!(verify.invalid_refs.is_empty());
        assert!(verify.missing_objects.is_empty());
        assert!(verify.corrupt_objects.is_empty());
    }

    #[test]
    fn verify_reports_non_file_journal_conflict_path_without_failing() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        let active = store.journal_path(&run_id.to_string());
        let compacted = store.compacted_journal_path(&run_id.to_string());
        fs::create_dir(&active).unwrap();
        fs::write(&compacted, "").unwrap();

        let verify = store.verify().unwrap();

        assert!(!verify.ok);
        assert!(!verify.invalid_journals.is_empty());
        assert!(
            verify
                .invalid_journals
                .iter()
                .any(|error| error.contains("not a regular file")),
            "{verify:?}"
        );
        assert!(verify.invalid_checkpoints.is_empty());
        assert!(verify.invalid_refs.is_empty());
        assert!(verify.missing_objects.is_empty());
        assert!(verify.corrupt_objects.is_empty());
    }

    #[test]
    fn checkpoint_file_id_mismatch_is_rejected_and_reported() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let mut checkpoint = store
            .create_checkpoint(Some("base".to_string()), None, true)
            .unwrap();
        checkpoint.checkpoint_id = "ckpt_other".to_string();
        fs::write(
            store.checkpoint_path("ckpt_mismatch"),
            serde_json::to_string_pretty(&checkpoint).unwrap(),
        )
        .unwrap();

        let load_error = store.load_checkpoint("ckpt_mismatch").unwrap_err();
        assert!(
            load_error
                .to_string()
                .contains("does not match checkpoint_id"),
            "{load_error:?}"
        );

        let verify = store.verify().unwrap();
        assert!(!verify.ok);
        assert_eq!(verify.checkpoint_count, 1);
        assert_eq!(verify.invalid_checkpoints.len(), 1);
        assert!(
            verify.invalid_checkpoints[0].contains("ckpt_mismatch"),
            "{verify:?}"
        );
    }

    #[test]
    fn verify_reports_checkpoint_path_that_is_not_a_file() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        store.create_checkpoint(None, None, true).unwrap();
        fs::create_dir(store.checkpoint_path("ckpt_directory")).unwrap();

        let verify = store.verify().unwrap();

        assert!(!verify.ok);
        assert_eq!(verify.checkpoint_count, 1);
        assert_eq!(verify.invalid_checkpoints.len(), 1);
        assert!(
            verify.invalid_checkpoints[0].contains("not a regular file"),
            "{verify:?}"
        );
        assert!(verify.invalid_refs.is_empty());
        assert!(verify.missing_objects.is_empty());
        assert!(verify.corrupt_objects.is_empty());
    }

    #[test]
    fn checkpoint_load_and_list_reject_checkpoint_path_that_is_not_a_file() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        store.create_checkpoint(None, None, true).unwrap();
        fs::create_dir(store.checkpoint_path("ckpt_directory")).unwrap();

        let load_error = store.load_checkpoint("ckpt_directory").unwrap_err();
        assert!(
            load_error.to_string().contains("not a regular file"),
            "{load_error:?}"
        );

        let list_error = store.list_checkpoints().unwrap_err();
        assert!(
            list_error.to_string().contains("not a regular file"),
            "{list_error:?}"
        );
    }

    #[test]
    fn verify_reports_checkpoint_with_missing_parent() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let parent = store
            .create_checkpoint(Some("parent".to_string()), None, true)
            .unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        let child = store
            .create_checkpoint(Some("child".to_string()), None, true)
            .unwrap();
        assert_eq!(child.parent.as_deref(), Some(parent.checkpoint_id.as_str()));
        fs::remove_file(store.checkpoint_path(&parent.checkpoint_id)).unwrap();

        let verify = store.verify().unwrap();

        assert!(!verify.ok);
        assert_eq!(verify.checkpoint_count, 1);
        assert_eq!(verify.invalid_checkpoints.len(), 1);
        assert!(
            verify.invalid_checkpoints[0].contains("missing parent checkpoint"),
            "{verify:?}"
        );
        assert!(verify.missing_objects.is_empty());
        assert!(verify.corrupt_objects.is_empty());
    }

    #[test]
    fn verify_reports_checkpoint_parent_cycle() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let mut first = store
            .create_checkpoint(Some("first".to_string()), None, true)
            .unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        let mut second = store
            .create_checkpoint(Some("second".to_string()), None, true)
            .unwrap();
        first.parent = Some(second.checkpoint_id.clone());
        second.parent = Some(first.checkpoint_id.clone());
        store.write_checkpoint(&first).unwrap();
        store.write_checkpoint(&second).unwrap();

        let verify = store.verify().unwrap();

        assert!(!verify.ok);
        assert_eq!(verify.checkpoint_count, 2);
        assert_eq!(verify.invalid_checkpoints.len(), 2);
        assert!(
            verify
                .invalid_checkpoints
                .iter()
                .all(|entry| entry.contains("parent chain contains cycle")),
            "{verify:?}"
        );
        assert!(verify.missing_objects.is_empty());
        assert!(verify.corrupt_objects.is_empty());
    }

    #[test]
    fn verify_reports_invalid_checkpoint_metadata_without_failing() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("safe.txt"), "safe").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        store.create_checkpoint(None, None, true).unwrap();
        fs::write(
            store.checkpoint_path("ckpt_invalid"),
            r#"{"checkpoint_id":"ckpt_invalid","entries":{"../escape.txt":{"type":"directory"}}}"#,
        )
        .unwrap();

        let verify = store.verify().unwrap();

        assert!(!verify.ok);
        assert_eq!(verify.checkpoint_count, 1);
        assert_eq!(verify.invalid_checkpoints.len(), 1);
        assert!(
            verify.invalid_checkpoints[0].contains("ckpt_invalid"),
            "{verify:?}"
        );
        assert!(verify.missing_objects.is_empty());
        assert!(verify.corrupt_objects.is_empty());
    }

    #[test]
    fn verify_rejects_noncanonical_uppercase_content_id() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("safe.txt"), "safe").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        store.create_checkpoint(None, None, true).unwrap();
        let uppercase = content_id(b"safe").to_uppercase();
        fs::write(
            store.checkpoint_path("ckpt_uppercase"),
            serde_json::to_string_pretty(&serde_json::json!({
                "checkpoint_id": "ckpt_uppercase",
                "created_at": epoch_millis(),
                "root": workspace,
                "entries": {
                    "safe.txt": {
                        "type": "file",
                        "size": 4,
                        "hash": uppercase,
                        "object": uppercase,
                        "readonly": false
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let verify = store.verify().unwrap();

        assert!(!verify.ok);
        assert_eq!(verify.checkpoint_count, 1);
        assert_eq!(verify.invalid_checkpoints.len(), 1);
        assert!(
            verify.invalid_checkpoints[0].contains("invalid content object id"),
            "{verify:?}"
        );
        assert!(verify.missing_objects.is_empty());
        assert!(verify.corrupt_objects.is_empty());
    }

    #[test]
    fn checkpoint_hash_object_mismatch_is_rejected_and_reported() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("safe.txt"), "safe").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        store.create_checkpoint(None, None, true).unwrap();
        fs::write(
            store.checkpoint_path("ckpt_hash_mismatch"),
            serde_json::to_string_pretty(&serde_json::json!({
                "checkpoint_id": "ckpt_hash_mismatch",
                "created_at": epoch_millis(),
                "root": workspace,
                "entries": {
                    "safe.txt": {
                        "type": "file",
                        "size": 4,
                        "hash": content_id(b"different"),
                        "object": content_id(b"safe"),
                        "readonly": false
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let load_error = store.load_checkpoint("ckpt_hash_mismatch").unwrap_err();
        assert!(
            load_error
                .to_string()
                .contains("checkpoint file hash must match object id"),
            "{load_error:?}"
        );

        let verify = store.verify().unwrap();
        assert!(!verify.ok);
        assert_eq!(verify.checkpoint_count, 1);
        assert_eq!(verify.invalid_checkpoints.len(), 1);
        assert!(
            verify.invalid_checkpoints[0].contains("hash must match object id"),
            "{verify:?}"
        );
        assert!(verify.missing_objects.is_empty());
        assert!(verify.corrupt_objects.is_empty());
    }

    #[test]
    fn verify_reports_checkpoint_file_size_mismatch() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("safe.txt"), "safe").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let mut checkpoint = store.create_checkpoint(None, None, true).unwrap();
        let WorkspaceEntry::File { size, .. } = checkpoint.entries.get_mut("safe.txt").unwrap()
        else {
            panic!("expected safe.txt file entry");
        };
        *size = 99;
        fs::write(
            store.checkpoint_path(&checkpoint.checkpoint_id),
            serde_json::to_string_pretty(&checkpoint).unwrap(),
        )
        .unwrap();

        let verify = store.verify().unwrap();

        assert!(!verify.ok);
        assert_eq!(verify.checkpoint_count, 1);
        assert_eq!(verify.invalid_checkpoints.len(), 1);
        assert!(
            verify.invalid_checkpoints[0].contains("size mismatch"),
            "{verify:?}"
        );
        assert!(verify.missing_objects.is_empty());
        assert!(verify.corrupt_objects.is_empty());

        let error = store.rollback(&checkpoint.checkpoint_id).unwrap_err();
        assert!(error.to_string().contains("size mismatch"), "{error:?}");
    }

    #[test]
    fn materialize_writes_checkpoint_to_separate_directory() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let view = dir.path().join("view");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();

        let report = store
            .materialize(&checkpoint.checkpoint_id, &view, false)
            .unwrap();

        assert_eq!(report.restored_files, 1);
        assert_eq!(fs::read_to_string(view.join("a.txt")).unwrap(), "one");
        assert_eq!(fs::read_to_string(workspace.join("a.txt")).unwrap(), "two");
    }

    #[test]
    fn materialize_force_replaces_directory_with_checkpoint_file() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let view = dir.path().join("view");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();
        fs::create_dir_all(view.join("a.txt")).unwrap();
        fs::write(view.join("a.txt/nested.txt"), "nested").unwrap();

        let report = store
            .materialize(&checkpoint.checkpoint_id, &view, true)
            .unwrap();

        assert_eq!(report.restored_files, 1);
        assert_eq!(fs::read_to_string(view.join("a.txt")).unwrap(), "one");
    }

    #[test]
    fn materialize_rejects_workspace_and_metadata_destinations() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();

        let workspace_error = store
            .materialize(&checkpoint.checkpoint_id, &workspace, true)
            .unwrap_err();
        assert!(
            workspace_error
                .to_string()
                .contains("outside the workspace"),
            "{workspace_error:?}"
        );
        assert_eq!(fs::read_to_string(workspace.join("a.txt")).unwrap(), "one");
        assert!(workspace.join(".shadox/fs").is_dir());

        let workspace_child = workspace.join("view");
        fs::create_dir(&workspace_child).unwrap();
        fs::write(workspace_child.join("keep.txt"), "keep").unwrap();
        let workspace_child_error = store
            .materialize(&checkpoint.checkpoint_id, &workspace_child, true)
            .unwrap_err();
        assert!(
            workspace_child_error
                .to_string()
                .contains("outside the workspace"),
            "{workspace_child_error:?}"
        );
        assert_eq!(
            fs::read_to_string(workspace_child.join("keep.txt")).unwrap(),
            "keep"
        );

        let ancestor_error = store
            .materialize(&checkpoint.checkpoint_id, dir.path(), true)
            .unwrap_err();
        assert!(
            ancestor_error.to_string().contains("outside the workspace"),
            "{ancestor_error:?}"
        );
        assert!(workspace.exists());

        let metadata_view = workspace.join(".shadox").join("view");
        let metadata_error = store
            .materialize(&checkpoint.checkpoint_id, &metadata_view, true)
            .unwrap_err();
        assert!(
            metadata_error
                .to_string()
                .contains("inside shadox metadata"),
            "{metadata_error:?}"
        );
        assert!(!metadata_view.exists());
    }

    #[test]
    fn external_destination_rejects_missing_metadata_directory_path() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let store = WorkspaceStore::open_read_only(&workspace).unwrap();
        let metadata_view = workspace.join(".shadox").join("view");

        let error = store
            .validate_external_destination(&metadata_view)
            .unwrap_err();

        assert!(
            error.to_string().contains("inside shadox metadata"),
            "{error:?}"
        );
        assert!(!workspace.join(".shadox").exists());
    }

    #[test]
    fn materialize_uses_normalized_external_destination() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();
        let requested = workspace.join("..").join("outside").join("view");

        let report = store
            .materialize(&checkpoint.checkpoint_id, &requested, false)
            .unwrap();

        let expected = fs::canonicalize(outside.join("view")).unwrap();
        assert_eq!(report.destination, expected);
        assert_eq!(
            fs::read_to_string(outside.join("view/a.txt")).unwrap(),
            "one"
        );
    }

    #[test]
    fn materialize_force_replaces_existing_file_destination() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let view = dir.path().join("view");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();
        fs::write(&view, "not a directory").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();

        let error = store
            .materialize(&checkpoint.checkpoint_id, &view, false)
            .unwrap_err();
        assert!(error.to_string().contains("not a directory"), "{error:?}");

        let report = store
            .materialize(&checkpoint.checkpoint_id, &view, true)
            .unwrap();

        assert_eq!(report.restored_files, 1);
        assert!(view.is_dir());
        assert_eq!(fs::read_to_string(view.join("a.txt")).unwrap(), "one");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn materialize_force_replaces_special_file_destination() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let view = dir.path().join("view");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();
        let view_c = CString::new(view.as_os_str().as_bytes()).unwrap();
        let result = unsafe { libc::mkfifo(view_c.as_ptr(), 0o600) };
        assert_eq!(
            result,
            0,
            "mkfifo failed: {}",
            std::io::Error::last_os_error()
        );

        let report = store
            .materialize(&checkpoint.checkpoint_id, &view, true)
            .unwrap();

        assert_eq!(report.restored_files, 1);
        assert!(view.is_dir());
        assert_eq!(fs::read_to_string(view.join("a.txt")).unwrap(), "one");
    }

    #[cfg(unix)]
    #[test]
    fn materialize_force_replaces_dangling_symlink_destination() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside");
        let view = dir.path().join("view");
        let missing_target = outside.join("missing-target");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();
        symlink(&missing_target, &view).unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();

        let error = store
            .materialize(&checkpoint.checkpoint_id, &view, false)
            .unwrap_err();
        assert!(error.to_string().contains("not a directory"), "{error:?}");
        assert!(
            fs::symlink_metadata(&view)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!missing_target.exists());

        let report = store
            .materialize(&checkpoint.checkpoint_id, &view, true)
            .unwrap();

        assert_eq!(report.restored_files, 1);
        assert!(view.is_dir());
        assert_eq!(fs::read_to_string(view.join("a.txt")).unwrap(), "one");
        assert!(!missing_target.exists());
    }

    #[cfg(unix)]
    #[test]
    fn materialize_uses_canonical_destination_for_workspace_symlink() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();
        symlink(&outside, workspace.join("outside-link")).unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let checkpoint = store.create_checkpoint(None, None, true).unwrap();
        let requested = workspace.join("outside-link").join("view");

        let report = store
            .materialize(&checkpoint.checkpoint_id, &requested, false)
            .unwrap();

        let expected = fs::canonicalize(outside.join("view")).unwrap();
        assert_eq!(report.destination, expected);
        assert_eq!(
            fs::read_to_string(outside.join("view/a.txt")).unwrap(),
            "one"
        );
    }

    #[test]
    fn corrupted_checkpoint_paths_are_rejected_before_restore() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let view = dir.path().join("view");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("safe.txt"), "safe").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let mut checkpoint = store
            .create_checkpoint(Some("safe".to_string()), None, true)
            .unwrap();
        let object = store.store_bytes(b"escape").unwrap();
        checkpoint.checkpoint_id = "ckpt_malicious".to_string();
        checkpoint.entries.clear();
        checkpoint.entries.insert(
            "../escape.txt".to_string(),
            WorkspaceEntry::File {
                size: 6,
                hash: object.clone(),
                object,
                readonly: false,
            },
        );
        fs::write(
            store.checkpoint_path(&checkpoint.checkpoint_id),
            serde_json::to_string_pretty(&checkpoint).unwrap(),
        )
        .unwrap();

        let rollback_error = store.rollback(&checkpoint.checkpoint_id).unwrap_err();
        assert!(
            rollback_error
                .to_string()
                .contains("stay inside the workspace"),
            "{rollback_error:?}"
        );
        assert!(!dir.path().join("escape.txt").exists());
        assert_eq!(
            fs::read_to_string(workspace.join("safe.txt")).unwrap(),
            "safe"
        );

        let materialize_error = store
            .materialize(&checkpoint.checkpoint_id, &view, true)
            .unwrap_err();
        assert!(
            materialize_error
                .to_string()
                .contains("stay inside the workspace"),
            "{materialize_error:?}"
        );
        assert!(!dir.path().join("escape.txt").exists());
        assert!(!view.exists());
    }

    #[test]
    fn store_file_ids_reject_path_components() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let store = WorkspaceStore::open(&workspace).unwrap();

        let checkpoint_error = store.rollback("../escape").unwrap_err();
        assert!(
            checkpoint_error
                .to_string()
                .contains("checkpoint id must be a safe file name"),
            "{checkpoint_error:?}"
        );

        let journal_error = store.list_journal("../escape").unwrap_err();
        assert!(
            journal_error
                .to_string()
                .contains("journal run id must be a safe file name"),
            "{journal_error:?}"
        );

        let operation_journal_error = store.list_operation_journal("../escape").unwrap_err();
        assert!(
            operation_journal_error
                .to_string()
                .contains("operation journal run id must be a safe file name"),
            "{operation_journal_error:?}"
        );
    }

    #[test]
    fn status_reports_changes_since_head() {
        let dir = tempdir().unwrap();
        let workspace = dir.path();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(workspace).unwrap();
        store.create_checkpoint(None, None, true).unwrap();
        let clean = store.status().unwrap();
        assert!(!clean.dirty);

        fs::write(workspace.join("a.txt"), "two").unwrap();
        fs::write(workspace.join("b.txt"), "new").unwrap();

        let dirty = store.status().unwrap();
        assert!(dirty.dirty);
        assert_eq!(dirty.changes.len(), 2);
        assert!(
            dirty
                .changes
                .iter()
                .any(|change| change.kind == WorkspaceChangeKind::Modified)
        );
        assert!(
            dirty
                .changes
                .iter()
                .any(|change| change.kind == WorkspaceChangeKind::Added)
        );
    }

    #[test]
    fn replay_journal_prefix_materializes_intermediate_state() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let view = dir.path().join("view");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let run_id = Uuid::new_v4();
        let (store, session, _) = WorkspaceStore::begin_run(&workspace, run_id).unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        fs::write(workspace.join("b.txt"), "new").unwrap();
        let outcome = store
            .finish_run(session, run_id, true, false, false)
            .unwrap();
        assert_eq!(outcome.changes.len(), 2);

        let report = store
            .replay_journal(&run_id.to_string(), Some(1), None, &view, false)
            .unwrap();

        assert_eq!(report.applied_events, 1);
        assert!(
            report.checkpoint_id.ends_with("_replay_1"),
            "{}",
            report.checkpoint_id
        );
        assert_eq!(fs::read_to_string(view.join("a.txt")).unwrap(), "two");
        assert!(!view.join("b.txt").exists());
    }

    #[test]
    fn replay_journal_until_seq_zero_materializes_base_only() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let view = dir.path().join("view");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let run_id = Uuid::new_v4();
        let (store, session, _) = WorkspaceStore::begin_run(&workspace, run_id).unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        fs::write(workspace.join("b.txt"), "new").unwrap();
        store
            .finish_run(session, run_id, true, false, false)
            .unwrap();

        let report = store
            .replay_journal(&run_id.to_string(), Some(0), None, &view, false)
            .unwrap();

        assert_eq!(report.applied_events, 0);
        assert_eq!(report.until_seq, Some(0));
        assert_eq!(fs::read_to_string(view.join("a.txt")).unwrap(), "one");
        assert!(!view.join("b.txt").exists());
    }

    #[test]
    fn replay_journal_until_ts_zero_materializes_base_only() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let view = dir.path().join("view");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let run_id = Uuid::new_v4();
        let (store, session, _) = WorkspaceStore::begin_run(&workspace, run_id).unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        fs::write(workspace.join("b.txt"), "new").unwrap();
        store
            .finish_run(session, run_id, true, false, false)
            .unwrap();

        let report = store
            .replay_journal(&run_id.to_string(), None, Some(0), &view, false)
            .unwrap();

        assert_eq!(report.applied_events, 0);
        assert_eq!(report.until_ts, Some(0));
        assert_eq!(fs::read_to_string(view.join("a.txt")).unwrap(), "one");
        assert!(!view.join("b.txt").exists());
    }

    #[test]
    fn replay_journal_until_timestamp_materializes_intermediate_state() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let view = dir.path().join("view");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let run_id = Uuid::new_v4();
        let (store, session, _) = WorkspaceStore::begin_run(&workspace, run_id).unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        fs::write(workspace.join("b.txt"), "new").unwrap();
        store
            .finish_run(session, run_id, true, false, false)
            .unwrap();

        let journal_path = store.journal_path(&run_id.to_string());
        let text = fs::read_to_string(&journal_path).unwrap();
        let mut events = text
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        events[0]["ts"] = serde_json::json!(10);
        events[1]["ts"] = serde_json::json!(20);
        let contents = events
            .iter()
            .map(|event| serde_json::to_string(event).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&journal_path, format!("{contents}\n")).unwrap();

        let report = store
            .replay_journal(&run_id.to_string(), None, Some(10), &view, false)
            .unwrap();

        assert_eq!(report.applied_events, 1);
        assert_eq!(report.until_ts, Some(10));
        assert!(
            report.checkpoint_id.ends_with("_replay_ts_10"),
            "{}",
            report.checkpoint_id
        );
        assert_eq!(fs::read_to_string(view.join("a.txt")).unwrap(), "two");
        assert!(!view.join("b.txt").exists());

        let seq_and_ts_view = dir.path().join("seq-and-ts-view");
        let report = store
            .replay_journal(
                &run_id.to_string(),
                Some(1),
                Some(10),
                &seq_and_ts_view,
                false,
            )
            .unwrap();

        assert_eq!(report.applied_events, 1);
        assert_eq!(report.until_seq, Some(1));
        assert_eq!(report.until_ts, Some(10));
        assert!(
            report.checkpoint_id.ends_with("_replay_1_ts_10"),
            "{}",
            report.checkpoint_id
        );
        assert_eq!(
            fs::read_to_string(seq_and_ts_view.join("a.txt")).unwrap(),
            "two"
        );
        assert!(!seq_and_ts_view.join("b.txt").exists());
    }

    #[test]
    fn replay_journal_uses_normalized_external_destination() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let run_id = Uuid::new_v4();
        let (store, session, _) = WorkspaceStore::begin_run(&workspace, run_id).unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        let outcome = store
            .finish_run(session, run_id, true, false, false)
            .unwrap();
        assert_eq!(outcome.changes.len(), 1);

        let requested = workspace.join("..").join("outside").join("replay");
        let report = store
            .replay_journal(&run_id.to_string(), None, None, &requested, false)
            .unwrap();

        let expected = fs::canonicalize(outside.join("replay")).unwrap();
        assert_eq!(report.destination, expected);
        assert!(
            report.checkpoint_id.ends_with("_replay_all"),
            "{}",
            report.checkpoint_id
        );
        assert_eq!(
            fs::read_to_string(outside.join("replay/a.txt")).unwrap(),
            "two"
        );
    }

    #[test]
    fn operation_journal_replays_prefix_and_full_history() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store
            .create_checkpoint(Some("base".to_string()), None, true)
            .unwrap();
        let run_id = Uuid::new_v4();

        let write = store
            .append_write_operation(run_id, base.checkpoint_id.clone(), "a.txt", 6, b"rust")
            .unwrap();
        assert_eq!(write.seq, 1);
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id.clone(),
                WorkspaceOperation::Truncate {
                    path: "a.txt".to_string(),
                    len: 10,
                },
            )
            .unwrap();
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id.clone(),
                WorkspaceOperation::RenamePath {
                    source_path: "a.txt".to_string(),
                    path: "b.txt".to_string(),
                },
            )
            .unwrap();

        let prefix = dir.path().join("prefix");
        let report = store
            .replay_operation_journal(&run_id.to_string(), Some(1), None, &prefix, false)
            .unwrap();
        assert_eq!(report.applied_events, 1);
        assert_eq!(
            fs::read_to_string(prefix.join("a.txt")).unwrap(),
            "hello rustd"
        );

        let full = dir.path().join("full");
        let events = store.list_operation_journal(&run_id.to_string()).unwrap();
        let report = store
            .replay_operation_journal(&run_id.to_string(), None, None, &full, false)
            .unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(report.applied_events, 3);
        assert!(!full.join("a.txt").exists());
        assert_eq!(
            fs::read_to_string(full.join("b.txt")).unwrap(),
            "hello rust"
        );
        assert_eq!(
            events[0].schema_version,
            FS_OPERATION_JOURNAL_SCHEMA_VERSION
        );
        assert!(matches!(events[0].op, WorkspaceOperation::Write { .. }));
    }

    #[test]
    fn operation_journal_replay_until_seq_zero_materializes_base_only() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store
            .create_checkpoint(Some("base".to_string()), None, true)
            .unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_write_operation(run_id, base.checkpoint_id, "a.txt", 6, b"rust")
            .unwrap();

        let view = dir.path().join("base-view");
        let report = store
            .replay_operation_journal(&run_id.to_string(), Some(0), None, &view, false)
            .unwrap();

        assert_eq!(report.applied_events, 0);
        assert_eq!(report.until_seq, Some(0));
        assert_eq!(
            fs::read_to_string(view.join("a.txt")).unwrap(),
            "hello world"
        );
    }

    #[test]
    fn operation_journal_replay_until_ts_zero_materializes_base_only() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store
            .create_checkpoint(Some("base".to_string()), None, true)
            .unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_write_operation(run_id, base.checkpoint_id, "a.txt", 6, b"rust")
            .unwrap();

        let view = dir.path().join("base-view");
        let report = store
            .replay_operation_journal(&run_id.to_string(), None, Some(0), &view, false)
            .unwrap();

        assert_eq!(report.applied_events, 0);
        assert_eq!(report.until_ts, Some(0));
        assert_eq!(
            fs::read_to_string(view.join("a.txt")).unwrap(),
            "hello world"
        );
    }

    #[test]
    fn operation_journal_write_replaces_directory_target() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id.clone(),
                WorkspaceOperation::CreateDir {
                    path: "artifact".to_string(),
                    mode: None,
                },
            )
            .unwrap();
        store
            .append_write_operation(run_id, base.checkpoint_id, "artifact", 0, b"payload")
            .unwrap();

        let view = dir.path().join("view");
        let report = store
            .replay_operation_journal(&run_id.to_string(), None, None, &view, false)
            .unwrap();

        assert_eq!(report.applied_events, 2);
        assert_eq!(
            fs::read_to_string(view.join("artifact")).unwrap(),
            "payload"
        );
    }

    #[cfg(unix)]
    #[test]
    fn operation_journal_write_updates_readonly_file_and_preserves_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();
        let mut permissions = fs::metadata(workspace.join("a.txt")).unwrap().permissions();
        permissions.set_mode(0o444);
        fs::set_permissions(workspace.join("a.txt"), permissions).unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_write_operation(run_id, base.checkpoint_id, "a.txt", 6, b"rust")
            .unwrap();

        let view = dir.path().join("view");
        let report = store
            .replay_operation_journal(&run_id.to_string(), None, None, &view, false)
            .unwrap();

        assert_eq!(report.applied_events, 1);
        assert_eq!(
            fs::read_to_string(view.join("a.txt")).unwrap(),
            "hello rustd"
        );
        assert_eq!(
            fs::metadata(view.join("a.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o444
        );
    }

    #[cfg(unix)]
    #[test]
    fn operation_journal_write_updates_write_only_created_file_and_preserves_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id.clone(),
                WorkspaceOperation::CreateFile {
                    path: "write-only.log".to_string(),
                    mode: Some(0o200),
                },
            )
            .unwrap();
        store
            .append_write_operation(run_id, base.checkpoint_id, "write-only.log", 0, b"payload")
            .unwrap();

        let view = dir.path().join("view");
        let report = store
            .replay_operation_journal(&run_id.to_string(), None, None, &view, false)
            .unwrap();

        assert_eq!(report.applied_events, 2);
        let path = view.join("write-only.log");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o200
        );
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o600);
        fs::set_permissions(&path, permissions).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "payload");
    }

    #[cfg(unix)]
    #[test]
    fn operation_journal_truncate_updates_readonly_file_and_preserves_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();
        let mut permissions = fs::metadata(workspace.join("a.txt")).unwrap().permissions();
        permissions.set_mode(0o444);
        fs::set_permissions(workspace.join("a.txt"), permissions).unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id,
                WorkspaceOperation::Truncate {
                    path: "a.txt".to_string(),
                    len: 5,
                },
            )
            .unwrap();

        let view = dir.path().join("view");
        let report = store
            .replay_operation_journal(&run_id.to_string(), None, None, &view, false)
            .unwrap();

        assert_eq!(report.applied_events, 1);
        assert_eq!(fs::read_to_string(view.join("a.txt")).unwrap(), "hello");
        assert_eq!(
            fs::metadata(view.join("a.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o444
        );
    }

    #[cfg(unix)]
    #[test]
    fn temporary_write_permission_restores_mode_when_retry_fails() {
        use std::cell::Cell;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let path = dir.path().join("readonly.txt");
        fs::write(&path, "keep").unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o444);
        fs::set_permissions(&path, permissions).unwrap();
        let attempts = Cell::new(0);

        let error = with_temporary_write_permission(&path, || {
            attempts.set(attempts.get() + 1);
            if attempts.get() == 1 {
                Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "deny").into())
            } else {
                Err(std::io::Error::other("retry failed").into())
            }
        })
        .unwrap_err();

        assert_eq!(attempts.get(), 2);
        assert!(error.to_string().contains("retry failed"));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o444
        );
    }

    #[cfg(unix)]
    #[test]
    fn temporary_read_permission_restores_mode_when_operation_fails() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let path = dir.path().join("write-only.txt");
        fs::write(&path, "keep").unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o200);
        fs::set_permissions(&path, permissions).unwrap();

        let error = with_temporary_read_permission(&path, || {
            Err::<Vec<u8>, _>(std::io::Error::other("read failed").into())
        })
        .unwrap_err();

        assert!(error.to_string().contains("read failed"));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o200
        );
    }

    #[cfg(unix)]
    #[test]
    fn create_dir_all_with_default_permissions_preserves_existing_parent_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let existing = dir.path().join("existing");
        fs::create_dir(&existing).unwrap();
        let mut permissions = fs::metadata(&existing).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&existing, permissions).unwrap();

        create_dir_all_with_default_permissions(&existing.join("child/grandchild")).unwrap();

        assert_eq!(
            fs::metadata(&existing).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(existing.join("child"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o777
        );
        assert_eq!(
            fs::metadata(existing.join("child/grandchild"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o777
        );
    }

    #[test]
    fn create_dir_all_with_default_permissions_rejects_file_parent() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("file-parent");
        fs::write(&file, "not a directory").unwrap();

        let error = create_dir_all_with_default_permissions(&file.join("child")).unwrap_err();

        assert!(error.to_string().contains("path is not a directory"));
        assert!(!file.join("child").exists());
    }

    #[cfg(unix)]
    #[test]
    fn create_dir_all_with_default_permissions_rejects_symlink_parent() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside");
        let link = dir.path().join("link");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, &link).unwrap();

        let error = create_dir_all_with_default_permissions(&link.join("child")).unwrap_err();

        assert!(error.to_string().contains("path is not a directory"));
        assert!(!outside.join("child").exists());
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn operation_journal_new_files_use_stable_default_mode_after_process_umask() {
        if let Some(root) = std::env::var_os(OPERATION_REPLAY_UMASK_CHILD_ENV) {
            run_operation_replay_umask_child(Path::new(&root));
            return;
        }

        let dir = tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("operation_journal_new_files_use_stable_default_mode_after_process_umask")
            .arg("--nocapture")
            .env(OPERATION_REPLAY_UMASK_CHILD_ENV, dir.path())
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "child test failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(target_os = "linux")]
    fn run_operation_replay_umask_child(root: &Path) {
        use std::os::unix::fs::PermissionsExt;

        let previous = unsafe { libc::umask(0o077) };
        let result = (|| {
            let workspace = root.join("workspace");
            let view = root.join("view");
            fs::create_dir(&workspace)?;
            let store = WorkspaceStore::open(&workspace)?;
            let base = store.create_checkpoint(None, None, true)?;
            let run_id = Uuid::new_v4();
            store.append_operation_event(
                run_id,
                base.checkpoint_id.clone(),
                WorkspaceOperation::CreateFile {
                    path: "nested/created.txt".to_string(),
                    mode: None,
                },
            )?;
            store.append_operation_event(
                run_id,
                base.checkpoint_id.clone(),
                WorkspaceOperation::CreateDir {
                    path: "created-dir".to_string(),
                    mode: None,
                },
            )?;
            store.append_write_operation(
                run_id,
                base.checkpoint_id.clone(),
                "write-parent/written.txt",
                0,
                b"payload",
            )?;
            store.append_operation_event(
                run_id,
                base.checkpoint_id,
                WorkspaceOperation::Truncate {
                    path: "truncate-parent/truncated.txt".to_string(),
                    len: 4,
                },
            )?;

            let report =
                store.replay_operation_journal(&run_id.to_string(), None, None, &view, false)?;

            assert_eq!(report.applied_events, 4);
            for name in [
                "nested/created.txt",
                "write-parent/written.txt",
                "truncate-parent/truncated.txt",
            ] {
                assert_eq!(
                    fs::metadata(view.join(name))?.permissions().mode() & 0o777,
                    0o666,
                    "{name}"
                );
            }
            for name in ["nested", "created-dir", "write-parent", "truncate-parent"] {
                assert_eq!(
                    fs::metadata(view.join(name))?.permissions().mode() & 0o777,
                    0o777,
                    "{name}"
                );
            }
            assert_eq!(
                fs::read_to_string(view.join("write-parent/written.txt"))?,
                "payload"
            );
            assert_eq!(
                fs::metadata(view.join("truncate-parent/truncated.txt"))?.len(),
                4
            );
            anyhow::Ok(())
        })();
        unsafe {
            libc::umask(previous);
        }
        result.unwrap();
    }

    #[test]
    fn operation_journal_create_file_does_not_overwrite_existing_file() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("artifact"), "keep").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id,
                WorkspaceOperation::CreateFile {
                    path: "artifact".to_string(),
                    mode: None,
                },
            )
            .unwrap();

        let view = dir.path().join("view");
        let error = store
            .replay_operation_journal(&run_id.to_string(), None, None, &view, false)
            .unwrap_err();

        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::AlreadyExists)
        );
        assert_eq!(fs::read_to_string(view.join("artifact")).unwrap(), "keep");
    }

    #[test]
    fn operation_journal_create_file_does_not_replace_existing_directory() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(workspace.join("artifact")).unwrap();
        fs::write(workspace.join("artifact/child.txt"), "keep").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id,
                WorkspaceOperation::CreateFile {
                    path: "artifact".to_string(),
                    mode: None,
                },
            )
            .unwrap();

        let view = dir.path().join("view");
        let error = store
            .replay_operation_journal(&run_id.to_string(), None, None, &view, false)
            .unwrap_err();

        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::AlreadyExists)
        );
        assert_eq!(
            fs::read_to_string(view.join("artifact/child.txt")).unwrap(),
            "keep"
        );
    }

    #[cfg(unix)]
    #[test]
    fn operation_journal_create_file_replays_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id,
                WorkspaceOperation::CreateFile {
                    path: "tool.sh".to_string(),
                    mode: Some(0o754),
                },
            )
            .unwrap();

        let view = dir.path().join("view");
        let report = store
            .replay_operation_journal(&run_id.to_string(), None, None, &view, false)
            .unwrap();

        assert_eq!(report.applied_events, 1);
        assert_eq!(
            fs::metadata(view.join("tool.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o754
        );
    }

    #[cfg(unix)]
    #[test]
    fn operation_journal_create_dir_replays_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id,
                WorkspaceOperation::CreateDir {
                    path: "bin".to_string(),
                    mode: Some(0o750),
                },
            )
            .unwrap();

        let view = dir.path().join("view");
        let report = store
            .replay_operation_journal(&run_id.to_string(), None, None, &view, false)
            .unwrap();

        assert_eq!(report.applied_events, 1);
        assert_eq!(
            fs::metadata(view.join("bin")).unwrap().permissions().mode() & 0o777,
            0o750
        );
    }

    #[test]
    fn operation_journal_create_dir_does_not_accept_existing_directory() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(workspace.join("artifact")).unwrap();
        fs::write(workspace.join("artifact/child.txt"), "keep").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id,
                WorkspaceOperation::CreateDir {
                    path: "artifact".to_string(),
                    mode: Some(0o700),
                },
            )
            .unwrap();

        let view = dir.path().join("view");
        let error = store
            .replay_operation_journal(&run_id.to_string(), None, None, &view, false)
            .unwrap_err();

        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::AlreadyExists)
        );
        assert_eq!(
            fs::read_to_string(view.join("artifact/child.txt")).unwrap(),
            "keep"
        );
    }

    #[cfg(unix)]
    #[test]
    fn operation_journal_fsync_accepts_write_only_created_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id.clone(),
                WorkspaceOperation::CreateFile {
                    path: "write-only.log".to_string(),
                    mode: Some(0o200),
                },
            )
            .unwrap();
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id,
                WorkspaceOperation::Fsync {
                    path: "write-only.log".to_string(),
                },
            )
            .unwrap();

        let view = dir.path().join("view");
        let report = store
            .replay_operation_journal(&run_id.to_string(), None, None, &view, false)
            .unwrap();

        assert_eq!(report.applied_events, 2);
        assert_eq!(
            fs::metadata(view.join("write-only.log"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o200
        );
    }

    #[test]
    fn operation_journal_rename_replaces_existing_target() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "new").unwrap();
        fs::write(workspace.join("b.txt"), "old").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id,
                WorkspaceOperation::RenamePath {
                    source_path: "a.txt".to_string(),
                    path: "b.txt".to_string(),
                },
            )
            .unwrap();

        let view = dir.path().join("view");
        let report = store
            .replay_operation_journal(&run_id.to_string(), None, None, &view, false)
            .unwrap();

        assert_eq!(report.applied_events, 1);
        assert!(!view.join("a.txt").exists());
        assert_eq!(fs::read_to_string(view.join("b.txt")).unwrap(), "new");
    }

    #[test]
    fn operation_journal_rename_to_same_path_is_noop() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "same").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id,
                WorkspaceOperation::RenamePath {
                    source_path: "a.txt".to_string(),
                    path: "a.txt".to_string(),
                },
            )
            .unwrap();

        let view = dir.path().join("view");
        let report = store
            .replay_operation_journal(&run_id.to_string(), None, None, &view, false)
            .unwrap();

        assert_eq!(report.applied_events, 1);
        assert_eq!(fs::read_to_string(view.join("a.txt")).unwrap(), "same");
    }

    #[test]
    fn operation_journal_replays_until_timestamp() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        let first = store
            .append_write_operation(run_id, base.checkpoint_id.clone(), "a.txt", 6, b"rust")
            .unwrap();
        while epoch_millis() <= first.ts {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id,
                WorkspaceOperation::Truncate {
                    path: "a.txt".to_string(),
                    len: 10,
                },
            )
            .unwrap();

        let view = dir.path().join("view");
        let report = store
            .replay_operation_journal(&run_id.to_string(), None, Some(first.ts), &view, false)
            .unwrap();

        assert_eq!(report.until_ts, Some(first.ts));
        assert_eq!(report.applied_events, 1);
        assert_eq!(
            fs::read_to_string(view.join("a.txt")).unwrap(),
            "hello rustd"
        );
    }

    #[cfg(unix)]
    #[test]
    fn operation_journal_chmod_replays_full_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("tool.sh"), "#!/bin/sh\n").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id,
                WorkspaceOperation::Chmod {
                    path: "tool.sh".to_string(),
                    readonly: false,
                    mode: Some(0o755),
                },
            )
            .unwrap();

        let view = dir.path().join("view");
        let report = store
            .replay_operation_journal(&run_id.to_string(), None, None, &view, false)
            .unwrap();

        assert_eq!(report.applied_events, 1);
        assert_eq!(
            fs::metadata(view.join("tool.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
    }

    #[cfg(unix)]
    #[test]
    fn operation_journal_chmod_without_mode_falls_back_to_readonly() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id,
                WorkspaceOperation::Chmod {
                    path: "a.txt".to_string(),
                    readonly: true,
                    mode: None,
                },
            )
            .unwrap();

        let view = dir.path().join("view");
        let report = store
            .replay_operation_journal(&run_id.to_string(), None, None, &view, false)
            .unwrap();

        assert_eq!(report.applied_events, 1);
        assert_eq!(
            fs::metadata(view.join("a.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o222,
            0
        );
    }

    #[test]
    fn operation_journal_replay_rejects_corrupt_write_object() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let view = dir.path().join("view");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_write_operation(run_id, base.checkpoint_id, "a.txt", 6, b"rust")
            .unwrap();
        fs::write(store.object_path(&content_id(b"rust")), "xxxx").unwrap();

        let error = store
            .replay_operation_journal(&run_id.to_string(), None, None, &view, false)
            .unwrap_err();

        assert!(
            error.to_string().contains("corrupt object content"),
            "{error:?}"
        );
        assert_eq!(
            fs::read_to_string(view.join("a.txt")).unwrap(),
            "hello world"
        );
    }

    #[test]
    fn operation_journal_restore_until_seq_zero_leaves_workspace_clean() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_write_operation(run_id, base.checkpoint_id.clone(), "a.txt", 6, b"rust")
            .unwrap();
        fs::write(workspace.join("a.txt"), "local scratch").unwrap();
        fs::write(workspace.join("extra.txt"), "remove me").unwrap();

        let report = store
            .restore_operation_journal(&run_id.to_string(), Some(0), None)
            .unwrap();

        assert_eq!(report.destination, store.root);
        assert_eq!(report.base_checkpoint, base.checkpoint_id);
        assert_eq!(report.until_seq, Some(0));
        assert_eq!(report.applied_events, 0);
        assert_eq!(
            fs::read_to_string(store.root.join("a.txt")).unwrap(),
            "hello world"
        );
        assert!(!store.root.join("extra.txt").exists());
        let status = store.status().unwrap();
        assert_eq!(status.head.as_deref(), Some(base.checkpoint_id.as_str()));
        assert!(!status.dirty);
        assert!(status.changes.is_empty());
        assert_eq!(
            store
                .list_operation_journal(&run_id.to_string())
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn operation_journal_restores_workspace_until_timestamp() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        let first = store
            .append_write_operation(run_id, base.checkpoint_id.clone(), "a.txt", 6, b"rust")
            .unwrap();
        while epoch_millis() <= first.ts {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id,
                WorkspaceOperation::Truncate {
                    path: "a.txt".to_string(),
                    len: 10,
                },
            )
            .unwrap();

        fs::write(workspace.join("a.txt"), "current").unwrap();
        fs::write(workspace.join("extra.txt"), "remove me").unwrap();
        let report = store
            .restore_operation_journal(&run_id.to_string(), None, Some(first.ts))
            .unwrap();

        assert_eq!(report.destination, store.root);
        assert_eq!(report.applied_events, 1);
        assert_eq!(
            fs::read_to_string(store.root.join("a.txt")).unwrap(),
            "hello rustd"
        );
        assert!(!store.root.join("extra.txt").exists());
        let status = store.status().unwrap();
        assert_eq!(
            status.head.as_deref(),
            Some(report.base_checkpoint.as_str())
        );
        assert!(status.dirty);
        assert_eq!(status.changes.len(), 1);
        assert_eq!(status.changes[0].kind, WorkspaceChangeKind::Modified);
        assert_eq!(status.changes[0].path, "a.txt");
        assert_eq!(
            store
                .list_operation_journal(&run_id.to_string())
                .unwrap()
                .len(),
            2
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn operation_journal_restore_removes_untracked_special_file() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_write_operation(run_id, base.checkpoint_id, "a.txt", 0, b"restored")
            .unwrap();
        let fifo = workspace.join("events.fifo");
        let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        let result = unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) };
        assert_eq!(
            result,
            0,
            "mkfifo failed: {}",
            std::io::Error::last_os_error()
        );

        let report = store
            .restore_operation_journal(&run_id.to_string(), None, None)
            .unwrap();

        assert_eq!(report.applied_events, 1);
        assert_eq!(
            fs::read_to_string(workspace.join("a.txt")).unwrap(),
            "restored"
        );
        assert!(!fifo.exists());
        assert!(fs::symlink_metadata(&fifo).is_err());
    }

    #[test]
    fn operation_journal_restore_cleans_temp_on_replay_failure() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_write_operation(run_id, base.checkpoint_id, "a.txt", 6, b"rust")
            .unwrap();
        fs::write(store.object_path(&content_id(b"rust")), "xxxx").unwrap();
        fs::write(workspace.join("a.txt"), "current").unwrap();

        let error = store
            .restore_operation_journal(&run_id.to_string(), None, None)
            .unwrap_err();

        assert!(
            error.to_string().contains("corrupt object content"),
            "{error:?}"
        );
        assert_eq!(
            fs::read_to_string(workspace.join("a.txt")).unwrap(),
            "current"
        );
        assert_eq!(
            fs::read_dir(store.store.join(RESTORE_DIR)).unwrap().count(),
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn operation_journal_restore_preserves_directory_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id.clone(),
                WorkspaceOperation::CreateDir {
                    path: "private".to_string(),
                    mode: Some(0o700),
                },
            )
            .unwrap();
        store
            .append_write_operation(
                run_id,
                base.checkpoint_id,
                "private/secret.txt",
                0,
                b"secret",
            )
            .unwrap();

        let report = store
            .restore_operation_journal(&run_id.to_string(), None, None)
            .unwrap();

        assert_eq!(report.applied_events, 2);
        assert_eq!(
            fs::metadata(workspace.join("private"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::read_to_string(workspace.join("private/secret.txt")).unwrap(),
            "secret"
        );
    }

    #[cfg(unix)]
    #[test]
    fn operation_journal_restore_preserves_file_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("tool.sh"), "#!/bin/sh\n").unwrap();
        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id,
                WorkspaceOperation::Chmod {
                    path: "tool.sh".to_string(),
                    readonly: false,
                    mode: Some(0o755),
                },
            )
            .unwrap();

        let report = store
            .restore_operation_journal(&run_id.to_string(), None, None)
            .unwrap();

        assert_eq!(report.applied_events, 1);
        assert_eq!(
            fs::metadata(workspace.join("tool.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
    }

    #[cfg(unix)]
    #[test]
    fn operation_journal_restore_replaces_symlink_parent_without_touching_target() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep.txt"), "outside").unwrap();
        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_write_operation(run_id, base.checkpoint_id, "link/created.txt", 0, b"inside")
            .unwrap();
        symlink(&outside, workspace.join("link")).unwrap();

        let report = store
            .restore_operation_journal(&run_id.to_string(), None, None)
            .unwrap();

        assert_eq!(report.applied_events, 1);
        assert!(fs::metadata(workspace.join("link")).unwrap().is_dir());
        assert!(
            !fs::symlink_metadata(workspace.join("link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(workspace.join("link/created.txt")).unwrap(),
            "inside"
        );
        assert_eq!(
            fs::read_to_string(outside.join("keep.txt")).unwrap(),
            "outside"
        );
        assert!(!outside.join("created.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn copy_tree_rejects_source_symlink_without_following_target() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let source_root = dir.path().join("source");
        let destination_root = dir.path().join("destination");
        let outside = dir.path().join("outside.txt");
        fs::create_dir(&source_root).unwrap();
        fs::create_dir(&destination_root).unwrap();
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, source_root.join("link.txt")).unwrap();

        let error = copy_tree(&source_root, &destination_root, &source_root).unwrap_err();

        assert!(error.to_string().contains("must not be a symlink"));
        assert!(!destination_root.join("link.txt").exists());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
        assert!(
            fs::symlink_metadata(source_root.join("link.txt"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[test]
    fn copy_tree_rejects_destination_symlink_parent_without_touching_target() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let source_root = dir.path().join("source");
        let destination_root = dir.path().join("destination");
        let outside = dir.path().join("outside");
        fs::create_dir_all(source_root.join("link")).unwrap();
        fs::write(source_root.join("link/file.txt"), "inside").unwrap();
        fs::create_dir(&destination_root).unwrap();
        fs::create_dir(&outside).unwrap();
        symlink(&outside, destination_root.join("link")).unwrap();

        let error = copy_tree(&source_root, &destination_root, &source_root).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("restore path must not traverse symlink")
        );
        assert!(!outside.join("file.txt").exists());
        assert!(
            fs::symlink_metadata(destination_root.join("link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn copy_tree_rejects_unsupported_source_file_type() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempdir().unwrap();
        let source_root = dir.path().join("source");
        let destination_root = dir.path().join("destination");
        let fifo = source_root.join("events.fifo");
        fs::create_dir(&source_root).unwrap();
        fs::create_dir(&destination_root).unwrap();
        let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        let result = unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) };
        assert_eq!(
            result,
            0,
            "mkfifo failed: {}",
            std::io::Error::last_os_error()
        );

        let error = copy_tree(&source_root, &destination_root, &source_root).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("unsupported restore source file type")
        );
        assert!(!destination_root.join("events.fifo").exists());
    }

    #[test]
    fn operation_recorder_wraps_adapter_lifecycle() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();

        let run_id = Uuid::new_v4();
        let (recorder, base) = WorkspaceOperationRecorder::begin(&workspace, run_id).unwrap();
        assert_eq!(recorder.run_id(), run_id);
        assert_eq!(recorder.base_checkpoint(), base.checkpoint_id);

        recorder.record_write("a.txt", 6, b"rust").unwrap();
        recorder.record_truncate("a.txt", 10).unwrap();
        recorder.record_rename_path("a.txt", "b.txt").unwrap();

        let events = recorder.events().unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].seq, 1);
        assert_eq!(events[2].seq, 3);
        assert_eq!(events[0].base_checkpoint, base.checkpoint_id);

        fs::rename(workspace.join("a.txt"), workspace.join("b.txt")).unwrap();
        fs::write(workspace.join("b.txt"), "hello rust").unwrap();
        let outcome = recorder.finish(true).unwrap();
        assert_eq!(outcome.operation_count, 3);
        assert_eq!(outcome.base_checkpoint, base.checkpoint_id);
        assert!(outcome.committed);
        assert!(outcome.journal_path.is_file());

        let store = WorkspaceStore::open(&workspace).unwrap();
        assert_eq!(store.head().unwrap(), Some(outcome.checkpoint_after));
        assert!(!store.operation_journal_path(&run_id.to_string()).exists());
        assert_eq!(
            outcome.journal_path,
            store.compacted_operation_journal_path(&run_id.to_string())
        );
        assert_eq!(
            store
                .list_operation_journal(&run_id.to_string())
                .unwrap()
                .len(),
            3
        );

        let view = dir.path().join("view");
        let report = store
            .replay_operation_journal(&run_id.to_string(), Some(2), None, &view, false)
            .unwrap();
        assert_eq!(report.applied_events, 2);
        assert_eq!(
            fs::read_to_string(view.join("a.txt")).unwrap(),
            "hello rust"
        );
    }

    #[test]
    fn operation_recorder_finish_allows_noop_runs() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();

        let run_id = Uuid::new_v4();
        let (recorder, base) = WorkspaceOperationRecorder::begin(&workspace, run_id).unwrap();
        let outcome = recorder.finish(true).unwrap();
        let store = WorkspaceStore::open(&workspace).unwrap();

        assert_eq!(outcome.operation_count, 0);
        assert_eq!(outcome.base_checkpoint, base.checkpoint_id);
        assert!(outcome.committed);
        assert_eq!(store.head().unwrap(), Some(outcome.checkpoint_after));
        assert!(!store.operation_journal_path(&run_id.to_string()).exists());
        assert!(
            !store
                .compacted_operation_journal_path(&run_id.to_string())
                .exists()
        );
        assert_eq!(
            fs::read_to_string(workspace.join("a.txt")).unwrap(),
            "hello world"
        );
    }

    #[test]
    fn operation_recorder_finish_does_not_advance_head_when_journal_validation_fails() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();

        let initial_store = WorkspaceStore::open(&workspace).unwrap();
        let head = initial_store
            .create_checkpoint(Some("head".to_string()), None, true)
            .unwrap();
        let head_id = head.checkpoint_id.clone();
        let run_id = Uuid::new_v4();
        let journal_path = initial_store.operation_journal_path(&run_id.to_string());
        drop(initial_store);
        let recorder =
            WorkspaceOperationRecorder::from_checkpoint(&workspace, run_id, head_id.clone())
                .unwrap();
        recorder.record_write("a.txt", 6, b"rust").unwrap();
        fs::write(workspace.join("a.txt"), "hello rustd").unwrap();
        fs::write(&journal_path, "{}\n").unwrap();

        let error = recorder.finish(true).unwrap_err();
        let store = WorkspaceStore::open(&workspace).unwrap();

        assert!(
            error
                .to_string()
                .contains("failed to parse operation journal"),
            "{error:?}"
        );
        assert_eq!(store.head().unwrap(), Some(head_id));
        assert!(store.operation_journal_path(&run_id.to_string()).exists());
        assert!(
            !store
                .compacted_operation_journal_path(&run_id.to_string())
                .exists()
        );
    }

    #[cfg(unix)]
    #[test]
    fn operation_recorder_finish_does_not_ignore_dangling_operation_journal_symlink() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();

        let run_id = Uuid::new_v4();
        let (recorder, _) = WorkspaceOperationRecorder::begin(&workspace, run_id).unwrap();
        let active = recorder.store.operation_journal_path(&run_id.to_string());
        let compacted = recorder
            .store
            .compacted_operation_journal_path(&run_id.to_string());
        symlink(workspace.join("missing-operation-journal-target"), &active).unwrap();

        let error = recorder.finish(false).unwrap_err();

        assert!(
            error.to_string().contains("not a regular file"),
            "{error:?}"
        );
        assert!(fs::symlink_metadata(&active).is_ok());
        assert!(!compacted.exists());
    }

    #[test]
    fn operation_journal_rejects_paths_outside_workspace() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();

        let error = store
            .append_operation_event(
                Uuid::new_v4(),
                base.checkpoint_id,
                WorkspaceOperation::CreateFile {
                    path: "../escape.txt".to_string(),
                    mode: None,
                },
            )
            .unwrap_err();

        assert!(
            error.to_string().contains("stay inside the workspace"),
            "{error:?}"
        );
    }

    #[test]
    fn operation_journal_rejects_create_mode_with_file_type_bits() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();

        let error = store
            .append_operation_event(
                run_id,
                base.checkpoint_id,
                WorkspaceOperation::CreateFile {
                    path: "a.txt".to_string(),
                    mode: Some(0o100755),
                },
            )
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("mode must only contain permission bits"),
            "{error:?}"
        );
        assert!(!store.operation_journal_path(&run_id.to_string()).exists());
    }

    #[test]
    fn operation_journal_rejects_chmod_mode_with_file_type_bits() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();
        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();

        let error = store
            .append_operation_event(
                run_id,
                base.checkpoint_id,
                WorkspaceOperation::Chmod {
                    path: "a.txt".to_string(),
                    readonly: false,
                    mode: Some(0o100755),
                },
            )
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("mode must only contain permission bits"),
            "{error:?}"
        );
        assert!(!store.operation_journal_path(&run_id.to_string()).exists());
    }

    #[test]
    fn operation_journal_rejects_unsafe_base_checkpoint_before_append() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let store = WorkspaceStore::open(&workspace).unwrap();
        let run_id = Uuid::new_v4();

        let error = store
            .append_operation_event(
                run_id,
                "../escape",
                WorkspaceOperation::CreateFile {
                    path: "a.txt".to_string(),
                    mode: None,
                },
            )
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("checkpoint id must be a safe file name"),
            "{error:?}"
        );
        assert!(!store.operation_journal_path(&run_id.to_string()).exists());
    }

    #[test]
    fn write_operation_rejects_unknown_base_before_storing_object() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let store = WorkspaceStore::open(&workspace).unwrap();
        let run_id = Uuid::new_v4();

        let error = store
            .append_write_operation(run_id, "ckpt_missing", "a.txt", 0, b"payload")
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("failed to read checkpoint ckpt_missing"),
            "{error:?}"
        );
        assert!(!store.operation_journal_path(&run_id.to_string()).exists());
        assert_eq!(
            fs::read_dir(store.store.join(OBJECT_DIR)).unwrap().count(),
            0
        );
    }

    #[test]
    fn write_operation_rejects_invalid_path_before_storing_object() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();

        let error = store
            .append_write_operation(run_id, base.checkpoint_id, "../escape.txt", 0, b"payload")
            .unwrap_err();

        assert!(
            error.to_string().contains("stay inside the workspace"),
            "{error:?}"
        );
        assert!(!store.operation_journal_path(&run_id.to_string()).exists());
        assert_eq!(
            fs::read_dir(store.store.join(OBJECT_DIR)).unwrap().count(),
            0
        );
    }

    #[test]
    fn write_operation_rejects_base_mismatch_before_storing_object() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let store = WorkspaceStore::open(&workspace).unwrap();
        let base_a = store
            .create_checkpoint(Some("base-a".to_string()), None, true)
            .unwrap();
        let base_b = store
            .create_checkpoint(Some("base-b".to_string()), None, true)
            .unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_operation_event(
                run_id,
                base_a.checkpoint_id,
                WorkspaceOperation::CreateFile {
                    path: "a.txt".to_string(),
                    mode: None,
                },
            )
            .unwrap();

        let error = store
            .append_write_operation(run_id, base_b.checkpoint_id, "a.txt", 0, b"payload")
            .unwrap_err();

        assert!(
            error.to_string().contains("already uses base checkpoint"),
            "{error:?}"
        );
        assert_eq!(
            fs::read_dir(store.store.join(OBJECT_DIR)).unwrap().count(),
            0
        );
    }

    #[test]
    fn journal_read_rejects_corrupted_event_paths() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let run_id = Uuid::new_v4();
        let (store, session, _) = WorkspaceStore::begin_run(&workspace, run_id).unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        store
            .finish_run(session, run_id, true, false, false)
            .unwrap();

        let path = store.journal_path(&run_id.to_string());
        let text = fs::read_to_string(&path).unwrap();
        let mut event =
            serde_json::from_str::<serde_json::Value>(text.lines().next().unwrap()).unwrap();
        event["path"] = serde_json::json!("../escape.txt");
        fs::write(
            &path,
            format!("{}\n", serde_json::to_string(&event).unwrap()),
        )
        .unwrap();

        let error = store.list_journal(&run_id.to_string()).unwrap_err();
        assert!(error.to_string().contains("invalid journal"), "{error:?}");
        assert!(
            error.to_string().contains("stay inside the workspace"),
            "{error:?}"
        );
    }

    #[test]
    fn journal_read_rejects_non_contiguous_seq() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let run_id = Uuid::new_v4();
        let (store, session, _) = WorkspaceStore::begin_run(&workspace, run_id).unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        store
            .finish_run(session, run_id, true, false, false)
            .unwrap();

        let path = store.journal_path(&run_id.to_string());
        let text = fs::read_to_string(&path).unwrap();
        let mut event =
            serde_json::from_str::<serde_json::Value>(text.lines().next().unwrap()).unwrap();
        event["seq"] = serde_json::json!(2);
        fs::write(
            &path,
            format!("{}\n", serde_json::to_string(&event).unwrap()),
        )
        .unwrap();

        let error = store.list_journal(&run_id.to_string()).unwrap_err();
        assert!(
            error.to_string().contains("expected seq 1, found 2"),
            "{error:?}"
        );
    }

    #[test]
    fn journal_read_rejects_mixed_target_checkpoint() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let run_id = Uuid::new_v4();
        let (store, session, _) = WorkspaceStore::begin_run(&workspace, run_id).unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        fs::write(workspace.join("b.txt"), "new").unwrap();
        store
            .finish_run(session, run_id, true, false, false)
            .unwrap();

        let path = store.journal_path(&run_id.to_string());
        let text = fs::read_to_string(&path).unwrap();
        let mut events = text
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        events[1]["target_checkpoint"] = serde_json::json!("ckpt_conflict");
        let contents = events
            .iter()
            .map(|event| serde_json::to_string(event).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, format!("{contents}\n")).unwrap();

        let error = store.list_journal(&run_id.to_string()).unwrap_err();
        assert!(
            error.to_string().contains("target checkpoint mismatch"),
            "{error:?}"
        );
    }

    #[test]
    fn journal_read_rejects_decreasing_timestamp() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let run_id = Uuid::new_v4();
        let (store, session, _) = WorkspaceStore::begin_run(&workspace, run_id).unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        fs::write(workspace.join("b.txt"), "new").unwrap();
        store
            .finish_run(session, run_id, true, false, false)
            .unwrap();

        let path = store.journal_path(&run_id.to_string());
        let text = fs::read_to_string(&path).unwrap();
        let mut events = text
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        let first_ts = events[0]["ts"].as_u64().unwrap_or(1);
        events[1]["ts"] = serde_json::json!(first_ts.saturating_sub(1));
        let contents = events
            .iter()
            .map(|event| serde_json::to_string(event).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, format!("{contents}\n")).unwrap();

        let error = store.list_journal(&run_id.to_string()).unwrap_err();
        assert!(
            error.to_string().contains("timestamp went backwards"),
            "{error:?}"
        );
    }

    #[test]
    fn operation_journal_read_rejects_corrupted_event_paths() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_write_operation(run_id, base.checkpoint_id, "a.txt", 6, b"rust")
            .unwrap();

        let path = store.operation_journal_path(&run_id.to_string());
        let text = fs::read_to_string(&path).unwrap();
        let mut event =
            serde_json::from_str::<serde_json::Value>(text.lines().next().unwrap()).unwrap();
        event["path"] = serde_json::json!("../escape.txt");
        fs::write(
            &path,
            format!("{}\n", serde_json::to_string(&event).unwrap()),
        )
        .unwrap();

        let error = store
            .list_operation_journal(&run_id.to_string())
            .unwrap_err();
        assert!(
            error.to_string().contains("invalid operation journal"),
            "{error:?}"
        );
        assert!(
            error.to_string().contains("stay inside the workspace"),
            "{error:?}"
        );
    }

    #[test]
    fn operation_journal_read_rejects_non_contiguous_seq() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_write_operation(run_id, base.checkpoint_id, "a.txt", 6, b"rust")
            .unwrap();

        let path = store.operation_journal_path(&run_id.to_string());
        let text = fs::read_to_string(&path).unwrap();
        let mut event =
            serde_json::from_str::<serde_json::Value>(text.lines().next().unwrap()).unwrap();
        event["seq"] = serde_json::json!(2);
        fs::write(
            &path,
            format!("{}\n", serde_json::to_string(&event).unwrap()),
        )
        .unwrap();

        let error = store
            .list_operation_journal(&run_id.to_string())
            .unwrap_err();
        assert!(
            error.to_string().contains("expected seq 1, found 2"),
            "{error:?}"
        );
    }

    #[test]
    fn operation_journal_read_rejects_mixed_base_checkpoint() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_write_operation(run_id, base.checkpoint_id.clone(), "a.txt", 6, b"rust")
            .unwrap();
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id,
                WorkspaceOperation::Truncate {
                    path: "a.txt".to_string(),
                    len: 10,
                },
            )
            .unwrap();

        let path = store.operation_journal_path(&run_id.to_string());
        let text = fs::read_to_string(&path).unwrap();
        let mut events = text
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        events[1]["base_checkpoint"] = serde_json::json!("ckpt_conflict");
        let contents = events
            .iter()
            .map(|event| serde_json::to_string(event).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, format!("{contents}\n")).unwrap();

        let error = store
            .list_operation_journal(&run_id.to_string())
            .unwrap_err();
        assert!(
            error.to_string().contains("base checkpoint mismatch"),
            "{error:?}"
        );
    }

    #[test]
    fn operation_journal_read_rejects_decreasing_timestamp() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "hello world").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        store
            .append_write_operation(run_id, base.checkpoint_id.clone(), "a.txt", 6, b"rust")
            .unwrap();
        store
            .append_operation_event(
                run_id,
                base.checkpoint_id,
                WorkspaceOperation::Truncate {
                    path: "a.txt".to_string(),
                    len: 10,
                },
            )
            .unwrap();

        let path = store.operation_journal_path(&run_id.to_string());
        let text = fs::read_to_string(&path).unwrap();
        let mut events = text
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        let first_ts = events[0]["ts"].as_u64().unwrap_or(1);
        events[1]["ts"] = serde_json::json!(first_ts.saturating_sub(1));
        let contents = events
            .iter()
            .map(|event| serde_json::to_string(event).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, format!("{contents}\n")).unwrap();

        let error = store
            .list_operation_journal(&run_id.to_string())
            .unwrap_err();
        assert!(
            error.to_string().contains("timestamp went backwards"),
            "{error:?}"
        );
    }

    #[test]
    fn operation_journal_append_stress_preserves_sequence_and_replay_content() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let view = dir.path().join("view");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.bin"), Vec::<u8>::new()).unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();
        let expected = (0u8..64).collect::<Vec<_>>();
        for (offset, byte) in expected.iter().copied().enumerate() {
            store
                .append_write_operation(
                    run_id,
                    base.checkpoint_id.clone(),
                    "a.bin",
                    offset as u64,
                    &[byte],
                )
                .unwrap();
        }

        let events = store.list_operation_journal(&run_id.to_string()).unwrap();
        assert_eq!(events.len(), expected.len());
        for (index, event) in events.iter().enumerate() {
            assert_eq!(event.seq, index + 1);
        }

        let report = store
            .replay_operation_journal(&run_id.to_string(), None, None, &view, false)
            .unwrap();

        assert_eq!(report.applied_events, expected.len());
        assert_eq!(fs::read(view.join("a.bin")).unwrap(), expected);
        assert!(store.verify().unwrap().ok);
    }

    #[test]
    fn operation_journal_append_scales_linearly_with_event_count() {
        // Guard against the old O(N^2) append path, which re-read and rewrote
        // the whole journal on every event. Append-only journaling makes N
        // events cost N single-line appends. The budget is set so the quadratic
        // path would miss it by orders of magnitude on any runner, without
        // being flaky on slow disks.
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.bin"), Vec::<u8>::new()).unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let base = store.create_checkpoint(None, None, true).unwrap();
        let run_id = Uuid::new_v4();

        const EVENT_COUNT: usize = 1500;
        let budget = std::time::Duration::from_secs(20);
        let start = std::time::Instant::now();
        for offset in 0..EVENT_COUNT as u64 {
            store
                .append_write_operation(
                    run_id,
                    base.checkpoint_id.clone(),
                    "a.bin",
                    offset,
                    &[offset as u8],
                )
                .unwrap();
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < budget,
            "appended {EVENT_COUNT} events in {elapsed:?}, expected well under {budget:?} \
             (a quadratic append path would be orders of magnitude slower)"
        );

        let events = store.list_operation_journal(&run_id.to_string()).unwrap();
        assert_eq!(events.len(), EVENT_COUNT);
        for (index, event) in events.iter().enumerate() {
            assert_eq!(event.seq, index + 1);
        }
        assert!(store.verify().unwrap().ok);
    }

    #[test]
    fn operation_journal_rejects_mixed_base_checkpoints() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();
        let store = WorkspaceStore::open(&workspace).unwrap();
        let first = store
            .create_checkpoint(Some("first".to_string()), None, true)
            .unwrap();
        let run_id = Uuid::new_v4();

        store
            .append_operation_event(
                run_id,
                first.checkpoint_id,
                WorkspaceOperation::Fsync {
                    path: "a.txt".to_string(),
                },
            )
            .unwrap();

        fs::write(workspace.join("a.txt"), "two").unwrap();
        let second = store
            .create_checkpoint(Some("second".to_string()), None, true)
            .unwrap();
        let error = store
            .append_operation_event(
                run_id,
                second.checkpoint_id,
                WorkspaceOperation::Fsync {
                    path: "a.txt".to_string(),
                },
            )
            .unwrap_err();

        assert!(
            error.to_string().contains("already uses base checkpoint"),
            "{error:?}"
        );
    }

    #[test]
    fn operation_journal_rejects_append_after_compaction() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();
        let run_id = Uuid::new_v4();
        let (recorder, base) = WorkspaceOperationRecorder::begin(&workspace, run_id).unwrap();
        recorder.record_write("a.txt", 0, b"two").unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        recorder.finish(true).unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let error = store
            .append_write_operation(run_id, base.checkpoint_id, "a.txt", 0, b"bad")
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("compacted and cannot be appended"),
            "{error:?}"
        );
    }

    #[test]
    fn journal_events_expose_stable_redo_schema() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let run_id = Uuid::new_v4();
        let (store, session, _) = WorkspaceStore::begin_run(&workspace, run_id).unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        let outcome = store
            .finish_run(session, run_id, true, false, false)
            .unwrap();
        assert_eq!(outcome.changes.len(), 1);

        let events = store.list_journal(&run_id.to_string()).unwrap();

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].schema_version, FS_JOURNAL_SCHEMA_VERSION);
        assert_eq!(events[0].seq, 1);
        assert_eq!(events[0].op, WorkspaceJournalOp::WriteFile);
        assert_eq!(events[0].path, "a.txt");
        assert_eq!(events[0].base_checkpoint, outcome.checkpoint_before);
        assert_eq!(events[0].target_checkpoint, outcome.checkpoint_after);
    }

    #[test]
    fn commit_does_not_advance_head_when_journal_validation_fails() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let before = store
            .create_checkpoint(Some("before".to_string()), None, true)
            .unwrap();
        let run_id = Uuid::new_v4();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        let after = store
            .create_checkpoint(Some("after".to_string()), Some(run_id), false)
            .unwrap();
        fs::write(store.journal_path(&run_id.to_string()), "{}\n").unwrap();

        let error = store.commit_with_report(&after.checkpoint_id).unwrap_err();

        assert!(
            error.to_string().contains("failed to parse journal"),
            "{error:?}"
        );
        assert_eq!(store.head().unwrap(), Some(before.checkpoint_id));
        assert!(store.journal_path(&run_id.to_string()).exists());
        assert!(!store.compacted_journal_path(&run_id.to_string()).exists());
    }

    #[test]
    fn commit_does_not_compact_journal_when_head_ref_is_unwritable() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let initial_store = WorkspaceStore::open(&workspace).unwrap();
        initial_store
            .create_checkpoint(Some("head".to_string()), None, true)
            .unwrap();
        drop(initial_store);
        let run_id = Uuid::new_v4();
        let (store, session, _) = WorkspaceStore::begin_run(&workspace, run_id).unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        let outcome = store
            .finish_run(session, run_id, true, false, false)
            .unwrap();
        let active = store.journal_path(&run_id.to_string());
        let compacted = store.compacted_journal_path(&run_id.to_string());
        fs::remove_file(store.head_path()).unwrap();
        fs::create_dir(store.head_path()).unwrap();

        let error = store
            .commit_with_report(&outcome.checkpoint_after)
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("workspace metadata head ref is not a regular file"),
            "{error:?}"
        );
        assert!(active.exists());
        assert!(!compacted.exists());
    }

    #[cfg(unix)]
    #[test]
    fn commit_does_not_compact_journal_when_head_ref_is_symlink() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let initial_store = WorkspaceStore::open(&workspace).unwrap();
        initial_store
            .create_checkpoint(Some("head".to_string()), None, true)
            .unwrap();
        drop(initial_store);
        let run_id = Uuid::new_v4();
        let (store, session, _) = WorkspaceStore::begin_run(&workspace, run_id).unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        let outcome = store
            .finish_run(session, run_id, true, false, false)
            .unwrap();
        let active = store.journal_path(&run_id.to_string());
        let compacted = store.compacted_journal_path(&run_id.to_string());
        fs::remove_file(store.head_path()).unwrap();
        symlink(workspace.join("missing-head-target"), store.head_path()).unwrap();

        let error = store
            .commit_with_report(&outcome.checkpoint_after)
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("workspace metadata head ref is not a regular file"),
            "{error:?}"
        );
        assert!(active.exists());
        assert!(!compacted.exists());
    }

    #[cfg(unix)]
    #[test]
    fn commit_rejects_dangling_checkpoint_symlink_as_invalid_metadata() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let before = store
            .create_checkpoint(Some("before".to_string()), None, true)
            .unwrap();
        let dangling_id = "ckpt_dangling";
        let checkpoint_path = store.checkpoint_path(dangling_id);
        symlink(
            workspace.join("missing-checkpoint-target"),
            &checkpoint_path,
        )
        .unwrap();

        let error = store.commit_with_report(dangling_id).unwrap_err();

        assert!(
            error.to_string().contains("not a regular file"),
            "{error:?}"
        );
        assert!(!error.to_string().contains("unknown checkpoint"));
        assert_eq!(store.head().unwrap(), Some(before.checkpoint_id));
        assert!(fs::symlink_metadata(&checkpoint_path).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn dangling_journal_symlink_is_not_treated_as_missing() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let before = store
            .create_checkpoint(Some("before".to_string()), None, true)
            .unwrap();
        let run_id = Uuid::new_v4();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        let after = store
            .create_checkpoint(Some("after".to_string()), Some(run_id), false)
            .unwrap();
        let active = store.journal_path(&run_id.to_string());
        symlink(workspace.join("missing-journal-target"), &active).unwrap();

        let list_error = store.list_journal(&run_id.to_string()).unwrap_err();
        assert!(
            list_error.to_string().contains("not a regular file"),
            "{list_error:?}"
        );

        let commit_error = store.commit_with_report(&after.checkpoint_id).unwrap_err();

        assert!(
            commit_error.to_string().contains("not a regular file"),
            "{commit_error:?}"
        );
        assert_eq!(store.head().unwrap(), Some(before.checkpoint_id));
        assert!(fs::symlink_metadata(&active).is_ok());
        assert!(!store.compacted_journal_path(&run_id.to_string()).exists());
    }

    #[test]
    fn checkpoint_create_report_does_not_advance_head_when_journal_validation_fails() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let before = store
            .create_checkpoint(Some("before".to_string()), None, true)
            .unwrap();
        let run_id = Uuid::new_v4();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        fs::write(store.journal_path(&run_id.to_string()), "{}\n").unwrap();

        let error = store
            .create_checkpoint_with_commit_report(Some("after".to_string()), Some(run_id))
            .unwrap_err();

        assert!(
            error.to_string().contains("failed to parse journal"),
            "{error:?}"
        );
        assert_eq!(store.head().unwrap(), Some(before.checkpoint_id));
        assert!(store.journal_path(&run_id.to_string()).exists());
        assert!(!store.compacted_journal_path(&run_id.to_string()).exists());
    }

    #[test]
    fn commit_does_not_advance_head_when_operation_journal_validation_fails() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let before = store
            .create_checkpoint(Some("before".to_string()), None, true)
            .unwrap();
        let run_id = Uuid::new_v4();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        let after = store
            .create_checkpoint(Some("after".to_string()), Some(run_id), false)
            .unwrap();
        fs::write(store.operation_journal_path(&run_id.to_string()), "{}\n").unwrap();

        let error = store.commit_with_report(&after.checkpoint_id).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("failed to parse operation journal"),
            "{error:?}"
        );
        assert_eq!(store.head().unwrap(), Some(before.checkpoint_id));
        assert!(store.operation_journal_path(&run_id.to_string()).exists());
        assert!(
            !store
                .compacted_operation_journal_path(&run_id.to_string())
                .exists()
        );
    }

    #[test]
    fn commit_does_not_advance_head_when_compacted_journal_validation_fails() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let before = store
            .create_checkpoint(Some("before".to_string()), None, true)
            .unwrap();
        let run_id = Uuid::new_v4();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        let after = store
            .create_checkpoint(Some("after".to_string()), Some(run_id), false)
            .unwrap();
        let compacted = store.compacted_journal_path(&run_id.to_string());
        fs::create_dir_all(compacted.parent().unwrap()).unwrap();
        fs::write(&compacted, "{}\n").unwrap();

        let error = store.commit_with_report(&after.checkpoint_id).unwrap_err();

        assert!(
            error.to_string().contains("failed to parse journal"),
            "{error:?}"
        );
        assert_eq!(store.head().unwrap(), Some(before.checkpoint_id));
        assert!(!store.journal_path(&run_id.to_string()).exists());
        assert!(compacted.exists());
    }

    #[test]
    fn commit_does_not_advance_head_when_compacted_operation_journal_validation_fails() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let store = WorkspaceStore::open(&workspace).unwrap();
        let before = store
            .create_checkpoint(Some("before".to_string()), None, true)
            .unwrap();
        let run_id = Uuid::new_v4();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        let after = store
            .create_checkpoint(Some("after".to_string()), Some(run_id), false)
            .unwrap();
        let compacted = store.compacted_operation_journal_path(&run_id.to_string());
        fs::create_dir_all(compacted.parent().unwrap()).unwrap();
        fs::write(&compacted, "{}\n").unwrap();

        let error = store.commit_with_report(&after.checkpoint_id).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("failed to parse operation journal"),
            "{error:?}"
        );
        assert_eq!(store.head().unwrap(), Some(before.checkpoint_id));
        assert!(!store.operation_journal_path(&run_id.to_string()).exists());
        assert!(compacted.exists());
    }

    #[test]
    fn commit_does_not_overwrite_conflicting_compacted_journal() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let initial_store = WorkspaceStore::open(&workspace).unwrap();
        let head = initial_store
            .create_checkpoint(Some("head".to_string()), None, true)
            .unwrap();
        drop(initial_store);

        let run_id = Uuid::new_v4();
        let (store, session, _) = WorkspaceStore::begin_run(&workspace, run_id).unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        let outcome = store
            .finish_run(session, run_id, true, false, false)
            .unwrap();

        let active = store.journal_path(&run_id.to_string());
        let compacted = store.compacted_journal_path(&run_id.to_string());
        fs::create_dir_all(compacted.parent().unwrap()).unwrap();
        let compacted_contents = fs::read(&active).unwrap();
        fs::write(&compacted, &compacted_contents).unwrap();

        let active_text = fs::read_to_string(&active).unwrap();
        let mut event =
            serde_json::from_str::<serde_json::Value>(active_text.lines().next().unwrap()).unwrap();
        event["path"] = serde_json::json!("conflicting.txt");
        fs::write(
            &active,
            format!("{}\n", serde_json::to_string(&event).unwrap()),
        )
        .unwrap();

        let error = store
            .commit_with_report(&outcome.checkpoint_after)
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("active and compacted journal conflict"),
            "{error:?}"
        );
        assert_eq!(store.head().unwrap(), Some(head.checkpoint_id));
        assert!(active.exists());
        assert!(compacted.exists());
        assert_eq!(fs::read(&compacted).unwrap(), compacted_contents);
    }

    #[test]
    fn verify_reports_conflicting_active_and_compacted_journal() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let run_id = Uuid::new_v4();
        let (store, session, _) = WorkspaceStore::begin_run(&workspace, run_id).unwrap();
        fs::write(workspace.join("a.txt"), "two").unwrap();
        store
            .finish_run(session, run_id, true, false, false)
            .unwrap();

        let active = store.journal_path(&run_id.to_string());
        let compacted = store.compacted_journal_path(&run_id.to_string());
        fs::create_dir_all(compacted.parent().unwrap()).unwrap();
        let compacted_contents = fs::read(&active).unwrap();
        fs::write(&compacted, &compacted_contents).unwrap();

        let active_text = fs::read_to_string(&active).unwrap();
        let mut event =
            serde_json::from_str::<serde_json::Value>(active_text.lines().next().unwrap()).unwrap();
        event["path"] = serde_json::json!("conflicting.txt");
        fs::write(
            &active,
            format!("{}\n", serde_json::to_string(&event).unwrap()),
        )
        .unwrap();

        let verify = store.verify().unwrap();

        assert!(!verify.ok);
        assert_eq!(verify.invalid_journals.len(), 1);
        assert!(
            verify.invalid_journals[0].contains("conflict"),
            "{verify:?}"
        );
        assert!(verify.invalid_checkpoints.is_empty());
        assert!(verify.invalid_refs.is_empty());
    }

    #[test]
    fn transaction_helper_finishes_and_commits_workspace_run() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let run_id = Uuid::new_v4();
        let (transaction, before) = WorkspaceTransaction::begin(&workspace, run_id).unwrap();
        assert_eq!(
            transaction.checkpoint_before(),
            Some(before.checkpoint_id.as_str())
        );

        fs::write(workspace.join("a.txt"), "two").unwrap();
        let outcome = transaction.finish(true, false, true).unwrap();
        let store = WorkspaceStore::open(&workspace).unwrap();

        assert_eq!(
            store.head().unwrap(),
            Some(outcome.checkpoint_after.clone())
        );
        assert_eq!(outcome.checkpoint_before, before.checkpoint_id);
        assert!(outcome.committed);
        assert!(!store.journal_path(&run_id.to_string()).exists());
        assert_eq!(
            outcome.journal_path,
            store.compacted_journal_path(&run_id.to_string())
        );
        assert_eq!(store.list_journal(&run_id.to_string()).unwrap().len(), 1);
    }

    #[test]
    fn transaction_helper_rolls_back_failed_run_and_restores_head() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("a.txt"), "one").unwrap();

        let run_id = Uuid::new_v4();
        let (transaction, before) = WorkspaceTransaction::begin(&workspace, run_id).unwrap();
        fs::write(workspace.join("a.txt"), "bad").unwrap();

        let outcome = transaction.finish(false, true, false).unwrap();
        let store = WorkspaceStore::open(&workspace).unwrap();

        assert_eq!(fs::read_to_string(workspace.join("a.txt")).unwrap(), "one");
        assert!(!outcome.committed);
        assert!(outcome.rolled_back);
        assert_eq!(outcome.checkpoint_before, before.checkpoint_id);
        assert_ne!(outcome.checkpoint_before, outcome.checkpoint_after);
        assert_eq!(
            outcome.rollback.as_ref().unwrap().checkpoint_id,
            outcome.checkpoint_before
        );
        assert_eq!(store.head().unwrap(), Some(outcome.checkpoint_before));
        assert!(store.journal_path(&run_id.to_string()).exists());
        assert!(!store.compacted_journal_path(&run_id.to_string()).exists());
    }
}
