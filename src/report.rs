use crate::trace::Finding;
use crate::versioned_fs::{WorkspaceChange, WorkspaceRollbackReport};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    Success,
    Timeout,
    SeccompDenied,
    LandlockDenied,
    OomLike,
    Signal,
    /// A compiler or build error signature (e.g. rustc `error[E0xxx]`, tsc
    /// `error TSxxxx`, Python `SyntaxError`). Heuristic; Medium confidence.
    CompileError,
    /// A test-runner failure summary (e.g. cargo `test result: FAILED`,
    /// pytest `FAILED ...`, go `--- FAIL:`, jest `FAIL  `). Heuristic.
    TestFailure,
    /// A runtime panic signature (e.g. Rust `panicked at`, Go `panic:`) that is
    /// not part of a test-runner failure. Heuristic.
    Panic,
    ExitNonZero,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    High,
    Medium,
    Low,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FailureClassification {
    pub kind: FailureKind,
    pub confidence: Confidence,
    pub reason: String,
    #[serde(default)]
    pub evidence: Vec<String>,
}

impl FailureClassification {
    pub fn success() -> Self {
        Self {
            kind: FailureKind::Success,
            confidence: Confidence::High,
            reason: "process exited successfully".to_string(),
            evidence: Vec::new(),
        }
    }
}

/// Heuristic, output-based classification for non-zero exits that lack direct
/// kernel evidence (timeout / seccomp / landlock / oom / signal). Detects
/// high-precision signatures for compiler errors, test-runner failures, and
/// runtime panics in the stdout/stderr tails. Returns `None` when no strong
/// marker matches, leaving the caller to fall back to `ExitNonZero`.
///
/// Precedence is compile error, then test failure, then panic: an assertion
/// panic inside a test run is reported as a `TestFailure` (the higher-level
/// signal) rather than `Panic`. Every match is returned at `Medium`
/// confidence because it is inferred from output text, not kernel evidence.
pub fn classify_output_failure(stdout: &str, stderr: &str) -> Option<FailureClassification> {
    // Prepend a newline so patterns can anchor to line starts with "\n".
    let haystack = format!("\n{stdout}\n{stderr}").to_lowercase();

    // Compiler / build errors carry typed diagnostics.
    if haystack.contains("error[e")
        || haystack.contains("error ts")
        || haystack.contains("syntaxerror")
        || haystack.contains("indentationerror")
    {
        return Some(FailureClassification {
            kind: FailureKind::CompileError,
            confidence: Confidence::Medium,
            reason: "output contains a compiler or build error signature".to_string(),
            evidence: vec!["output_marker=compile_error".to_string()],
        });
    }

    // Test-runner summaries. Checked before panic so a panicking test is
    // reported as a test failure.
    if haystack.contains("test result: failed")
        || haystack.contains("--- fail:")
        || haystack.contains("\nfail\t")
        || haystack.contains("\nfailed ")
        || haystack.contains("\nfail  ")
    {
        return Some(FailureClassification {
            kind: FailureKind::TestFailure,
            confidence: Confidence::Medium,
            reason: "output contains a test-runner failure signature".to_string(),
            evidence: vec!["output_marker=test_failure".to_string()],
        });
    }

    // Runtime panics with toolchain-specific signatures.
    if haystack.contains("panicked at") || haystack.contains("\npanic:") {
        return Some(FailureClassification {
            kind: FailureKind::Panic,
            confidence: Confidence::Medium,
            reason: "output contains a runtime panic signature".to_string(),
            evidence: vec!["output_marker=panic".to_string()],
        });
    }

    None
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OutputReport {
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub stdout_tail: String,
    pub stderr_tail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CgroupStats {
    pub path: Option<PathBuf>,
    /// Scope of the cgroup these stats were read from. v1 never creates or
    /// mutates cgroups, so this is always "ambient": the absolute fields below
    /// reflect the *ambient* cgroup the process ran in (shared with the rest of
    /// the host/container), NOT usage isolated to this run. For true per-process
    /// resource data use `resources.max_rss_kb` / `user_cpu_ms` / `system_cpu_ms`;
    /// `memory_events_delta` (e.g. `oom_kill`) is the meaningful cgroup signal.
    #[serde(default)]
    pub scope: String,
    pub cpu_usage_usec: Option<u64>,
    pub cpu_user_usec: Option<u64>,
    pub cpu_system_usec: Option<u64>,
    pub memory_current_bytes: Option<u64>,
    pub memory_peak_bytes: Option<u64>,
    #[serde(default)]
    pub memory_events: BTreeMap<String, u64>,
    #[serde(default)]
    pub memory_events_delta: BTreeMap<String, i64>,
    pub pids_current: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ResourceUsage {
    pub user_cpu_ms: Option<u64>,
    pub system_cpu_ms: Option<u64>,
    pub max_rss_kb: Option<i64>,
    pub read_bytes: Option<u64>,
    pub write_bytes: Option<u64>,
    pub cgroup: Option<CgroupStats>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiagnosticHint {
    pub code: String,
    pub severity: String,
    pub message: String,
    pub action: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VersionedFsReport {
    pub enabled: bool,
    pub workspace: PathBuf,
    pub checkpoint_before: String,
    pub checkpoint_after: String,
    pub journal_path: PathBuf,
    pub changed_files: usize,
    #[serde(default)]
    pub changes: Vec<WorkspaceChange>,
    pub committed: bool,
    pub rolled_back: bool,
    pub rollback: Option<WorkspaceRollbackReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunReport {
    pub schema_version: u32,
    pub shadox_version: String,
    pub profile: String,
    pub profile_version: u32,
    pub run_id: Uuid,
    pub command: Vec<String>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u128,
    pub trace_path: String,
    pub summary_path: PathBuf,
    pub resources: ResourceUsage,
    pub output: OutputReport,
    pub failure: FailureClassification,
    #[serde(default)]
    pub denials: Vec<String>,
    #[serde(default)]
    pub findings: Vec<Finding>,
    #[serde(default)]
    pub hints: Vec<DiagnosticHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fs: Option<VersionedFsReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvReport {
    pub platform: String,
    pub supported: bool,
    pub details: BTreeMap<String, serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind_of(stdout: &str, stderr: &str) -> Option<FailureKind> {
        classify_output_failure(stdout, stderr).map(|c| c.kind)
    }

    #[test]
    fn classifies_rustc_compile_error() {
        let stderr = "error[E0308]: mismatched types\n --> src/lib.rs:2:3\n  |\n2 |   let x: i32 = \"\";\n  |                ^^";
        assert_eq!(kind_of("", stderr), Some(FailureKind::CompileError));
    }

    #[test]
    fn classifies_typescript_compile_error() {
        assert_eq!(
            kind_of(
                "",
                "src/index.ts(1,1): error TS2322: Type 'string' is not assignable to type 'number'."
            ),
            Some(FailureKind::CompileError)
        );
    }

    #[test]
    fn classifies_python_syntax_error() {
        assert_eq!(
            kind_of(
                "",
                "  File \"m.py\", line 1\n    def (\n       ^\nSyntaxError: invalid syntax"
            ),
            Some(FailureKind::CompileError)
        );
    }

    #[test]
    fn classifies_cargo_test_failure() {
        let stderr = "test result: FAILED. 1 passed; 1 failed; 0 ignored";
        assert_eq!(kind_of("", stderr), Some(FailureKind::TestFailure));
    }

    #[test]
    fn classifies_pytest_failure() {
        let stdout = "=== short test summary info ===\nFAILED tests/test_x.py::test_y - assert 0";
        assert_eq!(kind_of(stdout, ""), Some(FailureKind::TestFailure));
    }

    #[test]
    fn classifies_go_test_failure() {
        assert_eq!(
            kind_of(
                "",
                "--- FAIL: TestThing (0.00s)\n    thing_test.go:10: oops\nFAIL\texample/pkg\t0.01s"
            ),
            Some(FailureKind::TestFailure)
        );
    }

    #[test]
    fn classifies_jest_failure() {
        assert_eq!(
            kind_of("", "FAIL  src/app.test.js\n  ✕ renders (5 ms)"),
            Some(FailureKind::TestFailure)
        );
    }

    #[test]
    fn classifies_rust_panic_outside_tests() {
        assert_eq!(
            kind_of(
                "",
                "thread 'main' panicked at src/main.rs:4:5:\nassertion `left == right` failed"
            ),
            Some(FailureKind::Panic)
        );
    }

    #[test]
    fn classifies_go_panic_outside_tests() {
        assert_eq!(
            kind_of("", "panic: runtime error: index out of range [1]"),
            Some(FailureKind::Panic)
        );
    }

    #[test]
    fn panicking_test_is_a_test_failure_not_panic() {
        // An assertion failure inside a Rust test run still surfaces the cargo
        // test summary; the higher-level signal (test failure) should win.
        let stderr = "thread 'tests::t' panicked at src/lib.rs:3:5\ntest result: FAILED. 0 passed; 1 failed;";
        assert_eq!(kind_of("", stderr), Some(FailureKind::TestFailure));
    }

    #[test]
    fn compile_error_beats_test_failure_when_both_present() {
        // A test build that fails to compile shows an error[E...] and never
        // reaches the test summary.
        let stderr = "error[E0425]: cannot find value `x`\nerror: could not compile";
        assert_eq!(kind_of("", stderr), Some(FailureKind::CompileError));
    }

    #[test]
    fn no_marker_falls_back_to_none() {
        assert_eq!(kind_of("hello world\n", "exit code 1\n"), None);
    }

    #[test]
    fn output_classifier_is_medium_confidence() {
        let c = classify_output_failure("", "test result: FAILED.").unwrap();
        assert_eq!(c.confidence, Confidence::Medium);
    }
}
