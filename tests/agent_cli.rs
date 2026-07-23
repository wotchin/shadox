use serde_json::Value;
use sha2::{Digest, Sha256};
use shadox::{WorkspaceOperationRecorder, WorkspaceStore};
use std::collections::BTreeSet;
use std::io::{BufReader, Write};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tempfile::tempdir;
use uuid::Uuid;

mod support;

use support::mcp::{
    assert_mcp_tool_error, call_mcp_tool, call_mcp_tool_params, close_mcp, initialize_mcp,
    read_json_line, spawn_mcp, write_json_line,
};

#[test]
fn agent_guide_prints_embedded_markdown_from_any_cwd() {
    let dir = tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .current_dir(dir.path())
        .args(["agent-guide"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("# Agent Contract"));
    assert!(stdout.contains("shadox agent-guide --format markdown"));
    assert!(stdout.contains("shadox run"));
}

#[test]
fn agent_guide_json_wraps_the_markdown_source() {
    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args(["agent-guide", "--format", "json"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["kind"], "shadox.agent_guide");
    assert_eq!(value["source"], "docs/agent-contract.md");
    assert!(
        value["content"]
            .as_str()
            .unwrap()
            .contains("# Agent Contract")
    );
}

#[test]
fn capabilities_prints_machine_readable_contract() {
    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args(["capabilities", "--format", "json"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["kind"], "shadox.agent_capabilities");
    assert_eq!(value["runtime"]["role"], "agent runtime control plane");
    assert_eq!(value["runtime"]["security_boundary"], "not_hardened");
    assert_eq!(value["runtime"]["provider_specific_orchestration"], false);
    assert_eq!(
        value["isolation"]["model"],
        "caller_composed_external_boundary"
    );
    assert_eq!(value["isolation"]["built_in_layer"]["name"], "native-linux");
    assert_eq!(value["isolation"]["provider_adapters"], "not_required");
    assert!(
        value["isolation"]
            .get("future_provider_interface")
            .is_none()
    );
    assert_eq!(
        value["guide"]["command"],
        "shadox agent-guide --format markdown"
    );
    assert!(value["commands"].as_array().unwrap().iter().any(|command| {
        command["name"] == "run" && command["purpose"].as_str().unwrap().contains("workspace")
    }));
}

#[test]
fn run_help_does_not_advertise_provider_specific_isolation_flag() {
    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args(["run", "--help"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("--isolation"));
}

#[test]
fn run_rolls_back_failed_mutating_command_via_cli() {
    // End-to-end CLI path: a failing command that mutates the workspace must be
    // rolled back, and the summary must report it. This covers the binary
    // `shadox run` wiring that the library/MCP tests do not exercise.
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("file.txt"), "before").unwrap();

    let summary = dir.path().join("summary.json");
    let trace = dir.path().join("trace.jsonl");
    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "run",
            "--profile",
            "permissive-observe",
            "--no-landlock",
            "--seccomp-profile",
            "off",
            "--versioned-workspace",
            workspace.to_str().unwrap(),
            "--rollback-on-failure",
            "--summary",
            summary.to_str().unwrap(),
            "--trace",
            trace.to_str().unwrap(),
            "--",
            "/bin/sh",
            "-c",
            "printf after > \"$0/file.txt\"; printf x > \"$0/generated.txt\"; exit 7",
            workspace.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "shadox run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let report: Value = serde_json::from_str(&std::fs::read_to_string(&summary).unwrap()).unwrap();
    assert_eq!(report["exit_code"], 7);
    assert_eq!(report["failure"]["kind"], "exit_non_zero");
    assert_eq!(report["fs"]["rolled_back"], true);
    assert_eq!(report["fs"]["changed_files"], 2);

    // The live workspace was restored: file.txt back to "before", generated.txt gone.
    assert_eq!(
        std::fs::read_to_string(workspace.join("file.txt")).unwrap(),
        "before"
    );
    assert!(!workspace.join("generated.txt").exists());
    assert!(summary.is_file());
    assert!(trace.is_file());
}

#[test]
fn top_level_help_advertises_mcp_entrypoint() {
    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .arg("--help")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("mcp"));
    assert!(stdout.contains("Serve shadox tools over MCP stdio"));
}

#[test]
fn mcp_help_exits_without_starting_stdio_server() {
    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args(["mcp", "--help"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Serve shadox tools over MCP stdio"));
    assert!(stdout.contains("Usage:"));
}

#[test]
fn mcp_stdio_exits_cleanly_on_stdin_eof() {
    let mut child = spawn_mcp();
    let stdin = child.stdin.take().unwrap();
    drop(stdin);

    let status = wait_for_child(&mut child, Duration::from_secs(2));
    assert!(status.success());
}

#[test]
fn mcp_stdio_ignores_blank_lines() {
    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    writeln!(stdin).unwrap();
    writeln!(stdin, "   ").unwrap();
    stdin.flush().unwrap();

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(&mut stdin, 2, "shadox.capabilities", serde_json::json!({}));
    let response = read_json_line(&mut reader);
    assert_eq!(response["result"]["isError"], false);
    assert_eq!(
        response["result"]["structuredContent"]["kind"],
        "shadox.agent_capabilities"
    );

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_initializes_and_lists_tools() {
    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    write_json_line(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "shadox-test", "version": "0.0.0" }
            }
        }),
    );
    let initialized = read_json_line(&mut reader);
    assert_eq!(initialized["result"]["protocolVersion"], "2025-11-25");
    assert!(initialized["result"]["capabilities"]["tools"].is_object());
    assert!(
        initialized["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("shadox.agent_guide")
    );

    write_json_line(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    );
    write_json_line(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }),
    );
    let listed = read_json_line(&mut reader);
    let tools = listed["result"]["tools"].as_array().unwrap();
    let names = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        names,
        BTreeSet::from([
            "shadox.agent_guide",
            "shadox.capabilities",
            "shadox.explain",
            "shadox.run",
            "shadox.fs_checkpoint",
            "shadox.fs_commit",
            "shadox.fs_diff",
            "shadox.fs_fuse_control",
            "shadox.fs_fuse_metrics",
            "shadox.fs_gc",
            "shadox.fs_init",
            "shadox.fs_journal",
            "shadox.fs_log",
            "shadox.fs_materialize",
            "shadox.fs_op_journal",
            "shadox.fs_op_replay",
            "shadox.fs_op_restore",
            "shadox.fs_prune",
            "shadox.fs_repair",
            "shadox.fs_replay",
            "shadox.fs_rollback",
            "shadox.fs_status",
            "shadox.fs_verify",
        ])
    );
    assert_eq!(tools.len(), names.len(), "MCP tool names must be unique");
    for tool in tools {
        assert!(
            tool["title"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        );
        assert!(
            tool["description"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        );
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        assert!(tool["annotations"].is_object());
        assert!(tool["annotations"]["readOnlyHint"].is_boolean());
        assert!(tool["annotations"]["destructiveHint"].is_boolean());
        assert!(tool["annotations"]["idempotentHint"].is_boolean());
        assert!(tool["annotations"]["openWorldHint"].is_boolean());
    }
    let run_tool = tools
        .iter()
        .find(|tool| tool["name"] == "shadox.run")
        .unwrap();
    assert_eq!(run_tool["annotations"]["readOnlyHint"], false);
    assert_eq!(run_tool["annotations"]["destructiveHint"], true);
    assert_eq!(run_tool["annotations"]["idempotentHint"], false);
    assert_eq!(run_tool["annotations"]["openWorldHint"], true);
    assert!(
        run_tool["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value.as_str() == Some("command"))
    );
    assert_eq!(
        run_tool["inputSchema"]["properties"]["command"]["minItems"],
        1
    );
    assert_eq!(
        run_tool["inputSchema"]["properties"]["command"]["items"]["type"],
        "string"
    );

    let explain_tool = tools
        .iter()
        .find(|tool| tool["name"] == "shadox.explain")
        .unwrap();
    assert_eq!(explain_tool["annotations"]["readOnlyHint"], true);
    assert_eq!(explain_tool["annotations"]["destructiveHint"], false);
    assert_eq!(explain_tool["annotations"]["idempotentHint"], true);
    assert_eq!(explain_tool["annotations"]["openWorldHint"], false);
    assert_eq!(explain_tool["inputSchema"]["required"], Value::Null);

    let init_tool = tools
        .iter()
        .find(|tool| tool["name"] == "shadox.fs_init")
        .unwrap();
    assert_eq!(init_tool["annotations"]["readOnlyHint"], false);
    assert_eq!(init_tool["annotations"]["destructiveHint"], false);
    assert_eq!(init_tool["annotations"]["idempotentHint"], true);
    assert_eq!(init_tool["annotations"]["openWorldHint"], false);

    let rollback_tool = tools
        .iter()
        .find(|tool| tool["name"] == "shadox.fs_rollback")
        .unwrap();
    assert_eq!(rollback_tool["annotations"]["readOnlyHint"], false);
    assert_eq!(rollback_tool["annotations"]["destructiveHint"], true);
    assert_eq!(rollback_tool["annotations"]["idempotentHint"], false);
    assert_eq!(rollback_tool["annotations"]["openWorldHint"], false);

    write_json_line(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/list",
            "params": null
        }),
    );
    let listed_with_null_params = read_json_line(&mut reader);
    let null_params_tools = listed_with_null_params["result"]["tools"]
        .as_array()
        .unwrap();
    assert_eq!(null_params_tools.len(), tools.len());

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_agent_guide_markdown_includes_structured_content() {
    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(&mut stdin, 2, "shadox.agent_guide", serde_json::json!({}));

    let response = read_json_line(&mut reader);
    assert_eq!(response["result"]["isError"], false);
    let content = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(content.contains("# Agent Contract"));
    let structured = &response["result"]["structuredContent"];
    assert_eq!(structured["schema_version"], 1);
    assert_eq!(structured["kind"], "shadox.agent_guide");
    assert_eq!(structured["source"], "docs/agent-contract.md");
    assert_eq!(structured["format"], "markdown");
    assert_eq!(structured["content"], content);

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_calls_capabilities_tool() {
    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool_params(
        &mut stdin,
        2,
        serde_json::json!({
            "name": "shadox.capabilities",
            "arguments": {},
            "_meta": {
                "client_request_id": "capabilities-smoke"
            }
        }),
    );

    let called = read_json_line(&mut reader);
    assert_eq!(
        called["result"]["structuredContent"]["kind"],
        "shadox.agent_capabilities"
    );
    assert_eq!(
        called["result"]["structuredContent"]["runtime"]["provider_specific_orchestration"],
        false
    );
    assert_eq!(called["result"]["isError"], false);

    call_mcp_tool_params(
        &mut stdin,
        3,
        serde_json::json!({
            "name": "shadox.capabilities"
        }),
    );
    let called_without_arguments = read_json_line(&mut reader);
    assert_eq!(
        called_without_arguments["result"]["structuredContent"]["kind"],
        "shadox.agent_capabilities"
    );
    assert_eq!(called_without_arguments["result"]["isError"], false);

    call_mcp_tool_params(
        &mut stdin,
        4,
        serde_json::json!({
            "name": "shadox.capabilities",
            "arguments": null
        }),
    );
    let called_with_null_arguments = read_json_line(&mut reader);
    assert_eq!(
        called_with_null_arguments["result"]["structuredContent"]["kind"],
        "shadox.agent_capabilities"
    );
    assert_eq!(called_with_null_arguments["result"]["isError"], false);

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_calls_explain_tool() {
    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    let large_timeout_ms = i64::MAX as u64 + 1;
    call_mcp_tool(
        &mut stdin,
        2,
        "shadox.explain",
        serde_json::json!({
            "profile": "workspace-write",
            "allow_write": ["."],
            "timeout_ms": large_timeout_ms
        }),
    );

    let called = read_json_line(&mut reader);
    assert_eq!(
        called["result"]["structuredContent"]["profile"],
        "workspace-write"
    );
    assert_eq!(
        called["result"]["structuredContent"]["runtime_positioning"]["provider_specific_orchestration"],
        false
    );
    assert_eq!(
        called["result"]["structuredContent"]["effective_policy"]["limits"]["timeout_ms"],
        large_timeout_ms
    );
    assert_eq!(
        called["result"]["structuredContent"]["effective_policy"]["process"]["cmd"],
        Value::Null
    );
    assert_eq!(called["result"]["isError"], false);

    call_mcp_tool(
        &mut stdin,
        3,
        "shadox.explain",
        serde_json::json!({
            "profile": "workspace"
        }),
    );
    let alias = read_json_line(&mut reader);
    assert_eq!(
        alias["result"]["structuredContent"]["profile"],
        "workspace-write"
    );
    assert_eq!(alias["result"]["isError"], false);

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_reports_tool_execution_errors() {
    let dir = tempdir().unwrap();
    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(&mut stdin, 2, "shadox.run", serde_json::json!({}));

    let called = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &called,
        "invalid_arguments",
        Some("shadox.run"),
        "shadox.run missing required argument: command",
    );

    call_mcp_tool(
        &mut stdin,
        3,
        "shadox.fs_commit",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "checkpoint": "ckpt_missing"
        }),
    );
    let failed_commit = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &failed_commit,
        "execution_error",
        Some("shadox.fs_commit"),
        "unknown checkpoint",
    );

    call_mcp_tool(
        &mut stdin,
        4,
        "shadox.fs_checkpoint",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "source_run_id": "not-a-uuid"
        }),
    );
    let failed_uuid = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &failed_uuid,
        "invalid_arguments",
        Some("shadox.fs_checkpoint"),
        "source_run_id must be a UUID",
    );

    call_mcp_tool(&mut stdin, 5, "shadox.nope", serde_json::json!({}));
    let unknown_tool = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &unknown_tool,
        "unknown_tool",
        Some("shadox.nope"),
        "unknown tool: shadox.nope",
    );

    call_mcp_tool(
        &mut stdin,
        6,
        "shadox.fs_status",
        serde_json::json!({
            "workspce": dir.path().to_string_lossy()
        }),
    );
    let typo_argument = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &typo_argument,
        "invalid_arguments",
        Some("shadox.fs_status"),
        "shadox.fs_status does not accept argument: workspce",
    );

    call_mcp_tool(
        &mut stdin,
        7,
        "shadox.capabilities",
        Value::String("not-an-object".to_string()),
    );
    let non_object_arguments = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &non_object_arguments,
        "invalid_arguments",
        Some("shadox.capabilities"),
        "shadox.capabilities arguments must be an object",
    );

    call_mcp_tool(
        &mut stdin,
        8,
        "shadox.fs_replay",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": "run-1",
            "destination": dir.path().join("view").to_string_lossy(),
            "until_seq": -1
        }),
    );
    let negative_until_seq = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &negative_until_seq,
        "invalid_arguments",
        Some("shadox.fs_replay"),
        "shadox.fs_replay.until_seq must be an integer >= 0",
    );

    call_mcp_tool(
        &mut stdin,
        9,
        "shadox.run",
        serde_json::json!({
            "command": ["echo", 3]
        }),
    );
    let non_string_command = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &non_string_command,
        "invalid_arguments",
        Some("shadox.run"),
        "shadox.run.command must contain only strings",
    );

    call_mcp_tool(
        &mut stdin,
        10,
        "shadox.fs_diff",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "from": "ckpt_a"
        }),
    );
    let missing_diff_to = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &missing_diff_to,
        "invalid_arguments",
        Some("shadox.fs_diff"),
        "shadox.fs_diff missing required argument: to",
    );

    call_mcp_tool(
        &mut stdin,
        11,
        "shadox.fs_materialize",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "checkpoint": "ckpt_a"
        }),
    );
    let missing_materialize_destination = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &missing_materialize_destination,
        "invalid_arguments",
        Some("shadox.fs_materialize"),
        "shadox.fs_materialize missing required argument: destination",
    );

    call_mcp_tool(
        &mut stdin,
        12,
        "shadox.fs_op_restore",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy()
        }),
    );
    let missing_op_restore_run_id = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &missing_op_restore_run_id,
        "invalid_arguments",
        Some("shadox.fs_op_restore"),
        "shadox.fs_op_restore missing required argument: run_id",
    );

    call_mcp_tool(
        &mut stdin,
        13,
        "shadox.agent_guide",
        serde_json::json!({
            "format": "yaml"
        }),
    );
    let unsupported_guide_format = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &unsupported_guide_format,
        "invalid_arguments",
        Some("shadox.agent_guide"),
        "shadox.agent_guide.format has unsupported value: yaml",
    );

    call_mcp_tool(
        &mut stdin,
        14,
        "shadox.explain",
        serde_json::json!({
            "profile": "container"
        }),
    );
    let unsupported_profile = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &unsupported_profile,
        "invalid_arguments",
        Some("shadox.explain"),
        "shadox.explain.profile has unsupported value: container",
    );

    call_mcp_tool(
        &mut stdin,
        15,
        "shadox.fs_materialize",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "checkpoint": "ckpt_a",
            "destination": dir.path().join("view").to_string_lossy(),
            "force": "yes"
        }),
    );
    let non_bool_force = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &non_bool_force,
        "invalid_arguments",
        Some("shadox.fs_materialize"),
        "shadox.fs_materialize.force must be a boolean",
    );

    call_mcp_tool_params(&mut stdin, 16, serde_json::json!([]));
    let non_object_params = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &non_object_params,
        "invalid_arguments",
        None,
        "tools/call params must be an object",
    );

    call_mcp_tool_params(
        &mut stdin,
        17,
        serde_json::json!({
            "name": "shadox.capabilities",
            "argument": {}
        }),
    );
    let typo_param = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &typo_param,
        "invalid_arguments",
        Some("shadox.capabilities"),
        "tools/call does not accept param: argument",
    );

    call_mcp_tool_params(
        &mut stdin,
        18,
        serde_json::json!({
            "arguments": {}
        }),
    );
    let missing_name = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &missing_name,
        "invalid_arguments",
        None,
        "tools/call missing required param: name",
    );

    call_mcp_tool_params(
        &mut stdin,
        19,
        serde_json::json!({
            "name": 42,
            "arguments": {}
        }),
    );
    let non_string_name = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &non_string_name,
        "invalid_arguments",
        None,
        "tools/call.name must be a string",
    );

    call_mcp_tool(
        &mut stdin,
        20,
        "shadox.fs_commit",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "checkpoint": "../escape"
        }),
    );
    let unsafe_checkpoint_id = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &unsafe_checkpoint_id,
        "invalid_arguments",
        Some("shadox.fs_commit"),
        "checkpoint id must be a safe file name",
    );

    let fs_workspace = dir.path().join("fs-errors");
    std::fs::create_dir(&fs_workspace).unwrap();
    std::fs::write(fs_workspace.join("a.txt"), "one").unwrap();
    let store = WorkspaceStore::open(&fs_workspace).unwrap();
    let checkpoint = store.create_checkpoint(None, None, true).unwrap();
    let file_destination = dir.path().join("file-destination");
    std::fs::write(&file_destination, "not a directory").unwrap();
    call_mcp_tool(
        &mut stdin,
        21,
        "shadox.fs_materialize",
        serde_json::json!({
            "workspace": fs_workspace.to_string_lossy(),
            "checkpoint": checkpoint.checkpoint_id,
            "destination": file_destination.to_string_lossy()
        }),
    );
    let file_destination_error = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &file_destination_error,
        "invalid_arguments",
        Some("shadox.fs_materialize"),
        "destination exists and is not a directory",
    );

    call_mcp_tool(
        &mut stdin,
        22,
        "shadox.fs_checkpoint",
        serde_json::json!({
            "workspace": fs_workspace.to_string_lossy(),
            "message": "locked"
        }),
    );
    let locked_workspace = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &locked_workspace,
        "workspace_locked",
        Some("shadox.fs_checkpoint"),
        "workspace is already locked",
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let bad_lock_workspace = dir.path().join("bad-lock-workspace");
        let outside_lock = dir.path().join("outside-lock");
        std::fs::create_dir(&bad_lock_workspace).unwrap();
        std::fs::create_dir_all(bad_lock_workspace.join(".shadox/fs")).unwrap();
        std::fs::write(&outside_lock, "outside").unwrap();
        symlink(&outside_lock, bad_lock_workspace.join(".shadox/fs/lock")).unwrap();

        call_mcp_tool(
            &mut stdin,
            23,
            "shadox.fs_checkpoint",
            serde_json::json!({
                "workspace": bad_lock_workspace.to_string_lossy(),
                "message": "bad lock"
            }),
        );
        let bad_lock_response = read_json_line(&mut reader);
        assert_mcp_tool_error(
            &bad_lock_response,
            "workspace_metadata_error",
            Some("shadox.fs_checkpoint"),
            "workspace metadata lock is not a regular file",
        );
    }

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_reports_protocol_errors_and_recovers() {
    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    writeln!(stdin, "{{not-json").unwrap();
    stdin.flush().unwrap();
    let parse_error = read_json_line(&mut reader);
    assert_eq!(parse_error["id"], Value::Null);
    assert_eq!(parse_error["error"]["code"], -32700);
    assert_eq!(parse_error["error"]["message"], "Parse error");

    write_json_line(&mut stdin, serde_json::json!([]));
    let non_object_request = read_json_line(&mut reader);
    assert_eq!(non_object_request["id"], Value::Null);
    assert_eq!(non_object_request["error"]["code"], -32600);
    assert_eq!(non_object_request["error"]["message"], "Invalid Request");
    assert_eq!(
        non_object_request["error"]["data"],
        "JSON-RPC message must be an object"
    );

    write_json_line(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "initialize",
            "params": {}
        }),
    );
    let initialize_without_id = read_json_line(&mut reader);
    assert_eq!(initialize_without_id["id"], Value::Null);
    assert_eq!(initialize_without_id["error"]["code"], -32600);
    assert_eq!(initialize_without_id["error"]["message"], "Invalid Request");
    assert_eq!(
        initialize_without_id["error"]["data"],
        "initialize requires id"
    );

    write_json_line(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "tools/list",
            "params": {}
        }),
    );
    let list_without_id = read_json_line(&mut reader);
    assert_eq!(list_without_id["id"], Value::Null);
    assert_eq!(list_without_id["error"]["code"], -32600);
    assert_eq!(list_without_id["error"]["message"], "Invalid Request");
    assert_eq!(list_without_id["error"]["data"], "tools/list requires id");

    write_json_line(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "tools/call",
            "params": {
                "name": "shadox.capabilities",
                "arguments": {}
            }
        }),
    );
    let call_without_id = read_json_line(&mut reader);
    assert_eq!(call_without_id["id"], Value::Null);
    assert_eq!(call_without_id["error"]["code"], -32600);
    assert_eq!(call_without_id["error"]["message"], "Invalid Request");
    assert_eq!(call_without_id["error"]["data"], "tools/call requires id");

    write_json_line(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": true,
            "method": "tools/list",
            "params": {}
        }),
    );
    let invalid_id = read_json_line(&mut reader);
    assert_eq!(invalid_id["id"], Value::Null);
    assert_eq!(invalid_id["error"]["code"], -32600);
    assert_eq!(invalid_id["error"]["message"], "Invalid Request");
    assert_eq!(
        invalid_id["error"]["data"],
        "id must be a string, number, or null"
    );

    write_json_line(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1.5,
            "method": "tools/list",
            "params": {}
        }),
    );
    let fractional_id = read_json_line(&mut reader);
    assert_eq!(fractional_id["id"], Value::Null);
    assert_eq!(fractional_id["error"]["code"], -32600);
    assert_eq!(fractional_id["error"]["message"], "Invalid Request");
    assert_eq!(
        fractional_id["error"]["data"],
        "id number must be an integer"
    );

    write_json_line(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "notifications/initialized",
            "params": {}
        }),
    );
    let notification_with_id = read_json_line(&mut reader);
    assert_eq!(notification_with_id["id"], 22);
    assert_eq!(notification_with_id["error"]["code"], -32600);
    assert_eq!(notification_with_id["error"]["message"], "Invalid Request");
    assert_eq!(
        notification_with_id["error"]["data"],
        "notifications/initialized must not include id"
    );

    write_json_line(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 23,
            "method": "ping",
            "params": {}
        }),
    );
    let ping = read_json_line(&mut reader);
    assert_eq!(ping["id"], 23);
    assert_eq!(ping["result"], serde_json::json!({}));

    write_json_line(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 24,
            "method": "ping",
            "params": null
        }),
    );
    let ping_with_null_params = read_json_line(&mut reader);
    assert_eq!(ping_with_null_params["id"], 24);
    assert_eq!(ping_with_null_params["result"], serde_json::json!({}));

    write_json_line(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "tools/list",
            "params": []
        }),
    );
    let invalid_list_params = read_json_line(&mut reader);
    assert_eq!(invalid_list_params["id"], 20);
    assert_eq!(invalid_list_params["error"]["code"], -32602);
    assert_eq!(invalid_list_params["error"]["message"], "Invalid params");
    assert_eq!(
        invalid_list_params["error"]["data"],
        "tools/list params must be an object"
    );

    write_json_line(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "initialize",
            "params": "bad"
        }),
    );
    let invalid_initialize_params = read_json_line(&mut reader);
    assert_eq!(invalid_initialize_params["id"], 21);
    assert_eq!(invalid_initialize_params["error"]["code"], -32602);
    assert_eq!(
        invalid_initialize_params["error"]["message"],
        "Invalid params"
    );
    assert_eq!(
        invalid_initialize_params["error"]["data"],
        "initialize params must be an object"
    );

    write_json_line(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "params": {}
        }),
    );
    let invalid_request = read_json_line(&mut reader);
    assert_eq!(invalid_request["id"], 2);
    assert_eq!(invalid_request["error"]["code"], -32600);
    assert_eq!(invalid_request["error"]["message"], "Invalid Request");

    write_json_line(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "shadox/nope",
            "params": {}
        }),
    );
    let missing_method = read_json_line(&mut reader);
    assert_eq!(missing_method["id"], 3);
    assert_eq!(missing_method["error"]["code"], -32601);
    assert_eq!(missing_method["error"]["message"], "Method not found");
    assert_eq!(missing_method["error"]["data"], "shadox/nope");

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(&mut stdin, 4, "shadox.capabilities", serde_json::json!({}));
    let recovered = read_json_line(&mut reader);
    assert_eq!(recovered["result"]["isError"], false);
    assert_eq!(
        recovered["result"]["structuredContent"]["kind"],
        "shadox.agent_capabilities"
    );

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_checkpoints_workspace_and_reports_status() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one").unwrap();

    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(
        &mut stdin,
        2,
        "shadox.fs_checkpoint",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "message": "base"
        }),
    );
    let checkpoint_response = read_json_line(&mut reader);
    let structured = &checkpoint_response["result"]["structuredContent"];
    assert_eq!(structured["schema_version"], 1);
    assert_eq!(structured["kind"], "shadox.fs_checkpoint");
    assert_eq!(structured["compact"], Value::Null);
    let checkpoint = &structured["checkpoint"];
    let checkpoint_id = checkpoint["checkpoint_id"].as_str().unwrap();
    assert!(checkpoint_id.starts_with("ckpt_"));
    assert_eq!(checkpoint["message"], "base");
    assert_eq!(checkpoint["entry_count"], 1);

    call_mcp_tool(
        &mut stdin,
        3,
        "shadox.fs_status",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy()
        }),
    );
    let status_response = read_json_line(&mut reader);
    let status = &status_response["result"]["structuredContent"];
    assert_eq!(status["head"], checkpoint_id);
    assert_eq!(status["dirty"], false);
    assert!(status["changes"].as_array().unwrap().is_empty());

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_checkpoints_source_run_and_reports_compaction() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one").unwrap();
    let run_id = Uuid::new_v4();
    let (store, session, _) = WorkspaceStore::begin_run(dir.path(), run_id).unwrap();
    std::fs::write(dir.path().join("a.txt"), "two").unwrap();
    let outcome = store
        .finish_run(session, run_id, true, false, false)
        .unwrap();
    assert!(!outcome.committed);
    assert!(outcome.journal_path.is_file());
    drop(store);

    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(
        &mut stdin,
        2,
        "shadox.fs_checkpoint",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "message": "agent accepted run",
            "source_run_id": run_id.to_string()
        }),
    );

    let checkpoint_response = read_json_line(&mut reader);
    assert_eq!(checkpoint_response["result"]["isError"], false);
    let structured = &checkpoint_response["result"]["structuredContent"];
    assert_eq!(structured["schema_version"], 1);
    assert_eq!(structured["kind"], "shadox.fs_checkpoint");
    let checkpoint = &structured["checkpoint"];
    let compact = &structured["compact"];
    let checkpoint_id = checkpoint["checkpoint_id"].as_str().unwrap();
    assert_eq!(checkpoint["message"], "agent accepted run");
    assert_eq!(checkpoint["source_run_id"], run_id.to_string());
    assert_eq!(compact["checkpoint_id"], checkpoint_id);
    assert_eq!(compact["source_run_id"], run_id.to_string());
    assert_eq!(compact["compacted_journals"], 1);
    assert!(
        compact["journal_path"]
            .as_str()
            .unwrap()
            .contains("compacted")
    );

    let store = WorkspaceStore::open(dir.path()).unwrap();
    assert_eq!(store.head().unwrap().as_deref(), Some(checkpoint_id));

    close_mcp(child, stdin);
}

#[test]
fn fs_checkpoint_without_source_run_uses_stable_envelope() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "checkpoint",
            dir.path().to_str().unwrap(),
            "--message",
            "cli base",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["kind"], "shadox.fs_checkpoint");
    assert_eq!(value["compact"], Value::Null);
    assert_eq!(value["checkpoint"]["message"], "cli base");
    assert_eq!(value["checkpoint"]["entry_count"], 1);
}

#[test]
fn fs_fuse_control_writes_shows_and_clears_profile() {
    let dir = tempdir().unwrap();
    let run_id = Uuid::new_v4().to_string();
    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "fuse-control",
            &run_id,
            "--workspace",
            dir.path().to_str().unwrap(),
            "--op",
            "write",
            "--path-contains",
            "src/",
            "--max-iops",
            "3",
            "--delay-ms",
            "7",
            "--error",
            "eio",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["kind"], "shadox.agent_fs_control_status");
    assert_eq!(value["active"], true);
    assert_eq!(value["profile"]["run_id"], run_id.as_str());
    assert_eq!(value["profile"]["op"], "write");
    assert_eq!(value["profile"]["path_contains"], "src/");
    assert_eq!(value["profile"]["max_iops"], 3);
    assert_eq!(value["profile"]["delay_ms"], 7);
    assert_eq!(value["profile"]["error_errno"], 5);

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "fuse-control",
            &run_id,
            "--workspace",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["active"], true);
    assert_eq!(value["profile"]["delay_ms"], 7);

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "fuse-control",
            &run_id,
            "--workspace",
            dir.path().to_str().unwrap(),
            "--clear",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["active"], false);
    assert_eq!(value["profile"], Value::Null);
}

#[test]
fn fs_fuse_metrics_prints_snapshot() {
    let dir = tempdir().unwrap();
    let run_id = Uuid::new_v4().to_string();
    let metrics_dir = dir.path().join(".shadox/fs/fuse-metrics");
    std::fs::create_dir_all(&metrics_dir).unwrap();
    std::fs::write(
        metrics_dir.join(format!("{run_id}.json")),
        serde_json::to_vec_pretty(&serde_json::json!({
            "kind": "shadox.agent_fs_metrics",
            "schema_version": 1,
            "run_id": run_id.clone(),
            "started_at_ms": 1,
            "updated_at_ms": 2,
            "uptime_ms": 1,
            "inflight": 0,
            "total": {
                "ops": 1,
                "ok": 1,
                "errors": 0,
                "bytes_read": 0,
                "bytes_written": 5,
                "latency_total_us": 10,
                "latency_max_us": 10,
                "throttle_sleep_ms": 0,
                "injected_delay_ms": 0,
                "freeze_wait_ms": 0,
                "injected_errors": 0
            },
            "by_op": {
                "write": {
                    "ops": 1,
                    "ok": 1,
                    "errors": 0,
                    "bytes_read": 0,
                    "bytes_written": 5,
                    "latency_total_us": 10,
                    "latency_max_us": 10,
                    "throttle_sleep_ms": 0,
                    "injected_delay_ms": 0,
                    "freeze_wait_ms": 0,
                    "injected_errors": 0
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "fuse-metrics",
            &run_id,
            "--workspace",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["kind"], "shadox.agent_fs_metrics");
    assert_eq!(value["total"]["ops"], 1);
    assert_eq!(value["by_op"]["write"]["bytes_written"], 5);
}

#[test]
fn fs_checkpoint_reports_workspace_lock_from_competing_process() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one").unwrap();
    let _store = WorkspaceStore::open(dir.path()).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "checkpoint",
            dir.path().to_str().unwrap(),
            "--message",
            "locked",
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("workspace is already locked"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn fs_checkpoint_source_run_reports_compaction_once() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one").unwrap();
    let run_id = Uuid::new_v4();
    let (store, session, _) = WorkspaceStore::begin_run(dir.path(), run_id).unwrap();
    std::fs::write(dir.path().join("a.txt"), "two").unwrap();
    let outcome = store
        .finish_run(session, run_id, true, false, false)
        .unwrap();
    assert!(!outcome.committed);
    assert!(outcome.journal_path.is_file());
    drop(store);

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "checkpoint",
            dir.path().to_str().unwrap(),
            "--message",
            "cli accepted run",
            "--source-run-id",
            &run_id.to_string(),
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["kind"], "shadox.fs_checkpoint");
    let checkpoint = &value["checkpoint"];
    let compact = &value["compact"];
    let checkpoint_id = checkpoint["checkpoint_id"].as_str().unwrap();
    assert_eq!(checkpoint["message"], "cli accepted run");
    assert_eq!(checkpoint["source_run_id"], run_id.to_string());
    assert_eq!(compact["checkpoint_id"], checkpoint_id);
    assert_eq!(compact["source_run_id"], run_id.to_string());
    assert_eq!(compact["compacted_journals"], 1);
    assert!(
        compact["journal_path"]
            .as_str()
            .unwrap()
            .contains("compacted")
    );

    let store = WorkspaceStore::open(dir.path()).unwrap();
    assert_eq!(store.head().unwrap().as_deref(), Some(checkpoint_id));
}

#[test]
fn fs_repair_recovers_missing_object_from_workspace() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one").unwrap();
    let store = WorkspaceStore::open(dir.path()).unwrap();
    store
        .create_checkpoint(Some("base".to_string()), None, true)
        .unwrap();
    let object = content_id(b"one");
    let object_path = dir.path().join(".shadox/fs/objects").join(&object);
    std::fs::remove_file(&object_path).unwrap();
    drop(store);

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args(["fs", "repair", dir.path().to_str().unwrap()])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["repaired"], true);
    assert_eq!(value["verify_before"]["ok"], false);
    assert_eq!(value["verify_after"]["ok"], true);
    assert_eq!(value["recovered_objects"][0], object);
    assert_eq!(std::fs::read(&object_path).unwrap(), b"one");
}

#[test]
fn fs_prune_keeps_latest_checkpoint_and_reclaims_objects() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one").unwrap();
    let store = WorkspaceStore::open(dir.path()).unwrap();
    let first = store
        .create_checkpoint(Some("first".to_string()), None, true)
        .unwrap();
    while current_millis() <= first.created_at {
        thread::sleep(Duration::from_millis(1));
    }
    std::fs::write(dir.path().join("a.txt"), "two").unwrap();
    let second = store
        .create_checkpoint(Some("second".to_string()), None, true)
        .unwrap();
    drop(store);

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "prune",
            "--workspace",
            dir.path().to_str().unwrap(),
            "--keep-last",
            "1",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["keep_last"], 1);
    assert_eq!(value["retained_checkpoints"][0], second.checkpoint_id);
    assert!(
        value["removed_checkpoints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|checkpoint| checkpoint.as_str() == Some(first.checkpoint_id.as_str()))
    );
    assert_eq!(value["gc"]["removed_objects"], 1);
    assert!(
        !dir.path()
            .join(".shadox/fs/objects")
            .join(content_id(b"one"))
            .exists()
    );
    assert!(
        dir.path()
            .join(".shadox/fs/objects")
            .join(content_id(b"two"))
            .exists()
    );
}

#[test]
fn fs_commit_without_source_run_uses_stable_envelope() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one").unwrap();
    let store = WorkspaceStore::open(dir.path()).unwrap();
    let base = store
        .create_checkpoint(Some("base".to_string()), None, true)
        .unwrap();
    std::fs::write(dir.path().join("a.txt"), "two").unwrap();
    let candidate = store
        .create_checkpoint(Some("candidate".to_string()), None, false)
        .unwrap();
    let candidate_id = candidate.checkpoint_id.clone();
    assert_eq!(
        store.status().unwrap().head.as_deref(),
        Some(base.checkpoint_id.as_str())
    );
    drop(store);

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "commit",
            &candidate_id,
            "--workspace",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["checkpoint_id"], candidate_id);
    assert_eq!(value["source_run_id"], Value::Null);
    assert_eq!(value["compacted_journals"], 0);
    assert_eq!(value["journal_path"], Value::Null);
    assert_eq!(value["operation_journal_path"], Value::Null);

    let store = WorkspaceStore::open(dir.path()).unwrap();
    assert_eq!(
        store.head().unwrap().as_deref(),
        Some(candidate_id.as_str())
    );
}

#[test]
fn fs_rollback_updates_workspace_head_for_status() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one").unwrap();
    let store = WorkspaceStore::open(dir.path()).unwrap();
    let base = store
        .create_checkpoint(Some("base".to_string()), None, true)
        .unwrap();
    std::fs::write(dir.path().join("a.txt"), "two").unwrap();
    std::fs::write(dir.path().join("generated.txt"), "new").unwrap();
    let after = store
        .create_checkpoint(Some("after".to_string()), None, true)
        .unwrap();
    assert_eq!(store.head().unwrap(), Some(after.checkpoint_id));
    drop(store);

    let rollback = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "rollback",
            &base.checkpoint_id,
            "--workspace",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(
        rollback.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&rollback.stderr)
    );
    let rollback_report: Value = serde_json::from_slice(&rollback.stdout).unwrap();
    assert_eq!(rollback_report["checkpoint_id"], base.checkpoint_id);
    assert_eq!(rollback_report["restored_files"], 1);
    assert_eq!(rollback_report["removed_paths"], 1);

    let status = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args(["fs", "status", dir.path().to_str().unwrap()])
        .output()
        .unwrap();

    assert!(
        status.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status_report: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(
        status_report["head"].as_str(),
        Some(base.checkpoint_id.as_str())
    );
    assert_eq!(status_report["dirty"], false);
}

#[test]
fn fs_op_restore_leaves_head_and_reports_dirty_status() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "hello world").unwrap();
    let store = WorkspaceStore::open(dir.path()).unwrap();
    let base = store
        .create_checkpoint(Some("base".to_string()), None, true)
        .unwrap();
    let run_id = Uuid::new_v4();
    store
        .append_write_operation(run_id, base.checkpoint_id.clone(), "a.txt", 6, b"rust")
        .unwrap();
    drop(store);

    std::fs::write(dir.path().join("a.txt"), "local scratch").unwrap();
    let base_restore = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "op-restore",
            &run_id.to_string(),
            "--workspace",
            dir.path().to_str().unwrap(),
            "--until-seq",
            "0",
        ])
        .output()
        .unwrap();

    assert!(
        base_restore.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&base_restore.stderr)
    );
    let base_restore_report: Value = serde_json::from_slice(&base_restore.stdout).unwrap();
    assert_eq!(base_restore_report["run_id"], run_id.to_string());
    assert_eq!(base_restore_report["base_checkpoint"], base.checkpoint_id);
    assert_eq!(base_restore_report["until_seq"], 0);
    assert_eq!(base_restore_report["applied_events"], 0);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "hello world"
    );

    let clean_status = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args(["fs", "status", dir.path().to_str().unwrap()])
        .output()
        .unwrap();

    assert!(
        clean_status.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&clean_status.stderr)
    );
    let clean_status_report: Value = serde_json::from_slice(&clean_status.stdout).unwrap();
    assert_eq!(
        clean_status_report["head"].as_str(),
        Some(base.checkpoint_id.as_str())
    );
    assert_eq!(clean_status_report["dirty"], false);
    assert!(
        clean_status_report["changes"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    std::fs::write(dir.path().join("a.txt"), "local scratch").unwrap();
    let restore = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "op-restore",
            &run_id.to_string(),
            "--workspace",
            dir.path().to_str().unwrap(),
            "--until-seq",
            "1",
        ])
        .output()
        .unwrap();

    assert!(
        restore.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&restore.stderr)
    );
    let restore_report: Value = serde_json::from_slice(&restore.stdout).unwrap();
    assert_eq!(restore_report["run_id"], run_id.to_string());
    assert_eq!(restore_report["base_checkpoint"], base.checkpoint_id);
    assert_eq!(restore_report["until_seq"], 1);
    assert_eq!(restore_report["applied_events"], 1);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "hello rustd"
    );

    let status = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args(["fs", "status", dir.path().to_str().unwrap()])
        .output()
        .unwrap();

    assert!(
        status.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status_report: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(
        status_report["head"].as_str(),
        Some(base.checkpoint_id.as_str())
    );
    assert_eq!(status_report["dirty"], true);
    let changes = status_report["changes"].as_array().unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0]["kind"], "modified");
    assert_eq!(changes[0]["path"], "a.txt");

    let journal = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "op-journal",
            &run_id.to_string(),
            "--workspace",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(
        journal.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&journal.stderr)
    );
    let events: Value = serde_json::from_slice(&journal.stdout).unwrap();
    let events = events.as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["op"], "write");
    assert_eq!(events[0]["path"], "a.txt");
}

#[cfg(target_os = "linux")]
#[test]
fn fs_materialize_force_replaces_special_file_destination() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let view = dir.path().join("view");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("a.txt"), "one").unwrap();
    let checkpoint = WorkspaceStore::open(&workspace)
        .unwrap()
        .create_checkpoint(Some("base".to_string()), None, true)
        .unwrap();

    let view_c = CString::new(view.as_os_str().as_bytes()).unwrap();
    let result = unsafe { libc::mkfifo(view_c.as_ptr(), 0o600) };
    assert_eq!(
        result,
        0,
        "mkfifo failed: {}",
        std::io::Error::last_os_error()
    );

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "materialize",
            &checkpoint.checkpoint_id,
            view.to_str().unwrap(),
            "--workspace",
            workspace.to_str().unwrap(),
            "--force",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["restored_files"], 1);
    assert!(view.is_dir());
    assert_eq!(std::fs::read_to_string(view.join("a.txt")).unwrap(), "one");
}

#[test]
fn mcp_stdio_initializes_workspace_store() {
    let dir = tempdir().unwrap();
    assert!(!dir.path().join(".shadox/fs").exists());

    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(
        &mut stdin,
        2,
        "shadox.fs_init",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy()
        }),
    );
    let response = read_json_line(&mut reader);
    let result = &response["result"]["structuredContent"];
    assert_eq!(response["result"]["isError"], false);
    assert_eq!(result["schema_version"], 1);
    assert_eq!(result["kind"], "shadox.fs_init");
    assert_eq!(result["initialized"], true);
    assert_eq!(result["head"], Value::Null);
    assert!(dir.path().join(".shadox/fs").is_dir());
    assert!(dir.path().join(".shadox/fs/objects").is_dir());
    assert!(dir.path().join(".shadox/fs/checkpoints").is_dir());

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_read_only_workspace_tools_do_not_initialize_workspace_store() {
    let dir = tempdir().unwrap();
    let metadata = dir.path().join(".shadox/fs");
    assert!(!metadata.exists());

    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(
        &mut stdin,
        2,
        "shadox.fs_status",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy()
        }),
    );
    let response = read_json_line(&mut reader);
    let status = &response["result"]["structuredContent"];
    assert_eq!(response["result"]["isError"], false);
    assert_eq!(status["head"], Value::Null);
    assert_eq!(status["dirty"], false);
    assert!(status["changes"].as_array().unwrap().is_empty());
    assert!(!metadata.exists());

    call_mcp_tool(
        &mut stdin,
        3,
        "shadox.fs_log",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy()
        }),
    );
    let response = read_json_line(&mut reader);
    assert_eq!(response["result"]["isError"], false);
    assert!(
        response["result"]["structuredContent"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(!metadata.exists());

    call_mcp_tool(
        &mut stdin,
        4,
        "shadox.fs_verify",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy()
        }),
    );
    let response = read_json_line(&mut reader);
    let verify = &response["result"]["structuredContent"];
    assert_eq!(response["result"]["isError"], false);
    assert_eq!(verify["ok"], true);
    assert_eq!(verify["checkpoint_count"], 0);
    assert_eq!(verify["object_count"], 0);
    assert!(!metadata.exists());

    call_mcp_tool(
        &mut stdin,
        5,
        "shadox.fs_diff",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "from": "ckpt_a",
            "to": "ckpt_b"
        }),
    );
    let response = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &response,
        "execution_error",
        Some("shadox.fs_diff"),
        "failed to read checkpoint ckpt_a",
    );
    assert!(!metadata.exists());

    call_mcp_tool(
        &mut stdin,
        6,
        "shadox.fs_journal",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": "run_missing"
        }),
    );
    let response = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &response,
        "execution_error",
        Some("shadox.fs_journal"),
        "journal run_missing does not exist",
    );
    assert!(!metadata.exists());

    call_mcp_tool(
        &mut stdin,
        7,
        "shadox.fs_op_journal",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": "run_missing"
        }),
    );
    let response = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &response,
        "execution_error",
        Some("shadox.fs_op_journal"),
        "operation journal run_missing does not exist",
    );
    assert!(!metadata.exists());

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_view_tools_do_not_initialize_workspace_store_on_missing_source() {
    let dir = tempdir().unwrap();
    let metadata = dir.path().join(".shadox/fs");
    let materialized = dir.path().join("materialized");
    let replayed = dir.path().join("replayed");
    let op_replayed = dir.path().join("op-replayed");
    assert!(!metadata.exists());

    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(
        &mut stdin,
        2,
        "shadox.fs_materialize",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "checkpoint": "ckpt_missing",
            "destination": materialized.to_string_lossy()
        }),
    );
    let response = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &response,
        "execution_error",
        Some("shadox.fs_materialize"),
        "failed to read checkpoint ckpt_missing",
    );
    assert!(!metadata.exists());
    assert!(!materialized.exists());

    call_mcp_tool(
        &mut stdin,
        3,
        "shadox.fs_replay",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": "run_missing",
            "destination": replayed.to_string_lossy()
        }),
    );
    let response = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &response,
        "execution_error",
        Some("shadox.fs_replay"),
        "journal run_missing does not exist",
    );
    assert!(!metadata.exists());
    assert!(!replayed.exists());

    call_mcp_tool(
        &mut stdin,
        4,
        "shadox.fs_op_replay",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": "run_missing",
            "destination": op_replayed.to_string_lossy()
        }),
    );
    let response = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &response,
        "execution_error",
        Some("shadox.fs_op_replay"),
        "operation journal run_missing does not exist",
    );
    assert!(!metadata.exists());
    assert!(!op_replayed.exists());

    close_mcp(child, stdin);
}

#[test]
fn fs_read_only_commands_do_not_initialize_workspace_store() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().to_str().unwrap();
    let metadata = dir.path().join(".shadox/fs");
    assert!(!metadata.exists());

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args(["fs", "status", workspace])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(status["head"], Value::Null);
    assert_eq!(status["dirty"], false);
    assert!(status["changes"].as_array().unwrap().is_empty());
    assert!(!metadata.exists());

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args(["fs", "log", workspace])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let checkpoints: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(checkpoints.as_array().unwrap().is_empty());
    assert!(!metadata.exists());

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args(["fs", "verify", workspace])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let verify: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(verify["ok"], true);
    assert_eq!(verify["checkpoint_count"], 0);
    assert_eq!(verify["object_count"], 0);
    assert!(!metadata.exists());

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args(["fs", "diff", "ckpt_a", "ckpt_b", "--workspace", workspace])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("failed to read checkpoint ckpt_a"));
    assert!(!metadata.exists());

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args(["fs", "journal", "run_missing", "--workspace", workspace])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("journal run_missing does not exist"));
    assert!(!metadata.exists());

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args(["fs", "op-journal", "run_missing", "--workspace", workspace])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("operation journal run_missing does not exist")
    );
    assert!(!metadata.exists());
}

#[test]
fn fs_status_rejects_file_workspace_root() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace-file");
    std::fs::write(&workspace, "not a directory").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args(["fs", "status", workspace.to_str().unwrap()])
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("workspace root is not a directory"));
    assert!(!dir.path().join("workspace-file/.shadox").exists());
}

#[test]
fn fs_view_commands_do_not_initialize_workspace_store_on_missing_source() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().to_str().unwrap();
    let metadata = dir.path().join(".shadox/fs");
    let materialized = dir.path().join("materialized");
    let replayed = dir.path().join("replayed");
    let op_replayed = dir.path().join("op-replayed");
    assert!(!metadata.exists());

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "materialize",
            "ckpt_missing",
            materialized.to_str().unwrap(),
            "--workspace",
            workspace,
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("failed to read checkpoint ckpt_missing")
    );
    assert!(!metadata.exists());
    assert!(!materialized.exists());

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "replay",
            "run_missing",
            replayed.to_str().unwrap(),
            "--workspace",
            workspace,
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("journal run_missing does not exist"));
    assert!(!metadata.exists());
    assert!(!replayed.exists());

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args([
            "fs",
            "op-replay",
            "run_missing",
            op_replayed.to_str().unwrap(),
            "--workspace",
            workspace,
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("operation journal run_missing does not exist")
    );
    assert!(!metadata.exists());
    assert!(!op_replayed.exists());
}

#[test]
fn fs_init_prints_stable_envelope() {
    let dir = tempdir().unwrap();
    assert!(!dir.path().join(".shadox/fs").exists());

    let output = Command::new(env!("CARGO_BIN_EXE_shadox"))
        .args(["fs", "init", dir.path().to_str().unwrap()])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["kind"], "shadox.fs_init");
    assert_eq!(value["initialized"], true);
    assert_eq!(value["head"], Value::Null);
    assert!(dir.path().join(".shadox/fs").is_dir());
}

#[test]
fn mcp_stdio_lists_diffs_and_verifies_workspace_checkpoints() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one").unwrap();
    let store = WorkspaceStore::open(dir.path()).unwrap();
    let base = store
        .create_checkpoint(Some("base".to_string()), None, true)
        .unwrap();
    std::fs::write(dir.path().join("a.txt"), "two").unwrap();
    let candidate = store
        .create_checkpoint(Some("candidate".to_string()), None, false)
        .unwrap();
    let base_id = base.checkpoint_id.clone();
    let candidate_id = candidate.checkpoint_id.clone();
    let stray_content = b"stray";
    let stray_object = content_id(stray_content);
    let stray_path = dir.path().join(".shadox/fs/objects").join(&stray_object);
    std::fs::write(&stray_path, stray_content).unwrap();
    drop(store);

    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(
        &mut stdin,
        2,
        "shadox.fs_log",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy()
        }),
    );
    let log_response = read_json_line(&mut reader);
    let checkpoints = log_response["result"]["structuredContent"]
        .as_array()
        .unwrap();
    assert_eq!(log_response["result"]["isError"], false);
    assert_eq!(checkpoints.len(), 2);
    assert!(
        checkpoints
            .iter()
            .any(|checkpoint| checkpoint["checkpoint_id"].as_str() == Some(base_id.as_str()))
    );
    assert!(
        checkpoints.iter().any(|checkpoint| {
            checkpoint["checkpoint_id"].as_str() == Some(candidate_id.as_str())
        })
    );

    call_mcp_tool(
        &mut stdin,
        3,
        "shadox.fs_diff",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "from": base_id.as_str(),
            "to": candidate_id.as_str()
        }),
    );
    let diff_response = read_json_line(&mut reader);
    let diff = &diff_response["result"]["structuredContent"];
    assert_eq!(diff_response["result"]["isError"], false);
    assert_eq!(diff["from"].as_str(), Some(base_id.as_str()));
    assert_eq!(diff["to"].as_str(), Some(candidate_id.as_str()));
    assert!(
        diff["changes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|change| { change["kind"] == "modified" && change["path"] == "a.txt" })
    );

    call_mcp_tool(
        &mut stdin,
        4,
        "shadox.fs_verify",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy()
        }),
    );
    let verify_response = read_json_line(&mut reader);
    let verify = &verify_response["result"]["structuredContent"];
    assert_eq!(verify_response["result"]["isError"], false);
    assert_eq!(verify["ok"], true);
    assert_eq!(verify["checkpoint_count"], 2);
    assert_eq!(verify["object_count"], 3);
    assert!(verify["missing_objects"].as_array().unwrap().is_empty());
    assert!(verify["corrupt_objects"].as_array().unwrap().is_empty());

    call_mcp_tool(
        &mut stdin,
        5,
        "shadox.fs_gc",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy()
        }),
    );
    let gc_response = read_json_line(&mut reader);
    let gc = &gc_response["result"]["structuredContent"];
    assert_eq!(gc_response["result"]["isError"], false);
    assert_eq!(gc["referenced_objects"], 2);
    assert_eq!(gc["removed_objects"], 1);
    assert_eq!(gc["removed_bytes"], stray_content.len() as u64);
    assert!(!stray_path.exists());

    std::fs::write(
        dir.path().join(".shadox/fs/checkpoints/ckpt_invalid.json"),
        r#"{"checkpoint_id":"ckpt_invalid","entries":{"../escape.txt":{"type":"directory"}}}"#,
    )
    .unwrap();
    call_mcp_tool(
        &mut stdin,
        6,
        "shadox.fs_verify",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy()
        }),
    );
    let invalid_verify_response = read_json_line(&mut reader);
    let invalid_verify = &invalid_verify_response["result"]["structuredContent"];
    assert_eq!(invalid_verify_response["result"]["isError"], false);
    assert_eq!(invalid_verify["ok"], false);
    assert_eq!(invalid_verify["checkpoint_count"], 2);
    assert_eq!(
        invalid_verify["invalid_checkpoints"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    call_mcp_tool(
        &mut stdin,
        7,
        "shadox.fs_repair",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy()
        }),
    );
    let repair_response = read_json_line(&mut reader);
    let repair = &repair_response["result"]["structuredContent"];
    assert_eq!(repair_response["result"]["isError"], false);
    assert_eq!(repair["repaired"], true);
    assert_eq!(repair["verify_before"]["ok"], false);
    assert_eq!(repair["verify_after"]["ok"], true);
    assert!(
        repair["removed_checkpoints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|path| path.as_str() == Some("checkpoints/ckpt_invalid.json"))
    );

    call_mcp_tool(
        &mut stdin,
        8,
        "shadox.fs_verify",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy()
        }),
    );
    let repaired_verify_response = read_json_line(&mut reader);
    let repaired_verify = &repaired_verify_response["result"]["structuredContent"];
    assert_eq!(repaired_verify_response["result"]["isError"], false);
    assert_eq!(repaired_verify["ok"], true);
    assert!(
        repaired_verify["invalid_checkpoints"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_materializes_checkpoint_view() {
    let dir = tempdir().unwrap();
    let view = tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one").unwrap();
    let checkpoint = WorkspaceStore::open(dir.path())
        .unwrap()
        .create_checkpoint(Some("base".to_string()), None, true)
        .unwrap();
    std::fs::write(dir.path().join("a.txt"), "two").unwrap();

    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(
        &mut stdin,
        2,
        "shadox.fs_materialize",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "checkpoint": checkpoint.checkpoint_id.as_str(),
            "destination": view.path().to_string_lossy(),
            "force": true
        }),
    );

    let response = read_json_line(&mut reader);
    let report = &response["result"]["structuredContent"];
    assert_eq!(response["result"]["isError"], false);
    assert_eq!(report["checkpoint_id"], checkpoint.checkpoint_id);
    assert_eq!(
        report["destination"].as_str().unwrap(),
        std::fs::canonicalize(view.path())
            .unwrap()
            .to_string_lossy()
    );
    assert_eq!(report["restored_files"], 1);
    assert_eq!(
        std::fs::read_to_string(view.path().join("a.txt")).unwrap(),
        "one"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "two"
    );

    call_mcp_tool(
        &mut stdin,
        3,
        "shadox.fs_materialize",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "checkpoint": checkpoint.checkpoint_id.as_str(),
            "destination": dir.path().to_string_lossy(),
            "force": true
        }),
    );
    let unsafe_destination = read_json_line(&mut reader);
    assert_mcp_tool_error(
        &unsafe_destination,
        "invalid_arguments",
        Some("shadox.fs_materialize"),
        "destination must be outside the workspace",
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "two"
    );

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_commits_checkpoint_as_workspace_head() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one").unwrap();
    let store = WorkspaceStore::open(dir.path()).unwrap();
    let base = store
        .create_checkpoint(Some("base".to_string()), None, true)
        .unwrap();
    std::fs::write(dir.path().join("a.txt"), "two").unwrap();
    let candidate = store
        .create_checkpoint(Some("candidate".to_string()), None, false)
        .unwrap();
    let candidate_id = candidate.checkpoint_id.clone();
    assert_eq!(
        store.status().unwrap().head.as_deref(),
        Some(base.checkpoint_id.as_str())
    );
    drop(store);

    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(
        &mut stdin,
        2,
        "shadox.fs_commit",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "checkpoint": candidate_id
        }),
    );

    let commit_response = read_json_line(&mut reader);
    let report = &commit_response["result"]["structuredContent"];
    assert_eq!(commit_response["result"]["isError"], false);
    assert_eq!(
        report["checkpoint_id"].as_str(),
        Some(candidate_id.as_str())
    );
    assert_eq!(report["source_run_id"], Value::Null);
    assert_eq!(report["compacted_journals"], 0);
    assert_eq!(report["journal_path"], Value::Null);
    assert_eq!(report["operation_journal_path"], Value::Null);

    call_mcp_tool(
        &mut stdin,
        3,
        "shadox.fs_status",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy()
        }),
    );
    let status_response = read_json_line(&mut reader);
    let status = &status_response["result"]["structuredContent"];
    assert_eq!(status["head"].as_str(), Some(candidate_id.as_str()));
    assert_eq!(status["dirty"], false);

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_prunes_workspace_checkpoints() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one").unwrap();
    let store = WorkspaceStore::open(dir.path()).unwrap();
    let first = store
        .create_checkpoint(Some("first".to_string()), None, true)
        .unwrap();
    while current_millis() <= first.created_at {
        thread::sleep(Duration::from_millis(1));
    }
    std::fs::write(dir.path().join("a.txt"), "two").unwrap();
    let second = store
        .create_checkpoint(Some("second".to_string()), None, true)
        .unwrap();
    drop(store);

    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(
        &mut stdin,
        2,
        "shadox.fs_prune",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "keep_last": 1
        }),
    );

    let response = read_json_line(&mut reader);
    let report = &response["result"]["structuredContent"];
    assert_eq!(response["result"]["isError"], false);
    assert_eq!(report["keep_last"], 1);
    assert_eq!(report["retained_checkpoints"][0], second.checkpoint_id);
    assert!(
        report["removed_checkpoints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|checkpoint| checkpoint.as_str() == Some(first.checkpoint_id.as_str()))
    );
    assert_eq!(report["gc"]["removed_objects"], 1);

    call_mcp_tool(
        &mut stdin,
        3,
        "shadox.fs_verify",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy()
        }),
    );
    let verify_response = read_json_line(&mut reader);
    assert_eq!(verify_response["result"]["isError"], false);
    assert_eq!(verify_response["result"]["structuredContent"]["ok"], true);

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_rolls_workspace_back_to_checkpoint() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one").unwrap();
    let store = WorkspaceStore::open(dir.path()).unwrap();
    let checkpoint = store
        .create_checkpoint(Some("base".to_string()), None, true)
        .unwrap();
    std::fs::write(dir.path().join("a.txt"), "two").unwrap();
    std::fs::write(dir.path().join("generated.txt"), "new").unwrap();
    let after = store
        .create_checkpoint(Some("after".to_string()), None, true)
        .unwrap();
    assert_eq!(store.head().unwrap(), Some(after.checkpoint_id));
    drop(store);

    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(
        &mut stdin,
        2,
        "shadox.fs_rollback",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "checkpoint": checkpoint.checkpoint_id.as_str()
        }),
    );

    let response = read_json_line(&mut reader);
    let report = &response["result"]["structuredContent"];
    assert_eq!(response["result"]["isError"], false);
    assert_eq!(report["checkpoint_id"], checkpoint.checkpoint_id);
    assert_eq!(report["restored_files"], 1);
    assert_eq!(report["removed_paths"], 1);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "one"
    );
    assert!(!dir.path().join("generated.txt").exists());

    call_mcp_tool(
        &mut stdin,
        3,
        "shadox.fs_status",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy()
        }),
    );
    let status_response = read_json_line(&mut reader);
    let status = &status_response["result"]["structuredContent"];
    assert_eq!(status_response["result"]["isError"], false);
    assert_eq!(
        status["head"].as_str(),
        Some(checkpoint.checkpoint_id.as_str())
    );
    assert_eq!(status["dirty"], false);

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_replays_run_journal_view() {
    let dir = tempdir().unwrap();
    let view = tempdir().unwrap();
    let prefix_view = tempdir().unwrap();
    let ts_view = tempdir().unwrap();
    let seq_ts_view = tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one").unwrap();
    let run_id = Uuid::new_v4();
    let (store, session, _) = WorkspaceStore::begin_run(dir.path(), run_id).unwrap();
    std::fs::write(dir.path().join("a.txt"), "two").unwrap();
    std::fs::write(dir.path().join("generated.txt"), "new").unwrap();
    store
        .finish_run(session, run_id, true, false, false)
        .unwrap();
    let journal_path = dir
        .path()
        .join(".shadox/fs/journals")
        .join(format!("{run_id}.jsonl"));
    let journal_text = std::fs::read_to_string(&journal_path).unwrap();
    let mut journal_events = journal_text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    journal_events[0]["ts"] = serde_json::json!(10);
    journal_events[1]["ts"] = serde_json::json!(20);
    let journal_text = journal_events
        .iter()
        .map(|event| serde_json::to_string(event).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&journal_path, format!("{journal_text}\n")).unwrap();

    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(
        &mut stdin,
        2,
        "shadox.fs_journal",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": run_id.to_string()
        }),
    );
    let journal_response = read_json_line(&mut reader);
    let events = journal_response["result"]["structuredContent"]
        .as_array()
        .unwrap();
    assert_eq!(journal_response["result"]["isError"], false);
    assert_eq!(events.len(), 2);
    assert!(
        events
            .iter()
            .any(|event| event["op"] == "write_file" && event["path"] == "a.txt")
    );
    assert!(
        events
            .iter()
            .any(|event| event["op"] == "create_file" && event["path"] == "generated.txt")
    );

    call_mcp_tool(
        &mut stdin,
        3,
        "shadox.fs_replay",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": run_id.to_string(),
            "destination": view.path().to_string_lossy(),
            "force": true
        }),
    );

    let response = read_json_line(&mut reader);
    let report = &response["result"]["structuredContent"];
    assert_eq!(response["result"]["isError"], false);
    assert_eq!(report["run_id"], run_id.to_string());
    assert_eq!(report["applied_events"], 2);
    assert!(
        report["checkpoint_id"]
            .as_str()
            .unwrap()
            .ends_with("_replay_all")
    );
    assert_eq!(
        std::fs::read_to_string(view.path().join("a.txt")).unwrap(),
        "two"
    );
    assert_eq!(
        std::fs::read_to_string(view.path().join("generated.txt")).unwrap(),
        "new"
    );

    call_mcp_tool(
        &mut stdin,
        4,
        "shadox.fs_replay",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": run_id.to_string(),
            "destination": prefix_view.path().to_string_lossy(),
            "until_seq": 1,
            "force": true
        }),
    );

    let prefix_response = read_json_line(&mut reader);
    let prefix_report = &prefix_response["result"]["structuredContent"];
    assert_eq!(prefix_response["result"]["isError"], false);
    assert_eq!(prefix_report["run_id"], run_id.to_string());
    assert_eq!(prefix_report["until_seq"], 1);
    assert_eq!(prefix_report["applied_events"], 1);
    assert!(
        prefix_report["checkpoint_id"]
            .as_str()
            .unwrap()
            .ends_with("_replay_1")
    );
    assert_eq!(
        std::fs::read_to_string(prefix_view.path().join("a.txt")).unwrap(),
        "two"
    );
    assert!(!prefix_view.path().join("generated.txt").exists());

    call_mcp_tool(
        &mut stdin,
        5,
        "shadox.fs_replay",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": run_id.to_string(),
            "destination": ts_view.path().to_string_lossy(),
            "until_ts": 10,
            "force": true
        }),
    );

    let ts_response = read_json_line(&mut reader);
    let ts_report = &ts_response["result"]["structuredContent"];
    assert_eq!(ts_response["result"]["isError"], false);
    assert_eq!(ts_report["run_id"], run_id.to_string());
    assert_eq!(ts_report["until_ts"], 10);
    assert_eq!(ts_report["applied_events"], 1);
    assert!(
        ts_report["checkpoint_id"]
            .as_str()
            .unwrap()
            .ends_with("_replay_ts_10")
    );
    assert_eq!(
        std::fs::read_to_string(ts_view.path().join("a.txt")).unwrap(),
        "two"
    );
    assert!(!ts_view.path().join("generated.txt").exists());

    call_mcp_tool(
        &mut stdin,
        6,
        "shadox.fs_replay",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": run_id.to_string(),
            "destination": seq_ts_view.path().to_string_lossy(),
            "until_seq": 1,
            "until_ts": 10,
            "force": true
        }),
    );

    let seq_ts_response = read_json_line(&mut reader);
    let seq_ts_report = &seq_ts_response["result"]["structuredContent"];
    assert_eq!(seq_ts_response["result"]["isError"], false);
    assert_eq!(seq_ts_report["run_id"], run_id.to_string());
    assert_eq!(seq_ts_report["until_seq"], 1);
    assert_eq!(seq_ts_report["until_ts"], 10);
    assert_eq!(seq_ts_report["applied_events"], 1);
    assert!(
        seq_ts_report["checkpoint_id"]
            .as_str()
            .unwrap()
            .ends_with("_replay_1_ts_10")
    );
    assert_eq!(
        std::fs::read_to_string(seq_ts_view.path().join("a.txt")).unwrap(),
        "two"
    );
    assert!(!seq_ts_view.path().join("generated.txt").exists());

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_lists_operation_journal_events() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one").unwrap();
    let run_id = Uuid::new_v4();
    let (recorder, _checkpoint) = WorkspaceOperationRecorder::begin(dir.path(), run_id).unwrap();
    recorder.record_create_file("generated.txt").unwrap();
    recorder.record_write("a.txt", 0, b"two").unwrap();

    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(
        &mut stdin,
        2,
        "shadox.fs_op_journal",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": run_id.to_string()
        }),
    );

    let response = read_json_line(&mut reader);
    let events = response["result"]["structuredContent"].as_array().unwrap();
    assert_eq!(response["result"]["isError"], false);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["seq"], 1);
    assert_eq!(events[0]["op"], "create_file");
    assert_eq!(events[0]["path"], "generated.txt");
    assert_eq!(events[1]["seq"], 2);
    assert_eq!(events[1]["op"], "write");
    assert_eq!(events[1]["path"], "a.txt");
    assert_eq!(events[1]["len"], 3);

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_replays_and_restores_operation_journal() {
    let dir = tempdir().unwrap();
    let view = tempdir().unwrap();
    let base_view = tempdir().unwrap();
    let base_ts_view = tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "hello world").unwrap();
    let store = WorkspaceStore::open(dir.path()).unwrap();
    let base = store
        .create_checkpoint(Some("base".to_string()), None, true)
        .unwrap();
    let run_id = Uuid::new_v4();
    store
        .append_write_operation(run_id, base.checkpoint_id.clone(), "a.txt", 6, b"rust")
        .unwrap();
    drop(store);

    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(
        &mut stdin,
        2,
        "shadox.fs_op_replay",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": run_id.to_string(),
            "destination": view.path().to_string_lossy(),
            "force": true
        }),
    );
    let replay_response = read_json_line(&mut reader);
    let replay = &replay_response["result"]["structuredContent"];
    assert_eq!(replay_response["result"]["isError"], false);
    assert_eq!(replay["run_id"], run_id.to_string());
    assert_eq!(replay["base_checkpoint"], base.checkpoint_id);
    assert_eq!(replay["applied_events"], 1);
    assert_eq!(
        std::fs::read_to_string(view.path().join("a.txt")).unwrap(),
        "hello rustd"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "hello world"
    );

    call_mcp_tool(
        &mut stdin,
        3,
        "shadox.fs_op_replay",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": run_id.to_string(),
            "destination": base_view.path().to_string_lossy(),
            "until_seq": 0,
            "force": true
        }),
    );
    let base_replay_response = read_json_line(&mut reader);
    let base_replay = &base_replay_response["result"]["structuredContent"];
    assert_eq!(base_replay_response["result"]["isError"], false);
    assert_eq!(base_replay["run_id"], run_id.to_string());
    assert_eq!(base_replay["base_checkpoint"], base.checkpoint_id);
    assert_eq!(base_replay["until_seq"], 0);
    assert_eq!(base_replay["applied_events"], 0);
    assert_eq!(
        std::fs::read_to_string(base_view.path().join("a.txt")).unwrap(),
        "hello world"
    );

    call_mcp_tool(
        &mut stdin,
        4,
        "shadox.fs_op_replay",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": run_id.to_string(),
            "destination": base_ts_view.path().to_string_lossy(),
            "until_ts": 0,
            "force": true
        }),
    );
    let base_ts_replay_response = read_json_line(&mut reader);
    let base_ts_replay = &base_ts_replay_response["result"]["structuredContent"];
    assert_eq!(base_ts_replay_response["result"]["isError"], false);
    assert_eq!(base_ts_replay["run_id"], run_id.to_string());
    assert_eq!(base_ts_replay["base_checkpoint"], base.checkpoint_id);
    assert_eq!(base_ts_replay["until_ts"], 0);
    assert_eq!(base_ts_replay["applied_events"], 0);
    assert_eq!(
        std::fs::read_to_string(base_ts_view.path().join("a.txt")).unwrap(),
        "hello world"
    );

    std::fs::write(dir.path().join("a.txt"), "local scratch").unwrap();
    call_mcp_tool(
        &mut stdin,
        5,
        "shadox.fs_op_restore",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": run_id.to_string(),
            "until_ts": 0
        }),
    );
    let restore_base_response = read_json_line(&mut reader);
    let restore_base = &restore_base_response["result"]["structuredContent"];
    assert_eq!(restore_base_response["result"]["isError"], false);
    assert_eq!(restore_base["run_id"], run_id.to_string());
    assert_eq!(restore_base["base_checkpoint"], base.checkpoint_id);
    assert_eq!(restore_base["until_ts"], 0);
    assert_eq!(restore_base["applied_events"], 0);
    assert_eq!(
        restore_base["destination"].as_str().unwrap(),
        dir.path().to_string_lossy()
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "hello world"
    );

    call_mcp_tool(
        &mut stdin,
        6,
        "shadox.fs_status",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy()
        }),
    );
    let base_status_response = read_json_line(&mut reader);
    let base_status = &base_status_response["result"]["structuredContent"];
    assert_eq!(base_status_response["result"]["isError"], false);
    assert_eq!(base_status["head"], base.checkpoint_id);
    assert_eq!(base_status["dirty"], false);
    assert!(base_status["changes"].as_array().unwrap().is_empty());

    std::fs::write(dir.path().join("a.txt"), "local scratch").unwrap();
    call_mcp_tool(
        &mut stdin,
        7,
        "shadox.fs_op_restore",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": run_id.to_string(),
            "until_seq": 1
        }),
    );
    let restore_response = read_json_line(&mut reader);
    let restore = &restore_response["result"]["structuredContent"];
    assert_eq!(restore_response["result"]["isError"], false);
    assert_eq!(restore["run_id"], run_id.to_string());
    assert_eq!(restore["base_checkpoint"], base.checkpoint_id);
    assert_eq!(restore["until_seq"], 1);
    assert_eq!(restore["applied_events"], 1);
    assert_eq!(
        restore["destination"].as_str().unwrap(),
        dir.path().to_string_lossy()
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "hello rustd"
    );

    call_mcp_tool(
        &mut stdin,
        8,
        "shadox.fs_status",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy()
        }),
    );
    let status_response = read_json_line(&mut reader);
    let status = &status_response["result"]["structuredContent"];
    assert_eq!(status_response["result"]["isError"], false);
    assert_eq!(status["head"], base.checkpoint_id);
    assert_eq!(status["dirty"], true);
    let changes = status["changes"].as_array().unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0]["kind"], "modified");
    assert_eq!(changes[0]["path"], "a.txt");

    call_mcp_tool(
        &mut stdin,
        9,
        "shadox.fs_op_journal",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": run_id.to_string()
        }),
    );
    let op_journal_response = read_json_line(&mut reader);
    let events = op_journal_response["result"]["structuredContent"]
        .as_array()
        .unwrap();
    assert_eq!(op_journal_response["result"]["isError"], false);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["op"], "write");
    assert_eq!(events[0]["path"], "a.txt");

    close_mcp(child, stdin);
}

#[test]
fn mcp_stdio_controls_agent_fs_profile() {
    let dir = tempdir().unwrap();
    let run_id = Uuid::new_v4().to_string();
    let mut child = spawn_mcp();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    initialize_mcp(&mut stdin, &mut reader);
    call_mcp_tool(
        &mut stdin,
        2,
        "shadox.fs_fuse_control",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": run_id.clone(),
            "op": "write",
            "delay_ms": 9,
            "error": "enospc"
        }),
    );
    let response = read_json_line(&mut reader);
    let profile = &response["result"]["structuredContent"]["profile"];
    assert_eq!(response["result"]["isError"], false);
    assert_eq!(profile["run_id"], run_id.as_str());
    assert_eq!(profile["op"], "write");
    assert_eq!(profile["delay_ms"], 9);
    assert_eq!(profile["error_errno"], 28);

    call_mcp_tool(
        &mut stdin,
        3,
        "shadox.fs_fuse_control",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": run_id.clone()
        }),
    );
    let status_response = read_json_line(&mut reader);
    assert_eq!(
        status_response["result"]["structuredContent"]["active"],
        true
    );

    call_mcp_tool(
        &mut stdin,
        4,
        "shadox.fs_fuse_control",
        serde_json::json!({
            "workspace": dir.path().to_string_lossy(),
            "run_id": run_id.clone(),
            "clear": true
        }),
    );
    let clear_response = read_json_line(&mut reader);
    assert_eq!(
        clear_response["result"]["structuredContent"]["active"],
        false
    );
    close_mcp(child, stdin);
}

fn content_id(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn current_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn wait_for_child(child: &mut std::process::Child, timeout: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    panic!("child process did not exit within {timeout:?}");
}
