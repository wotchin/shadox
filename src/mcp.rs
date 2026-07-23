use anyhow::{Context, bail};
use serde_json::{Value, json};
use shadox::{
    AgentFsControlKnobs, AgentFsControlProfile, Runner, SandboxProfile, SandboxSpec,
    SeccompProfile, WorkspaceStore, agent_fs_control_status, clear_agent_fs_control_profile,
    metadata::SCHEMA_VERSION, read_agent_fs_metrics, write_agent_fs_control_profile,
};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::sync::LazyLock;

fn read_only_annotations() -> Value {
    json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false
    })
}

fn mutating_annotations(destructive: bool, idempotent: bool, open_world: bool) -> Value {
    json!({
        "readOnlyHint": false,
        "destructiveHint": destructive,
        "idempotentHint": idempotent,
        "openWorldHint": open_world
    })
}

static TOOL_DEFINITIONS: LazyLock<Value> = LazyLock::new(|| {
    json!([
        {
            "name": "shadox.capabilities",
            "title": "Shadox Capabilities",
            "description": "Return the machine-readable shadox capability contract.",
            "annotations": read_only_annotations(),
            "inputSchema": empty_schema()
        },
        {
            "name": "shadox.agent_guide",
            "title": "Shadox Agent Guide",
            "description": "Return the embedded vendor-neutral shadox operating guide.",
            "annotations": read_only_annotations(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "format": {
                        "type": "string",
                        "enum": ["markdown", "json"],
                        "default": "markdown"
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "shadox.explain",
            "title": "Explain Shadox Policy",
            "description": "Return the effective shadox execution policy without running a command.",
            "annotations": read_only_annotations(),
            "inputSchema": run_like_schema(false)
        },
        {
            "name": "shadox.run",
            "title": "Run Command With Shadox",
            "description": "Run one command with shadox tracing, diagnostics, and optional versioned workspace recovery.",
            "annotations": mutating_annotations(true, false, true),
            "inputSchema": run_like_schema(true)
        },
        {
            "name": "shadox.fs_status",
            "title": "Workspace Status",
            "description": "Return versioned workspace status for a workspace.",
            "annotations": read_only_annotations(),
            "inputSchema": workspace_schema()
        },
        {
            "name": "shadox.fs_init",
            "title": "Initialize Workspace Store",
            "description": "Create or confirm the versioned workspace store and return its current head.",
            "annotations": mutating_annotations(false, true, false),
            "inputSchema": workspace_schema()
        },
        {
            "name": "shadox.fs_log",
            "title": "List Workspace Checkpoints",
            "description": "List checkpoint summaries for a versioned workspace.",
            "annotations": read_only_annotations(),
            "inputSchema": workspace_schema()
        },
        {
            "name": "shadox.fs_diff",
            "title": "Diff Workspace Checkpoints",
            "description": "Return the file-level diff between two workspace checkpoints.",
            "annotations": read_only_annotations(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string", "default": "." },
                    "from": { "type": "string" },
                    "to": { "type": "string" }
                },
                "required": ["from", "to"],
                "additionalProperties": false
            }
        },
        {
            "name": "shadox.fs_verify",
            "title": "Verify Workspace Store",
            "description": "Verify checkpoint and object integrity for a versioned workspace.",
            "annotations": read_only_annotations(),
            "inputSchema": workspace_schema()
        },
        {
            "name": "shadox.fs_repair",
            "title": "Repair Workspace Store",
            "description": "Repair recoverable versioned workspace metadata, journal, and object integrity issues.",
            "annotations": mutating_annotations(true, false, false),
            "inputSchema": workspace_schema()
        },
        {
            "name": "shadox.fs_gc",
            "title": "Garbage Collect Workspace Store",
            "description": "Remove unreferenced workspace objects from the versioned store.",
            "annotations": mutating_annotations(true, false, false),
            "inputSchema": workspace_schema()
        },
        {
            "name": "shadox.fs_prune",
            "title": "Prune Workspace Checkpoints",
            "description": "Retain the newest workspace checkpoints, rewrite retained parent links, and garbage collect unreferenced objects.",
            "annotations": mutating_annotations(true, false, false),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string", "default": "." },
                    "keep_last": { "type": "integer", "minimum": 1 }
                },
                "required": ["keep_last"],
                "additionalProperties": false
            }
        },
        {
            "name": "shadox.fs_journal",
            "title": "List Run Journal Events",
            "description": "List redo journal events for a shadox run.",
            "annotations": read_only_annotations(),
            "inputSchema": journal_schema()
        },
        {
            "name": "shadox.fs_op_journal",
            "title": "List Operation Journal Events",
            "description": "List write-level operation journal events for a shadox run.",
            "annotations": read_only_annotations(),
            "inputSchema": journal_schema()
        },
        {
            "name": "shadox.fs_checkpoint",
            "title": "Create Workspace Checkpoint",
            "description": "Create a versioned workspace checkpoint and make it the workspace head.",
            "annotations": mutating_annotations(false, false, false),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string", "default": "." },
                    "message": { "type": "string" },
                    "source_run_id": { "type": "string" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "shadox.fs_commit",
            "title": "Commit Workspace Checkpoint",
            "description": "Make an existing checkpoint the workspace head and compact its run journals when applicable.",
            "annotations": mutating_annotations(true, false, false),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string", "default": "." },
                    "checkpoint": { "type": "string" }
                },
                "required": ["checkpoint"],
                "additionalProperties": false
            }
        },
        {
            "name": "shadox.fs_rollback",
            "title": "Workspace Rollback",
            "description": "Rollback a workspace to a checkpoint.",
            "annotations": mutating_annotations(true, false, false),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string", "default": "." },
                    "checkpoint": { "type": "string" }
                },
                "required": ["checkpoint"],
                "additionalProperties": false
            }
        },
        {
            "name": "shadox.fs_materialize",
            "title": "Materialize Checkpoint",
            "description": "Materialize a checkpoint into a separate destination directory.",
            "annotations": mutating_annotations(true, false, false),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string", "default": "." },
                    "checkpoint": { "type": "string" },
                    "destination": { "type": "string" },
                    "force": { "type": "boolean", "default": false }
                },
                "required": ["checkpoint", "destination"],
                "additionalProperties": false
            }
        },
        {
            "name": "shadox.fs_replay",
            "title": "Replay Run Journal",
            "description": "Replay a run journal into a separate destination directory.",
            "annotations": mutating_annotations(true, false, false),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string", "default": "." },
                    "run_id": { "type": "string" },
                    "destination": { "type": "string" },
                    "until_seq": { "type": "integer", "minimum": 0 },
                    "until_ts": { "type": "integer", "minimum": 0 },
                    "force": { "type": "boolean", "default": false }
                },
                "required": ["run_id", "destination"],
                "additionalProperties": false
            }
        },
        {
            "name": "shadox.fs_op_replay",
            "title": "Replay Operation Journal",
            "description": "Replay a write-level operation journal into a separate destination directory.",
            "annotations": mutating_annotations(true, false, false),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string", "default": "." },
                    "run_id": { "type": "string" },
                    "destination": { "type": "string" },
                    "until_seq": { "type": "integer", "minimum": 0 },
                    "until_ts": { "type": "integer", "minimum": 0 },
                    "force": { "type": "boolean", "default": false }
                },
                "required": ["run_id", "destination"],
                "additionalProperties": false
            }
        },
        {
            "name": "shadox.fs_op_restore",
            "title": "Restore Operation Journal",
            "description": "Restore the live workspace by replaying a write-level operation journal prefix.",
            "annotations": mutating_annotations(true, false, false),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string", "default": "." },
                    "run_id": { "type": "string" },
                    "until_seq": { "type": "integer", "minimum": 0 },
                    "until_ts": { "type": "integer", "minimum": 0 }
                },
                "required": ["run_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "shadox.fs_fuse_metrics",
            "title": "Agent FS Metrics",
            "description": "Read live FUSE-backed agent filesystem I/O metrics for a run.",
            "annotations": read_only_annotations(),
            "inputSchema": journal_schema()
        },
        {
            "name": "shadox.fs_fuse_control",
            "title": "Agent FS Control",
            "description": "Set, inspect, or clear FUSE-backed agent filesystem control knobs for a run.",
            "annotations": mutating_annotations(false, false, false),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string", "default": "." },
                    "run_id": { "type": "string" },
                    "clear": { "type": "boolean", "default": false },
                    "op": { "type": "string" },
                    "path_contains": { "type": "string" },
                    "max_iops": { "type": "integer", "minimum": 1 },
                    "read_bytes_per_second": { "type": "integer", "minimum": 1 },
                    "write_bytes_per_second": { "type": "integer", "minimum": 1 },
                    "delay_ms": { "type": "integer", "minimum": 0 },
                    "error": { "type": "string" },
                    "error_errno": { "type": "integer", "minimum": 1 },
                    "freeze": { "type": "boolean", "default": false },
                    "freeze_timeout_ms": { "type": "integer", "minimum": 1 }
                },
                "required": ["run_id"],
                "additionalProperties": false
            }
        }
    ])
});

pub struct McpServerConfig<'a> {
    pub protocol_version: &'a str,
    pub server_version: &'a str,
    pub agent_guide_markdown: &'a str,
    pub agent_guide_source: &'a str,
    pub capabilities_json: &'a str,
    pub capabilities_source: &'a str,
}

pub fn run_stdio(config: McpServerConfig<'_>) -> anyhow::Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());

    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(&line) {
            Ok(message) => handle_message(&config, message),
            Err(err) => Some(error(
                Value::Null,
                -32700,
                "Parse error",
                Some(json!(err.to_string())),
            )),
        };
        if let Some(response) = response {
            serde_json::to_writer(&mut writer, &response)?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
    }
    Ok(())
}

fn handle_message(config: &McpServerConfig<'_>, message: Value) -> Option<Value> {
    let Some(object) = message.as_object() else {
        return Some(error(
            Value::Null,
            -32600,
            "Invalid Request",
            Some(json!("JSON-RPC message must be an object")),
        ));
    };
    let id = match request_id(object.get("id")) {
        Ok(id) => id,
        Err(err) => {
            return Some(error(
                Value::Null,
                -32600,
                "Invalid Request",
                Some(json!(err.to_string())),
            ));
        }
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(error(
            id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request",
            Some(json!("JSON-RPC version must be 2.0")),
        ));
    }
    let Some(method) = object.get("method") else {
        return Some(error(
            id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request",
            Some(json!("missing method")),
        ));
    };
    let Some(method) = method.as_str() else {
        return Some(error(
            id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request",
            Some(json!("method must be a string")),
        ));
    };

    match method {
        "initialize" => Some(match require_request_id(method, id) {
            Ok(id) => match validate_method_params(method, object.get("params")) {
                Ok(()) => success(id, initialize_result(config)),
                Err(err) => invalid_params(id, err),
            },
            Err(response) => response,
        }),
        "notifications/initialized" => id.map(|id| {
            error(
                id,
                -32600,
                "Invalid Request",
                Some(json!("notifications/initialized must not include id")),
            )
        }),
        "ping" => Some(match require_request_id(method, id) {
            Ok(id) => match validate_method_params(method, object.get("params")) {
                Ok(()) => success(id, json!({})),
                Err(err) => invalid_params(id, err),
            },
            Err(response) => response,
        }),
        "tools/list" => Some(match require_request_id(method, id) {
            Ok(id) => match validate_method_params(method, object.get("params")) {
                Ok(()) => success(id, json!({ "tools": tool_definitions() })),
                Err(err) => invalid_params(id, err),
            },
            Err(response) => response,
        }),
        "tools/call" => Some(match require_request_id(method, id) {
            Ok(id) => match call_tool(config, object.get("params")) {
                Ok(result) => success(id, result),
                Err(err) => {
                    let message = err.to_string();
                    success(
                        id,
                        tool_error_result(
                            tool_name_from_call_params(object.get("params")),
                            &message,
                        ),
                    )
                }
            },
            Err(response) => response,
        }),
        _ => id.map(|id| error(id, -32601, "Method not found", Some(json!(method)))),
    }
}

fn require_request_id(method: &str, id: Option<Value>) -> Result<Value, Value> {
    id.ok_or_else(|| {
        error(
            Value::Null,
            -32600,
            "Invalid Request",
            Some(json!(format!("{method} requires id"))),
        )
    })
}

fn validate_method_params(method: &str, params: Option<&Value>) -> anyhow::Result<()> {
    if let Some(params) = params
        && !params.is_null()
        && !params.is_object()
    {
        bail!("{method} params must be an object");
    }
    Ok(())
}

fn invalid_params(id: Value, err: anyhow::Error) -> Value {
    error(id, -32602, "Invalid params", Some(json!(err.to_string())))
}

fn tool_name_from_call_params(params: Option<&Value>) -> Option<&str> {
    params
        .and_then(Value::as_object)
        .and_then(|params| params.get("name"))
        .and_then(Value::as_str)
}

fn request_id(value: Option<&Value>) -> anyhow::Result<Option<Value>> {
    match value {
        Some(value @ (Value::Null | Value::String(_))) => Ok(Some(value.clone())),
        Some(value @ Value::Number(number)) => {
            if number.is_i64() || number.is_u64() {
                Ok(Some(value.clone()))
            } else {
                bail!("id number must be an integer");
            }
        }
        Some(_) => bail!("id must be a string, number, or null"),
        None => Ok(None),
    }
}

fn initialize_result(config: &McpServerConfig<'_>) -> Value {
    json!({
        "protocolVersion": config.protocol_version,
        "capabilities": {
            "tools": { "listChanged": false }
        },
        "serverInfo": {
            "name": "shadox",
            "title": "shadox",
            "version": config.server_version,
            "description": "Agent runtime control plane for observable, reversible command execution"
        },
        "instructions": "Call shadox.agent_guide for the operating guide, then use tools/list to discover shadox tools. Mutating commands should use shadox.run with rollback_on_failure when appropriate."
    })
}

fn tool_definitions() -> &'static Value {
    &TOOL_DEFINITIONS
}

fn agent_guide_value(config: &McpServerConfig<'_>) -> Value {
    json!({
        "schema_version": SCHEMA_VERSION,
        "kind": "shadox.agent_guide",
        "source": config.agent_guide_source,
        "format": "markdown",
        "content": config.agent_guide_markdown,
    })
}

fn call_tool(config: &McpServerConfig<'_>, params: Option<&Value>) -> anyhow::Result<Value> {
    let params = params.context("missing tools/call params")?;
    validate_tool_call_params(params)?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .expect("validated tools/call name");
    let empty_arguments = json!({});
    let arguments = match params.get("arguments") {
        Some(Value::Null) | None => &empty_arguments,
        Some(arguments) => arguments,
    };
    validate_tool_arguments(name, arguments)?;

    match name {
        "shadox.capabilities" => {
            let value: Value =
                serde_json::from_str(config.capabilities_json).with_context(|| {
                    format!(
                        "invalid embedded capabilities {}",
                        config.capabilities_source
                    )
                })?;
            Ok(tool_json_result(&value))
        }
        "shadox.agent_guide" => {
            let format = optional_str(arguments, "format").unwrap_or("markdown");
            let value = agent_guide_value(config);
            match format {
                "markdown" => Ok(tool_text_result_with_structured_content(
                    config.agent_guide_markdown,
                    &value,
                    false,
                )),
                "json" => Ok(tool_json_result(&value)),
                other => bail!("unsupported agent guide format: {other}"),
            }
        }
        "shadox.explain" => {
            let spec = spec_from_arguments(arguments, false)?;
            Ok(tool_json_result(&Runner::explain(&spec)))
        }
        "shadox.run" => {
            let spec = spec_from_arguments(arguments, true)?;
            let report = Runner::run(spec)?;
            Ok(tool_json_result(&serde_json::to_value(report)?))
        }
        "shadox.fs_status" => {
            let store = WorkspaceStore::open_read_only(workspace_arg(arguments))?;
            Ok(tool_json_result(&serde_json::to_value(store.status()?)?))
        }
        "shadox.fs_init" => {
            let store = WorkspaceStore::open(workspace_arg(arguments))?;
            Ok(tool_json_result(&serde_json::to_value(
                store.init_report()?,
            )?))
        }
        "shadox.fs_log" => {
            let store = WorkspaceStore::open_read_only(workspace_arg(arguments))?;
            Ok(tool_json_result(&serde_json::to_value(
                store.list_checkpoints()?,
            )?))
        }
        "shadox.fs_diff" => {
            let from = required_str(arguments, "from")?;
            let to = required_str(arguments, "to")?;
            let store = WorkspaceStore::open_read_only(workspace_arg(arguments))?;
            Ok(tool_json_result(&serde_json::to_value(
                store.diff_checkpoints(from, to)?,
            )?))
        }
        "shadox.fs_verify" => {
            let store = WorkspaceStore::open_read_only(workspace_arg(arguments))?;
            Ok(tool_json_result(&serde_json::to_value(store.verify()?)?))
        }
        "shadox.fs_repair" => {
            let store = WorkspaceStore::open(workspace_arg(arguments))?;
            Ok(tool_json_result(&serde_json::to_value(store.repair()?)?))
        }
        "shadox.fs_gc" => {
            let store = WorkspaceStore::open(workspace_arg(arguments))?;
            Ok(tool_json_result(&serde_json::to_value(store.gc()?)?))
        }
        "shadox.fs_prune" => {
            let keep_last = required_usize(arguments, "keep_last")?;
            let store = WorkspaceStore::open(workspace_arg(arguments))?;
            Ok(tool_json_result(&serde_json::to_value(
                store.prune_checkpoints(keep_last)?,
            )?))
        }
        "shadox.fs_journal" => {
            let run_id = required_str(arguments, "run_id")?;
            let store = WorkspaceStore::open_read_only(workspace_arg(arguments))?;
            Ok(tool_json_result(&serde_json::to_value(
                store.list_journal(run_id)?,
            )?))
        }
        "shadox.fs_op_journal" => {
            let run_id = required_str(arguments, "run_id")?;
            let store = WorkspaceStore::open_read_only(workspace_arg(arguments))?;
            Ok(tool_json_result(&serde_json::to_value(
                store.list_operation_journal(run_id)?,
            )?))
        }
        "shadox.fs_checkpoint" => {
            let source_run_id = optional_uuid(arguments, "source_run_id")?;
            let store = WorkspaceStore::open(workspace_arg(arguments))?;
            let report = store.create_checkpoint_with_commit_report(
                optional_str(arguments, "message").map(str::to_string),
                source_run_id,
            )?;
            Ok(tool_json_result(&serde_json::to_value(report.summary())?))
        }
        "shadox.fs_commit" => {
            let checkpoint = required_str(arguments, "checkpoint")?;
            let store = WorkspaceStore::open(workspace_arg(arguments))?;
            Ok(tool_json_result(&serde_json::to_value(
                store.commit_with_report(checkpoint)?,
            )?))
        }
        "shadox.fs_rollback" => {
            let checkpoint = required_str(arguments, "checkpoint")?;
            let store = WorkspaceStore::open(workspace_arg(arguments))?;
            Ok(tool_json_result(&serde_json::to_value(
                store.rollback(checkpoint)?,
            )?))
        }
        "shadox.fs_materialize" => {
            let checkpoint = required_str(arguments, "checkpoint")?;
            let destination = required_path(arguments, "destination")?;
            let force = optional_bool(arguments, "force").unwrap_or(false);
            let store = WorkspaceStore::open_read_only(workspace_arg(arguments))?;
            Ok(tool_json_result(&serde_json::to_value(
                store.materialize(checkpoint, destination, force)?,
            )?))
        }
        "shadox.fs_replay" => {
            let run_id = required_str(arguments, "run_id")?;
            let destination = required_path(arguments, "destination")?;
            let until_seq = optional_usize(arguments, "until_seq")?;
            let until_ts = optional_u64(arguments, "until_ts").map(u128::from);
            let force = optional_bool(arguments, "force").unwrap_or(false);
            let store = WorkspaceStore::open_read_only(workspace_arg(arguments))?;
            Ok(tool_json_result(&serde_json::to_value(
                store.replay_journal(run_id, until_seq, until_ts, destination, force)?,
            )?))
        }
        "shadox.fs_op_replay" => {
            let run_id = required_str(arguments, "run_id")?;
            let destination = required_path(arguments, "destination")?;
            let until_seq = optional_usize(arguments, "until_seq")?;
            let until_ts = optional_u64(arguments, "until_ts").map(u128::from);
            let force = optional_bool(arguments, "force").unwrap_or(false);
            let store = WorkspaceStore::open_read_only(workspace_arg(arguments))?;
            Ok(tool_json_result(&serde_json::to_value(
                store.replay_operation_journal(run_id, until_seq, until_ts, destination, force)?,
            )?))
        }
        "shadox.fs_op_restore" => {
            let run_id = required_str(arguments, "run_id")?;
            let until_seq = optional_usize(arguments, "until_seq")?;
            let until_ts = optional_u64(arguments, "until_ts").map(u128::from);
            let store = WorkspaceStore::open(workspace_arg(arguments))?;
            Ok(tool_json_result(&serde_json::to_value(
                store.restore_operation_journal(run_id, until_seq, until_ts)?,
            )?))
        }
        "shadox.fs_fuse_metrics" => {
            let run_id = required_str(arguments, "run_id")?;
            Ok(tool_json_result(&serde_json::to_value(
                read_agent_fs_metrics(workspace_arg(arguments), run_id)?,
            )?))
        }
        "shadox.fs_fuse_control" => Ok(tool_json_result(&serde_json::to_value(
            run_fs_fuse_control_tool(arguments)?,
        )?)),
        other => bail!("unknown tool: {other}"),
    }
}

fn run_fs_fuse_control_tool(arguments: &Value) -> anyhow::Result<shadox::AgentFsControlReport> {
    let run_id = required_str(arguments, "run_id")?;
    let workspace = workspace_arg(arguments);
    if optional_bool(arguments, "clear").unwrap_or(false) {
        return clear_agent_fs_control_profile(workspace, run_id);
    }
    let error_errno = parse_agent_fs_errno(
        optional_str(arguments, "error"),
        optional_i32(arguments, "error_errno")?,
    )?;
    let knobs = AgentFsControlKnobs {
        op: optional_str(arguments, "op").map(str::to_string),
        path_contains: optional_str(arguments, "path_contains").map(str::to_string),
        max_iops: optional_u64(arguments, "max_iops"),
        read_bytes_per_second: optional_u64(arguments, "read_bytes_per_second"),
        write_bytes_per_second: optional_u64(arguments, "write_bytes_per_second"),
        delay_ms: optional_u64(arguments, "delay_ms"),
        error_errno,
        freeze: optional_bool(arguments, "freeze").unwrap_or(false),
        freeze_timeout_ms: optional_u64(arguments, "freeze_timeout_ms"),
    };
    if !knobs.has_effect() {
        return agent_fs_control_status(workspace, run_id);
    }
    let profile = AgentFsControlProfile::from_knobs(run_id, knobs)?;
    write_agent_fs_control_profile(workspace, &profile)
}

fn validate_tool_call_params(params: &Value) -> anyhow::Result<()> {
    let object = params
        .as_object()
        .context("tools/call params must be an object")?;
    for key in object.keys() {
        if !matches!(key.as_str(), "name" | "arguments" | "_meta") {
            bail!("tools/call does not accept param: {key}");
        }
    }
    let Some(name) = object.get("name") else {
        bail!("tools/call missing required param: name");
    };
    if !name.is_string() {
        bail!("tools/call.name must be a string");
    }
    Ok(())
}

fn validate_tool_arguments(name: &str, arguments: &Value) -> anyhow::Result<()> {
    let tools = tool_definitions();
    let tool = tools
        .as_array()
        .and_then(|tools| {
            tools
                .iter()
                .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
        })
        .with_context(|| format!("unknown tool: {name}"))?;
    let schema = tool
        .get("inputSchema")
        .with_context(|| format!("missing input schema for {name}"))?;
    validate_arguments_schema(name, schema, arguments)
}

fn validate_arguments_schema(name: &str, schema: &Value, arguments: &Value) -> anyhow::Result<()> {
    let object = arguments
        .as_object()
        .with_context(|| format!("{name} arguments must be an object"))?;
    let properties = schema.get("properties").and_then(Value::as_object);

    if schema.get("additionalProperties").and_then(Value::as_bool) == Some(false) {
        for key in object.keys() {
            if !properties.is_some_and(|properties| properties.contains_key(key)) {
                bail!("{name} does not accept argument: {key}");
            }
        }
    }

    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for key in required.iter().filter_map(Value::as_str) {
            if !object.contains_key(key) {
                bail!("{name} missing required argument: {key}");
            }
        }
    }

    if let Some(properties) = properties {
        for (key, value) in object {
            if let Some(property_schema) = properties.get(key) {
                validate_argument_value(name, key, property_schema, value)?;
            }
        }
    }

    Ok(())
}

fn validate_argument_value(
    tool_name: &str,
    key: &str,
    schema: &Value,
    value: &Value,
) -> anyhow::Result<()> {
    match schema.get("type").and_then(Value::as_str) {
        Some("string") => {
            if !value.is_string() {
                bail!("{tool_name}.{key} must be a string");
            }
            if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
                let value = value.as_str().unwrap_or_default();
                if !allowed
                    .iter()
                    .any(|allowed| allowed.as_str() == Some(value))
                {
                    bail!("{tool_name}.{key} has unsupported value: {value}");
                }
            }
        }
        Some("boolean") => {
            if !value.is_boolean() {
                bail!("{tool_name}.{key} must be a boolean");
            }
        }
        Some("integer") => {
            if !value.is_i64() && !value.is_u64() {
                bail!("{tool_name}.{key} must be an integer");
            }
            if let Some(minimum) = schema.get("minimum").and_then(Value::as_i64)
                && integer_is_below_minimum(value, minimum)
            {
                bail!("{tool_name}.{key} must be an integer >= {minimum}");
            }
        }
        Some("array") => {
            let Some(items) = value.as_array() else {
                bail!("{tool_name}.{key} must be an array");
            };
            if let Some(min_items) = schema.get("minItems").and_then(Value::as_u64)
                && items.len() < min_items as usize
            {
                bail!("{tool_name}.{key} must contain at least {min_items} item(s)");
            }
            if schema
                .get("items")
                .and_then(|items| items.get("type"))
                .and_then(Value::as_str)
                == Some("string")
                && items.iter().any(|item| !item.is_string())
            {
                bail!("{tool_name}.{key} must contain only strings");
            }
        }
        Some(other) => bail!("{tool_name}.{key} has unsupported schema type: {other}"),
        None => {}
    }
    Ok(())
}

fn integer_is_below_minimum(value: &Value, minimum: i64) -> bool {
    value.as_i64().is_some_and(|value| value < minimum)
}

fn spec_from_arguments(arguments: &Value, require_command: bool) -> anyhow::Result<SandboxSpec> {
    let mut spec = if let Some(config) = optional_str(arguments, "config") {
        SandboxSpec::from_toml_file(config)
            .with_context(|| format!("failed to read config {config}"))?
    } else {
        SandboxSpec::default()
    };

    if let Some(profile) = optional_str(arguments, "profile") {
        spec.profile = profile
            .parse::<SandboxProfile>()
            .map_err(|err| anyhow::anyhow!(err))?;
    }
    if let Some(timeout_ms) = optional_u64(arguments, "timeout_ms") {
        spec.limits.timeout_ms = Some(timeout_ms);
    }
    if let Some(allow_degraded) = optional_bool(arguments, "allow_degraded") {
        spec.security.allow_degraded = allow_degraded;
    }
    if optional_bool(arguments, "no_landlock").unwrap_or(false) {
        spec.security.landlock = false;
    }
    if let Some(seccomp_profile) = optional_str(arguments, "seccomp_profile") {
        spec.security.seccomp_profile = seccomp_profile
            .parse::<SeccompProfile>()
            .map_err(|err| anyhow::anyhow!(err))?;
    }
    spec.fs
        .read
        .extend(optional_path_array(arguments, "allow_read")?);
    spec.fs
        .write
        .extend(optional_path_array(arguments, "allow_write")?);

    if let Some(trace) = optional_str(arguments, "trace") {
        spec.observe.trace = Some(trace.to_string());
    }
    if let Some(summary) = optional_str(arguments, "summary") {
        spec.observe.summary = Some(PathBuf::from(summary));
    }
    if let Some(max_trace_output_bytes) = optional_u64(arguments, "max_trace_output_bytes") {
        spec.observe.max_trace_output_bytes = Some(max_trace_output_bytes);
    }
    if optional_bool(arguments, "trace_syscalls").unwrap_or(false) {
        spec.observe.trace_syscalls = true;
    }
    if let Some(observe_script) = optional_str(arguments, "observe_script") {
        spec.observe.rhai_script = Some(PathBuf::from(observe_script));
    }

    if let Some(workspace) = optional_str(arguments, "versioned_workspace") {
        spec.versioned_workspace.workspace = Some(PathBuf::from(workspace));
    }
    if let Some(rollback_on_failure) = optional_bool(arguments, "rollback_on_failure") {
        spec.versioned_workspace.rollback_on_failure = rollback_on_failure;
    }
    if let Some(commit_on_success) = optional_bool(arguments, "commit_on_success") {
        spec.versioned_workspace.commit_on_success = commit_on_success;
    }
    if optional_bool(arguments, "fuse").unwrap_or(false) {
        spec.versioned_workspace.fuse_enabled = true;
    }

    if let Some(command) = optional_str_array(arguments, "command")? {
        let mut command = command.into_iter();
        spec.process.cmd = command.next().map(PathBuf::from);
        spec.process.args = command.collect();
    } else if require_command {
        bail!("missing command");
    }

    if require_command || spec.process.cmd.is_some() {
        spec.command_line()?;
    }
    Ok(spec)
}

fn run_like_schema(require_command: bool) -> Value {
    let mut schema = json!({
        "type": "object",
        "properties": {
            "command": {
                "type": "array",
                "items": { "type": "string" },
                "minItems": 1
            },
            "config": { "type": "string" },
            "profile": {
                "type": "string",
                "enum": [
                    "agent-default",
                    "agent",
                    "default",
                    "read-only",
                    "readonly",
                    "workspace-write",
                    "workspace",
                    "permissive-observe",
                    "observe",
                    "permissive"
                ]
            },
            "timeout_ms": { "type": "integer", "minimum": 0 },
            "allow_read": { "type": "array", "items": { "type": "string" } },
            "allow_write": { "type": "array", "items": { "type": "string" } },
            "allow_degraded": { "type": "boolean" },
            "no_landlock": { "type": "boolean" },
            "seccomp_profile": { "type": "string", "enum": ["off", "none", "basic"] },
            "trace": { "type": "string" },
            "summary": { "type": "string" },
            "observe_script": { "type": "string" },
            "trace_syscalls": { "type": "boolean" },
            "max_trace_output_bytes": { "type": "integer", "minimum": 0 },
            "versioned_workspace": { "type": "string" },
            "rollback_on_failure": { "type": "boolean" },
            "commit_on_success": { "type": "boolean" },
            "fuse": { "type": "boolean" }
        },
        "additionalProperties": false
    });
    if require_command {
        schema["required"] = json!(["command"]);
    }
    schema
}

fn empty_schema() -> Value {
    json!({ "type": "object", "additionalProperties": false })
}

fn workspace_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "workspace": { "type": "string", "default": "." }
        },
        "additionalProperties": false
    })
}

fn journal_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "workspace": { "type": "string", "default": "." },
            "run_id": { "type": "string" }
        },
        "required": ["run_id"],
        "additionalProperties": false
    })
}

fn success(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error(id: Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut err = json!({ "code": code, "message": message });
    if let Some(data) = data {
        err["data"] = data;
    }
    json!({ "jsonrpc": "2.0", "id": id, "error": err })
}

fn tool_text_result_with_structured_content(
    text: &str,
    structured_content: &Value,
    is_error: bool,
) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": structured_content,
        "isError": is_error
    })
}

fn tool_error_result(tool: Option<&str>, message: &str) -> Value {
    let mut result = json!({
        "content": [{ "type": "text", "text": message }],
        "structuredContent": {
            "schema_version": SCHEMA_VERSION,
            "kind": "shadox.tool_error",
            "code": tool_error_code(message),
            "message": message
        },
        "isError": true
    });
    if let Some(tool) = tool {
        result["structuredContent"]["tool"] = json!(tool);
    }
    result
}

fn tool_error_code(message: &str) -> &'static str {
    if message.starts_with("unknown tool:") {
        "unknown_tool"
    } else if message.starts_with("workspace is already locked") {
        "workspace_locked"
    } else if message.starts_with("workspace metadata ") {
        "workspace_metadata_error"
    } else if message.starts_with("missing tools/call params")
        || message.starts_with("tools/call ")
        || message.starts_with("missing command")
        || message.contains(" arguments must be an object")
        || message.contains(" does not accept argument: ")
        || message.contains(" missing required argument: ")
        || message.contains(" has unsupported value: ")
        || message.contains(" must be ")
        || message.contains(" must not ")
        || message.contains(" must contain ")
        || message.contains(" is too large")
        || message.starts_with("destination is not empty")
        || message.starts_with("destination exists and is not a directory")
    {
        "invalid_arguments"
    } else {
        "execution_error"
    }
}

fn tool_json_result(value: &Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string()) }],
        "structuredContent": value,
        "isError": false
    })
}

fn workspace_arg(arguments: &Value) -> PathBuf {
    PathBuf::from(optional_str(arguments, "workspace").unwrap_or("."))
}

fn required_path(arguments: &Value, key: &str) -> anyhow::Result<PathBuf> {
    Ok(PathBuf::from(required_str(arguments, key)?))
}

fn required_str<'a>(arguments: &'a Value, key: &str) -> anyhow::Result<&'a str> {
    optional_str(arguments, key).with_context(|| format!("missing {key}"))
}

fn required_usize(arguments: &Value, key: &str) -> anyhow::Result<usize> {
    optional_usize(arguments, key)?.with_context(|| format!("missing {key}"))
}

fn optional_str<'a>(arguments: &'a Value, key: &str) -> Option<&'a str> {
    arguments.get(key).and_then(Value::as_str)
}

fn optional_bool(arguments: &Value, key: &str) -> Option<bool> {
    arguments.get(key).and_then(Value::as_bool)
}

fn optional_u64(arguments: &Value, key: &str) -> Option<u64> {
    arguments.get(key).and_then(Value::as_u64)
}

fn optional_i32(arguments: &Value, key: &str) -> anyhow::Result<Option<i32>> {
    arguments
        .get(key)
        .and_then(Value::as_i64)
        .map(|value| i32::try_from(value).with_context(|| format!("{key} is too large")))
        .transpose()
}

fn optional_usize(arguments: &Value, key: &str) -> anyhow::Result<Option<usize>> {
    optional_u64(arguments, key)
        .map(|value| usize::try_from(value).with_context(|| format!("{key} is too large")))
        .transpose()
}

fn optional_uuid(arguments: &Value, key: &str) -> anyhow::Result<Option<uuid::Uuid>> {
    optional_str(arguments, key)
        .map(str::parse)
        .transpose()
        .with_context(|| format!("{key} must be a UUID"))
}

fn optional_path_array(arguments: &Value, key: &str) -> anyhow::Result<Vec<PathBuf>> {
    Ok(optional_str_array(arguments, key)?
        .unwrap_or_default()
        .into_iter()
        .map(PathBuf::from)
        .collect())
}

fn parse_agent_fs_errno(named: Option<&str>, explicit: Option<i32>) -> anyhow::Result<Option<i32>> {
    match (named, explicit) {
        (None, None) => Ok(None),
        (None, Some(errno)) => Ok(Some(errno)),
        (Some(_), Some(_)) => Err(anyhow::anyhow!("use either error or error_errno, not both")),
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

fn optional_str_array(arguments: &Value, key: &str) -> anyhow::Result<Option<Vec<String>>> {
    let Some(value) = arguments.get(key) else {
        return Ok(None);
    };
    let array = value
        .as_array()
        .with_context(|| format!("{key} must be an array of strings"))?;
    let mut strings = Vec::with_capacity(array.len());
    for item in array {
        strings.push(
            item.as_str()
                .with_context(|| format!("{key} must contain only strings"))?
                .to_string(),
        );
    }
    Ok(Some(strings))
}
