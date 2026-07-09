use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

pub fn spawn_mcp() -> Child {
    Command::new(env!("CARGO_BIN_EXE_shadox"))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

pub fn initialize_mcp(stdin: &mut ChildStdin, reader: &mut BufReader<ChildStdout>) {
    write_json_line(
        stdin,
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
    let initialized = read_json_line(reader);
    assert_eq!(initialized["id"], 1);
    assert_eq!(initialized["result"]["protocolVersion"], "2025-11-25");
    assert!(initialized["result"]["capabilities"]["tools"].is_object());
    assert_eq!(initialized["result"]["serverInfo"]["name"], "shadox");
    write_json_line(
        stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    );
}

pub fn call_mcp_tool(stdin: &mut ChildStdin, id: u64, name: &str, arguments: Value) {
    call_mcp_tool_params(
        stdin,
        id,
        serde_json::json!({
            "name": name,
            "arguments": arguments
        }),
    );
}

pub fn call_mcp_tool_params(stdin: &mut ChildStdin, id: u64, params: Value) {
    write_json_line(
        stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": params
        }),
    );
}

#[allow(dead_code)]
pub fn assert_mcp_tool_error(response: &Value, code: &str, tool: Option<&str>, text: &str) {
    assert_eq!(response["result"]["isError"], true);
    assert_eq!(response["result"]["structuredContent"]["schema_version"], 1);
    assert_eq!(
        response["result"]["structuredContent"]["kind"],
        "shadox.tool_error"
    );
    assert_eq!(response["result"]["structuredContent"]["code"], code);
    match tool {
        Some(tool) => assert_eq!(response["result"]["structuredContent"]["tool"], tool),
        None => assert_eq!(response["result"]["structuredContent"]["tool"], Value::Null),
    }
    assert!(
        response["result"]["structuredContent"]["message"]
            .as_str()
            .unwrap()
            .contains(text)
    );
    assert!(
        response["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(text)
    );
}

pub fn close_mcp(mut child: Child, stdin: ChildStdin) {
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

pub fn write_json_line(stdin: &mut ChildStdin, value: Value) {
    writeln!(stdin, "{}", serde_json::to_string(&value).unwrap()).unwrap();
    stdin.flush().unwrap();
}

pub fn read_json_line(reader: &mut BufReader<ChildStdout>) -> Value {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(!line.is_empty(), "expected MCP response line");
    serde_json::from_str(&line).unwrap()
}
