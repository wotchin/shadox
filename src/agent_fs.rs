use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const STORE_DIR: &str = ".shadox/fs";
const FUSE_CONTROL_DIR: &str = "fuse-control";
const FUSE_METRICS_DIR: &str = "fuse-metrics";
const SCHEMA_VERSION: u32 = 1;
const MAX_DELAY_MS: u64 = 600_000;
const MAX_FREEZE_TIMEOUT_MS: u64 = 600_000;

pub const AGENT_FS_OPS: &[&str] = &[
    "lookup",
    "getattr",
    "open",
    "read",
    "write",
    "create",
    "mkdir",
    "unlink",
    "rmdir",
    "rename",
    "setattr",
    "fsync",
    "readdir",
    "symlink",
    "link",
    "setxattr",
    "getxattr",
    "listxattr",
    "removexattr",
    "getlk",
    "setlk",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentFsControlKnobs {
    pub op: Option<String>,
    pub path_contains: Option<String>,
    pub max_iops: Option<u64>,
    pub read_bytes_per_second: Option<u64>,
    pub write_bytes_per_second: Option<u64>,
    pub delay_ms: Option<u64>,
    pub error_errno: Option<i32>,
    pub freeze: bool,
    pub freeze_timeout_ms: Option<u64>,
}

impl AgentFsControlKnobs {
    pub fn has_effect(&self) -> bool {
        self.op.is_some()
            || self.path_contains.is_some()
            || self.max_iops.is_some()
            || self.read_bytes_per_second.is_some()
            || self.write_bytes_per_second.is_some()
            || self.delay_ms.is_some()
            || self.error_errno.is_some()
            || self.freeze
            || self.freeze_timeout_ms.is_some()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentFsControlProfile {
    pub kind: String,
    pub schema_version: u32,
    pub run_id: String,
    pub enabled: bool,
    pub updated_at_ms: u128,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_contains: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_iops: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_bytes_per_second: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_bytes_per_second: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_errno: Option<i32>,
    #[serde(default)]
    pub freeze: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeze_timeout_ms: Option<u64>,
}

impl AgentFsControlProfile {
    pub fn from_knobs(run_id: impl AsRef<str>, knobs: AgentFsControlKnobs) -> anyhow::Result<Self> {
        let run_id = normalize_run_id(run_id.as_ref())?;
        let profile = Self {
            kind: "shadox.agent_fs_control".to_string(),
            schema_version: SCHEMA_VERSION,
            run_id,
            enabled: true,
            updated_at_ms: now_ms(),
            op: knobs.op.map(normalize_op).transpose()?,
            path_contains: knobs.path_contains,
            max_iops: knobs.max_iops,
            read_bytes_per_second: knobs.read_bytes_per_second,
            write_bytes_per_second: knobs.write_bytes_per_second,
            delay_ms: knobs.delay_ms,
            error_errno: knobs.error_errno,
            freeze: knobs.freeze,
            freeze_timeout_ms: knobs.freeze_timeout_ms,
        };
        profile.validate()?;
        Ok(profile)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        normalize_run_id(&self.run_id)?;
        if self.kind != "shadox.agent_fs_control" {
            anyhow::bail!(
                "agent fs control profile has unsupported kind: {}",
                self.kind
            );
        }
        if self.schema_version != SCHEMA_VERSION {
            anyhow::bail!(
                "agent fs control profile has unsupported schema_version: {}",
                self.schema_version
            );
        }
        if let Some(op) = &self.op {
            normalize_op(op)?;
        }
        if self.path_contains.as_deref() == Some("") {
            anyhow::bail!("path_contains must not be empty");
        }
        validate_positive(self.max_iops, "max_iops")?;
        validate_positive(self.read_bytes_per_second, "read_bytes_per_second")?;
        validate_positive(self.write_bytes_per_second, "write_bytes_per_second")?;
        if let Some(delay_ms) = self.delay_ms
            && delay_ms > MAX_DELAY_MS
        {
            anyhow::bail!("delay_ms must be <= {MAX_DELAY_MS}");
        }
        if let Some(errno) = self.error_errno
            && !(1..=4095).contains(&errno)
        {
            anyhow::bail!("error_errno must be between 1 and 4095");
        }
        if let Some(timeout_ms) = self.freeze_timeout_ms
            && (timeout_ms == 0 || timeout_ms > MAX_FREEZE_TIMEOUT_MS)
        {
            anyhow::bail!("freeze_timeout_ms must be between 1 and {MAX_FREEZE_TIMEOUT_MS}");
        }
        Ok(())
    }

    pub fn matches(&self, op: &str, path: Option<&str>) -> bool {
        if !self.enabled {
            return false;
        }
        if let Some(expected_op) = &self.op
            && expected_op != op
        {
            return false;
        }
        if let Some(needle) = &self.path_contains {
            let Some(path) = path else {
                return false;
            };
            if !path.contains(needle) {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentFsControlReport {
    pub kind: String,
    pub run_id: String,
    pub control_path: PathBuf,
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<AgentFsControlProfile>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentFsMetricBucket {
    pub ops: u64,
    pub ok: u64,
    pub errors: u64,
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub latency_total_us: u128,
    pub latency_max_us: u128,
    pub throttle_sleep_ms: u128,
    pub injected_delay_ms: u128,
    pub freeze_wait_ms: u128,
    pub injected_errors: u64,
}

impl AgentFsMetricBucket {
    pub fn empty() -> Self {
        Self {
            ops: 0,
            ok: 0,
            errors: 0,
            bytes_read: 0,
            bytes_written: 0,
            latency_total_us: 0,
            latency_max_us: 0,
            throttle_sleep_ms: 0,
            injected_delay_ms: 0,
            freeze_wait_ms: 0,
            injected_errors: 0,
        }
    }
}

impl Default for AgentFsMetricBucket {
    fn default() -> Self {
        Self::empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentFsMetricsSnapshot {
    pub kind: String,
    pub schema_version: u32,
    pub run_id: String,
    pub started_at_ms: u128,
    pub updated_at_ms: u128,
    pub uptime_ms: u128,
    pub inflight: u64,
    pub total: AgentFsMetricBucket,
    pub by_op: BTreeMap<String, AgentFsMetricBucket>,
}

impl AgentFsMetricsSnapshot {
    pub fn empty(run_id: impl AsRef<str>) -> anyhow::Result<Self> {
        Ok(Self {
            kind: "shadox.agent_fs_metrics".to_string(),
            schema_version: SCHEMA_VERSION,
            run_id: normalize_run_id(run_id.as_ref())?,
            started_at_ms: now_ms(),
            updated_at_ms: now_ms(),
            uptime_ms: 0,
            inflight: 0,
            total: AgentFsMetricBucket::empty(),
            by_op: BTreeMap::new(),
        })
    }
}

pub fn read_agent_fs_control_profile(
    workspace: impl AsRef<Path>,
    run_id: impl AsRef<str>,
) -> anyhow::Result<Option<AgentFsControlProfile>> {
    let path = agent_fs_control_path(workspace, run_id)?;
    match fs::read(&path) {
        Ok(bytes) => {
            let profile: AgentFsControlProfile = serde_json::from_slice(&bytes)
                .with_context(|| format!("failed to parse agent fs control {}", path.display()))?;
            profile.validate()?;
            Ok(Some(profile))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub fn agent_fs_control_status(
    workspace: impl AsRef<Path>,
    run_id: impl AsRef<str>,
) -> anyhow::Result<AgentFsControlReport> {
    let path = agent_fs_control_path(&workspace, &run_id)?;
    let run_id = normalize_run_id(run_id.as_ref())?;
    let profile = read_agent_fs_control_profile(workspace, &run_id)?;
    Ok(AgentFsControlReport {
        kind: "shadox.agent_fs_control_status".to_string(),
        run_id,
        control_path: path,
        active: profile.is_some(),
        profile,
    })
}

pub fn write_agent_fs_control_profile(
    workspace: impl AsRef<Path>,
    profile: &AgentFsControlProfile,
) -> anyhow::Result<AgentFsControlReport> {
    profile.validate()?;
    let path = agent_fs_control_path(workspace, &profile.run_id)?;
    write_json_atomic(&path, profile)?;
    Ok(AgentFsControlReport {
        kind: "shadox.agent_fs_control_status".to_string(),
        run_id: profile.run_id.clone(),
        control_path: path,
        active: true,
        profile: Some(profile.clone()),
    })
}

pub fn clear_agent_fs_control_profile(
    workspace: impl AsRef<Path>,
    run_id: impl AsRef<str>,
) -> anyhow::Result<AgentFsControlReport> {
    let path = agent_fs_control_path(&workspace, &run_id)?;
    let run_id = normalize_run_id(run_id.as_ref())?;
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    Ok(AgentFsControlReport {
        kind: "shadox.agent_fs_control_status".to_string(),
        run_id,
        control_path: path,
        active: false,
        profile: None,
    })
}

pub fn read_agent_fs_metrics(
    workspace: impl AsRef<Path>,
    run_id: impl AsRef<str>,
) -> anyhow::Result<AgentFsMetricsSnapshot> {
    let path = agent_fs_metrics_path(workspace, run_id)?;
    let bytes = fs::read(&path)
        .with_context(|| format!("failed to read agent fs metrics {}", path.display()))?;
    let snapshot: AgentFsMetricsSnapshot = serde_json::from_slice(&bytes)
        .with_context(|| format!("failed to parse agent fs metrics {}", path.display()))?;
    if snapshot.kind != "shadox.agent_fs_metrics" {
        anyhow::bail!("agent fs metrics has unsupported kind: {}", snapshot.kind);
    }
    if snapshot.schema_version != SCHEMA_VERSION {
        anyhow::bail!(
            "agent fs metrics has unsupported schema_version: {}",
            snapshot.schema_version
        );
    }
    normalize_run_id(&snapshot.run_id)?;
    Ok(snapshot)
}

pub fn write_agent_fs_metrics(
    workspace: impl AsRef<Path>,
    snapshot: &AgentFsMetricsSnapshot,
) -> anyhow::Result<PathBuf> {
    normalize_run_id(&snapshot.run_id)?;
    let path = agent_fs_metrics_path(workspace, &snapshot.run_id)?;
    write_json_atomic(&path, snapshot)?;
    Ok(path)
}

pub fn agent_fs_control_path(
    workspace: impl AsRef<Path>,
    run_id: impl AsRef<str>,
) -> anyhow::Result<PathBuf> {
    Ok(agent_fs_dir(workspace, FUSE_CONTROL_DIR)
        .join(format!("{}.json", normalize_run_id(run_id.as_ref())?)))
}

pub fn agent_fs_metrics_path(
    workspace: impl AsRef<Path>,
    run_id: impl AsRef<str>,
) -> anyhow::Result<PathBuf> {
    Ok(agent_fs_dir(workspace, FUSE_METRICS_DIR)
        .join(format!("{}.json", normalize_run_id(run_id.as_ref())?)))
}

pub fn normalize_agent_fs_op(op: impl AsRef<str>) -> anyhow::Result<String> {
    normalize_op(op.as_ref())
}

fn agent_fs_dir(workspace: impl AsRef<Path>, name: &str) -> PathBuf {
    workspace.as_ref().join(STORE_DIR).join(name)
}

fn validate_positive(value: Option<u64>, field: &str) -> anyhow::Result<()> {
    if value == Some(0) {
        anyhow::bail!("{field} must be greater than 0");
    }
    Ok(())
}

fn normalize_run_id(run_id: &str) -> anyhow::Result<String> {
    Ok(run_id
        .parse::<uuid::Uuid>()
        .with_context(|| format!("run_id must be a UUID: {run_id}"))?
        .to_string())
}

fn normalize_op(op: impl AsRef<str>) -> anyhow::Result<String> {
    let op = op.as_ref().trim().replace('_', "-").to_lowercase();
    let op = op.replace('-', "");
    if AGENT_FS_OPS.contains(&op.as_str()) {
        Ok(op)
    } else {
        anyhow::bail!("unsupported agent fs op: {}", op)
    }
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("metadata path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("metadata path file name must be UTF-8")?;
    let tmp = parent.join(format!(".{file_name}.{}.tmp", std::process::id()));
    let bytes = serde_json::to_vec_pretty(value)?;
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn control_profile_matches_operation_and_path() {
        let run_id = uuid::Uuid::new_v4().to_string();
        let profile = AgentFsControlProfile::from_knobs(
            &run_id,
            AgentFsControlKnobs {
                op: Some("write".to_string()),
                path_contains: Some("src/".to_string()),
                delay_ms: Some(10),
                ..Default::default()
            },
        )
        .unwrap();

        assert!(profile.matches("write", Some("src/lib.rs")));
        assert!(!profile.matches("read", Some("src/lib.rs")));
        assert!(!profile.matches("write", Some("README.md")));
    }

    #[test]
    fn control_profile_rejects_invalid_values() {
        let run_id = uuid::Uuid::new_v4().to_string();
        let error = AgentFsControlProfile::from_knobs(
            &run_id,
            AgentFsControlKnobs {
                max_iops: Some(0),
                ..Default::default()
            },
        )
        .unwrap_err();

        assert!(error.to_string().contains("max_iops"));
    }

    #[test]
    fn control_profile_round_trips_and_clears() {
        let dir = tempdir().unwrap();
        let run_id = uuid::Uuid::new_v4().to_string();
        let profile = AgentFsControlProfile::from_knobs(
            &run_id,
            AgentFsControlKnobs {
                delay_ms: Some(5),
                ..Default::default()
            },
        )
        .unwrap();

        let written = write_agent_fs_control_profile(dir.path(), &profile).unwrap();
        assert!(written.active);
        assert_eq!(
            read_agent_fs_control_profile(dir.path(), &run_id).unwrap(),
            Some(profile)
        );

        let cleared = clear_agent_fs_control_profile(dir.path(), &run_id).unwrap();
        assert!(!cleared.active);
        assert!(
            read_agent_fs_control_profile(dir.path(), &run_id)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn metrics_snapshot_round_trips() {
        let dir = tempdir().unwrap();
        let run_id = uuid::Uuid::new_v4().to_string();
        let mut snapshot = AgentFsMetricsSnapshot::empty(&run_id).unwrap();
        snapshot.total.ops = 2;
        snapshot.by_op.insert(
            "write".to_string(),
            AgentFsMetricBucket {
                ops: 1,
                ..Default::default()
            },
        );

        write_agent_fs_metrics(dir.path(), &snapshot).unwrap();

        assert_eq!(
            read_agent_fs_metrics(dir.path(), &run_id).unwrap(),
            snapshot
        );
    }
}
