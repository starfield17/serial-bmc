//! Zero-dependency stdio JSON-RPC 2.0 Model Context Protocol (MCP) server for `sbmc`.
//!
//! Exposes core BMC, noisy console, QMP OOB control, and verified file-transfer
//! operations to AI agents over stdin/stdout with zero external dependencies.

use std::io::{BufRead, Write};

use crate::cli;
use crate::json::{parse_json, JsonValue};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const SERVER_NAME: &str = "serial-bmc";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Default, Clone)]
pub struct McpDefaults {
    pub ctrl: Option<String>,
    pub console: Option<String>,
    pub qmp: Option<String>,
}

/// Run the stdio JSON-RPC 2.0 MCP server loop until EOF.
pub fn serve_stdio<R: BufRead, W: Write>(
    mut reader: R,
    mut writer: W,
    defaults: &McpDefaults,
) -> Result<(), String> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| format!("MCP stdin read error: {e}"))?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Support both standard MCP NDJSON and optional LSP-style Content-Length framing.
        let (raw_msg, use_content_length) = if let Some(len_str) = trimmed
            .strip_prefix("Content-Length:")
            .or_else(|| trimmed.strip_prefix("content-length:"))
        {
            let content_len: usize = len_str
                .trim()
                .parse()
                .map_err(|_| format!("invalid Content-Length header: '{trimmed}'"))?;
            // Consume remaining header lines until empty line
            loop {
                line.clear();
                let hn = reader
                    .read_line(&mut line)
                    .map_err(|e| format!("MCP header read error: {e}"))?;
                if hn == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let mut body = vec![0u8; content_len];
            reader
                .read_exact(&mut body)
                .map_err(|e| format!("MCP body read error: {e}"))?;
            let text =
                String::from_utf8(body).map_err(|e| format!("invalid UTF-8 in MCP body: {e}"))?;
            (text, true)
        } else {
            (trimmed.to_string(), false)
        };

        if let Some(reply) = handle_request_str(&raw_msg, defaults) {
            let encoded = reply.to_json_string();
            if use_content_length {
                write!(
                    writer,
                    "Content-Length: {}\r\n\r\n{}",
                    encoded.len(),
                    encoded
                )
                .map_err(|e| format!("MCP stdout write error: {e}"))?;
            } else {
                writeln!(writer, "{encoded}")
                    .map_err(|e| format!("MCP stdout write error: {e}"))?;
            }
            writer
                .flush()
                .map_err(|e| format!("MCP stdout flush error: {e}"))?;
        }
    }
    Ok(())
}

/// Process a single JSON-RPC 2.0 request string. Returns `None` for notifications.
pub fn handle_request_str(raw: &str, defaults: &McpDefaults) -> Option<JsonValue> {
    let msg = match parse_json(raw) {
        Ok(v) => v,
        Err(e) => {
            return Some(jsonrpc_error(
                JsonValue::Null,
                -32700,
                format!("parse error: {e}"),
            ))
        }
    };

    let id = msg.get("id").cloned();
    let method = match msg.get("method").and_then(|v| v.as_str()) {
        Some(m) => m,
        None => {
            return id.map(|req_id| jsonrpc_error(req_id, -32600, "missing method".to_string()));
        }
    };

    // Notifications (no id, or notifications/*) do not receive responses
    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let req_id = id.unwrap();
    let params = msg.get("params");

    match method {
        "initialize" => Some(jsonrpc_ok(
            req_id,
            JsonValue::obj(vec![
                (
                    "protocolVersion",
                    JsonValue::Str(MCP_PROTOCOL_VERSION.into()),
                ),
                (
                    "capabilities",
                    JsonValue::obj(vec![("tools", JsonValue::obj(vec![]))]),
                ),
                (
                    "serverInfo",
                    JsonValue::obj(vec![
                        ("name", JsonValue::Str(SERVER_NAME.into())),
                        ("version", JsonValue::Str(SERVER_VERSION.into())),
                    ]),
                ),
            ]),
        )),
        "ping" => Some(jsonrpc_ok(req_id, JsonValue::obj(vec![]))),
        "tools/list" => Some(jsonrpc_ok(
            req_id,
            JsonValue::obj(vec![("tools", JsonValue::Array(tool_definitions()))]),
        )),
        "tools/call" => Some(handle_tools_call(req_id, params, defaults)),
        other => Some(jsonrpc_error(
            req_id,
            -32601,
            format!("method not found: '{other}'"),
        )),
    }
}

fn jsonrpc_ok(id: JsonValue, result: JsonValue) -> JsonValue {
    JsonValue::obj(vec![
        ("jsonrpc", JsonValue::Str("2.0".into())),
        ("id", id),
        ("result", result),
    ])
}

fn jsonrpc_error(id: JsonValue, code: i64, message: String) -> JsonValue {
    JsonValue::obj(vec![
        ("jsonrpc", JsonValue::Str("2.0".into())),
        ("id", id),
        (
            "error",
            JsonValue::obj(vec![
                ("code", JsonValue::Int(code)),
                ("message", JsonValue::Str(message)),
            ]),
        ),
    ])
}

fn schema_prop(ty: &str, desc: &str) -> JsonValue {
    JsonValue::obj(vec![
        ("type", JsonValue::Str(ty.into())),
        ("description", JsonValue::Str(desc.into())),
    ])
}

fn tool_def(
    name: &str,
    description: &str,
    props: Vec<(&str, JsonValue)>,
    required: &[&str],
) -> JsonValue {
    let mut schema = vec![
        ("type", JsonValue::Str("object".into())),
        ("properties", JsonValue::obj(props)),
        ("additionalProperties", JsonValue::Bool(false)),
    ];
    if !required.is_empty() {
        schema.push((
            "required",
            JsonValue::Array(
                required
                    .iter()
                    .map(|r| JsonValue::Str((*r).to_string()))
                    .collect(),
            ),
        ));
    }
    JsonValue::obj(vec![
        ("name", JsonValue::Str(name.into())),
        ("description", JsonValue::Str(description.into())),
        ("inputSchema", JsonValue::obj(schema)),
    ])
}

pub fn tool_definitions() -> Vec<JsonValue> {
    vec![
        tool_def(
            "sbmc_probe",
            "Send a framed SBMC/1 PING heartbeat over a noisy UART and measure RTT/noise.",
            vec![
                ("ctrl", schema_prop("string", "Framed serial endpoint (default: server --ctrl or $SBMC_CTRL)")),
                ("payload", schema_prop("string", "Echo payload text (default: sbmc-probe)")),
                ("timeout_ms", schema_prop("integer", "Per-attempt timeout in ms (default: 300)")),
                ("retries", schema_prop("integer", "Max ARQ retries (default: 8)")),
            ],
            &[],
        ),
        tool_def(
            "sbmc_send",
            "Send a framed SBMC/1 control command (info, uptime, echo, xfer-info, noise, hang, panic, custom).",
            vec![
                ("cmd", schema_prop("string", "Command string to execute on the target")),
                ("ctrl", schema_prop("string", "Framed serial endpoint (default: server --ctrl or $SBMC_CTRL)")),
                ("timeout_ms", schema_prop("integer", "Per-attempt timeout in ms (default: 400)")),
                ("retries", schema_prop("integer", "Max ARQ retries (default: 8)")),
                ("no_reply", schema_prop("boolean", "Transmit without waiting for RESP")),
            ],
            &["cmd"],
        ),
        tool_def(
            "sbmc_console",
            "Capture raw noisy UART0 console output, optionally waiting for a substring or stripping in-band frames.",
            vec![
                ("console", schema_prop("string", "Raw console endpoint (default: server --console or $SBMC_CONSOLE)")),
                ("duration_ms", schema_prop("integer", "Capture duration in ms (default: 1000)")),
                ("max_bytes", schema_prop("integer", "Max bytes to capture (default: 65536)")),
                ("until", schema_prop("string", "Stop early once substring appears")),
                ("send", schema_prop("string", "Optional raw text to transmit before capturing")),
                ("strip_frames", schema_prop("boolean", "Strip in-band SBMC/1 frames from raw output")),
            ],
            &[],
        ),
        tool_def(
            "sbmc_put",
            "Reliably upload a local file over noisy UART with sliding-window/stop-and-wait ARQ and end-to-end CRC32 + SHA-256 verification.",
            vec![
                ("path", schema_prop("string", "Local file path to upload")),
                ("ctrl", schema_prop("string", "Framed serial endpoint (default: server --ctrl or $SBMC_CTRL)")),
                ("name", schema_prop("string", "Remote filename metadata (default: basename)")),
                ("chunk_size", schema_prop("integer", "Chunk size in 1..=252 bytes (default: 200)")),
                ("window", schema_prop("integer", "Sliding window size in 1..=8 (default: 1)")),
                ("verify", schema_prop("boolean", "Read back full payload and verify exact byte equality")),
                ("timeout_ms", schema_prop("integer", "Per-attempt timeout in ms (default: 400)")),
                ("retries", schema_prop("integer", "Max ARQ retries per chunk (default: 10)")),
            ],
            &["path"],
        ),
        tool_def(
            "sbmc_get",
            "Reliably download the stored target payload over noisy UART with end-to-end CRC32 + SHA-256 verification.",
            vec![
                ("path", schema_prop("string", "Local output file path")),
                ("ctrl", schema_prop("string", "Framed serial endpoint (default: server --ctrl or $SBMC_CTRL)")),
                ("chunk_size", schema_prop("integer", "Chunk size in 1..=252 bytes (default: 200)")),
                ("window", schema_prop("integer", "Sliding window size in 1..=8 (default: 1)")),
                ("timeout_ms", schema_prop("integer", "Per-attempt timeout in ms (default: 400)")),
                ("retries", schema_prop("integer", "Max ARQ retries per chunk (default: 10)")),
            ],
            &["path"],
        ),
        tool_def(
            "sbmc_qmp",
            "Execute Out-of-Band QEMU QMP operations (status, reset, quit, registers, hmc, screendump, raw).",
            vec![
                ("action", schema_prop("string", "QMP action: status | reset | quit | registers | hmc | screendump | raw")),
                ("args", schema_prop("string", "Optional action argument (HMC command, PPM path, or raw JSON object)")),
                ("qmp", schema_prop("string", "QEMU QMP endpoint (default: server --qmp or $SBMC_QMP)")),
                ("timeout_ms", schema_prop("integer", "QMP timeout in ms (default: 2000)")),
            ],
            &["action"],
        ),
        tool_def(
            "sbmc_health",
            "Composite BMC health check across QMP, raw console, and framed UART, with optional OOB QMP --recover.",
            vec![
                ("ctrl", schema_prop("string", "Framed serial endpoint (default: server --ctrl or $SBMC_CTRL)")),
                ("console", schema_prop("string", "Raw console endpoint (default: server --console or $SBMC_CONSOLE)")),
                ("qmp", schema_prop("string", "QEMU QMP endpoint (default: server --qmp or $SBMC_QMP)")),
                ("recover", schema_prop("boolean", "Trigger OOB QMP system_reset and wait for recovery if ctrl is unreachable")),
                ("wait_boot_ms", schema_prop("integer", "Max post-reset recovery wait in ms (default: 5000)")),
                ("console_ms", schema_prop("integer", "Console sampling window in ms (default: 300)")),
                ("timeout_ms", schema_prop("integer", "Per-attempt probe timeout in ms (default: 300)")),
                ("retries", schema_prop("integer", "Max ARQ retries for initial probe (default: 4)")),
            ],
            &[],
        ),
    ]
}

fn get_opt_str<'a>(args: Option<&'a JsonValue>, key: &str) -> Result<Option<&'a str>, String> {
    match args.and_then(|a| a.get(key)) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Str(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(format!("argument '{key}' must be a string")),
    }
}

fn get_opt_int(args: Option<&JsonValue>, key: &str) -> Result<Option<i64>, String> {
    match args.and_then(|a| a.get(key)) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Int(n)) if *n >= 0 => Ok(Some(*n)),
        Some(_) => Err(format!("argument '{key}' must be a non-negative integer")),
    }
}

fn get_opt_bool(args: Option<&JsonValue>, key: &str) -> Result<Option<bool>, String> {
    match args.and_then(|a| a.get(key)) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("argument '{key}' must be a boolean")),
    }
}

fn push_endpoint(
    cli_args: &mut Vec<String>,
    flag: &str,
    explicit: Option<&str>,
    default: Option<&String>,
) {
    if let Some(ep) = explicit {
        cli_args.push(flag.to_string());
        cli_args.push(ep.to_string());
    } else if let Some(ep) = default {
        cli_args.push(flag.to_string());
        cli_args.push(ep.clone());
    }
}

fn handle_tools_call(
    req_id: JsonValue,
    params: Option<&JsonValue>,
    defaults: &McpDefaults,
) -> JsonValue {
    let Some(params) = params else {
        return jsonrpc_error(req_id, -32602, "missing params".to_string());
    };
    let Some(tool_name) = params.get("name").and_then(|v| v.as_str()) else {
        return jsonrpc_error(req_id, -32602, "missing params.name".to_string());
    };
    let args = params.get("arguments");

    let cli_args = match build_cli_args(tool_name, args, defaults) {
        Ok(v) => v,
        Err(msg) => return jsonrpc_error(req_id, -32602, msg),
    };

    let outcome = cli::run(&cli_args);
    let parsed =
        parse_json(&outcome.stdout).unwrap_or_else(|_| JsonValue::Str(outcome.stdout.clone()));
    let is_error =
        outcome.exit_code != 0 || parsed.get("ok").and_then(|v| v.as_bool()) == Some(false);

    jsonrpc_ok(
        req_id,
        JsonValue::obj(vec![
            (
                "content",
                JsonValue::Array(vec![JsonValue::obj(vec![
                    ("type", JsonValue::Str("text".into())),
                    ("text", JsonValue::Str(outcome.stdout)),
                ])]),
            ),
            ("structuredContent", parsed),
            ("isError", JsonValue::Bool(is_error)),
        ]),
    )
}

fn build_cli_args(
    tool_name: &str,
    args: Option<&JsonValue>,
    defaults: &McpDefaults,
) -> Result<Vec<String>, String> {
    let mut out = vec!["--json".to_string()];

    match tool_name {
        "sbmc_probe" => {
            out.push("probe".into());
            push_endpoint(
                &mut out,
                "--ctrl",
                get_opt_str(args, "ctrl")?,
                defaults.ctrl.as_ref(),
            );
            if let Some(p) = get_opt_str(args, "payload")? {
                out.push("--payload".into());
                out.push(p.into());
            }
            if let Some(t) = get_opt_int(args, "timeout_ms")? {
                out.push("--timeout-ms".into());
                out.push(t.to_string());
            }
            if let Some(r) = get_opt_int(args, "retries")? {
                out.push("--retries".into());
                out.push(r.to_string());
            }
        }
        "sbmc_send" => {
            let cmd = get_opt_str(args, "cmd")?.ok_or("sbmc_send requires 'cmd'")?;
            out.push("send".into());
            push_endpoint(
                &mut out,
                "--ctrl",
                get_opt_str(args, "ctrl")?,
                defaults.ctrl.as_ref(),
            );
            if let Some(t) = get_opt_int(args, "timeout_ms")? {
                out.push("--timeout-ms".into());
                out.push(t.to_string());
            }
            if let Some(r) = get_opt_int(args, "retries")? {
                out.push("--retries".into());
                out.push(r.to_string());
            }
            if get_opt_bool(args, "no_reply")?.unwrap_or(false) {
                out.push("--no-reply".into());
            }
            out.push("--".into());
            out.push(cmd.into());
        }
        "sbmc_console" => {
            out.push("console".into());
            push_endpoint(
                &mut out,
                "--console",
                get_opt_str(args, "console")?,
                defaults.console.as_ref(),
            );
            if let Some(d) = get_opt_int(args, "duration_ms")? {
                out.push("--duration-ms".into());
                out.push(d.to_string());
            }
            if let Some(m) = get_opt_int(args, "max_bytes")? {
                out.push("--max-bytes".into());
                out.push(m.to_string());
            }
            if let Some(u) = get_opt_str(args, "until")? {
                out.push("--until".into());
                out.push(u.into());
            }
            if let Some(s) = get_opt_str(args, "send")? {
                out.push("--send".into());
                out.push(s.into());
            }
            if get_opt_bool(args, "strip_frames")?.unwrap_or(false) {
                out.push("--strip-frames".into());
            }
        }
        "sbmc_put" => {
            let path = get_opt_str(args, "path")?.ok_or("sbmc_put requires 'path'")?;
            out.push("put".into());
            push_endpoint(
                &mut out,
                "--ctrl",
                get_opt_str(args, "ctrl")?,
                defaults.ctrl.as_ref(),
            );
            if let Some(n) = get_opt_str(args, "name")? {
                out.push("--name".into());
                out.push(n.into());
            }
            if let Some(c) = get_opt_int(args, "chunk_size")? {
                out.push("--chunk-size".into());
                out.push(c.to_string());
            }
            if let Some(w) = get_opt_int(args, "window")? {
                out.push("--window".into());
                out.push(w.to_string());
            }
            if get_opt_bool(args, "verify")?.unwrap_or(false) {
                out.push("--verify".into());
            }
            if let Some(t) = get_opt_int(args, "timeout_ms")? {
                out.push("--timeout-ms".into());
                out.push(t.to_string());
            }
            if let Some(r) = get_opt_int(args, "retries")? {
                out.push("--retries".into());
                out.push(r.to_string());
            }
            out.push("--".into());
            out.push(path.into());
        }
        "sbmc_get" => {
            let path = get_opt_str(args, "path")?.ok_or("sbmc_get requires 'path'")?;
            out.push("get".into());
            push_endpoint(
                &mut out,
                "--ctrl",
                get_opt_str(args, "ctrl")?,
                defaults.ctrl.as_ref(),
            );
            if let Some(c) = get_opt_int(args, "chunk_size")? {
                out.push("--chunk-size".into());
                out.push(c.to_string());
            }
            if let Some(w) = get_opt_int(args, "window")? {
                out.push("--window".into());
                out.push(w.to_string());
            }
            if let Some(t) = get_opt_int(args, "timeout_ms")? {
                out.push("--timeout-ms".into());
                out.push(t.to_string());
            }
            if let Some(r) = get_opt_int(args, "retries")? {
                out.push("--retries".into());
                out.push(r.to_string());
            }
            out.push("--".into());
            out.push(path.into());
        }
        "sbmc_qmp" => {
            let action = get_opt_str(args, "action")?.ok_or("sbmc_qmp requires 'action'")?;
            out.push("qmp".into());
            push_endpoint(
                &mut out,
                "--qmp",
                get_opt_str(args, "qmp")?,
                defaults.qmp.as_ref(),
            );
            if let Some(t) = get_opt_int(args, "timeout_ms")? {
                out.push("--timeout-ms".into());
                out.push(t.to_string());
            }
            out.push(action.into());
            if let Some(extra) = get_opt_str(args, "args")? {
                out.push(extra.into());
            }
        }
        "sbmc_health" => {
            out.push("health".into());
            push_endpoint(
                &mut out,
                "--ctrl",
                get_opt_str(args, "ctrl")?,
                defaults.ctrl.as_ref(),
            );
            push_endpoint(
                &mut out,
                "--console",
                get_opt_str(args, "console")?,
                defaults.console.as_ref(),
            );
            push_endpoint(
                &mut out,
                "--qmp",
                get_opt_str(args, "qmp")?,
                defaults.qmp.as_ref(),
            );
            if get_opt_bool(args, "recover")?.unwrap_or(false) {
                out.push("--recover".into());
            }
            if let Some(w) = get_opt_int(args, "wait_boot_ms")? {
                out.push("--wait-boot-ms".into());
                out.push(w.to_string());
            }
            if let Some(c) = get_opt_int(args, "console_ms")? {
                out.push("--console-ms".into());
                out.push(c.to_string());
            }
            if let Some(t) = get_opt_int(args, "timeout_ms")? {
                out.push("--timeout-ms".into());
                out.push(t.to_string());
            }
            if let Some(r) = get_opt_int(args, "retries")? {
                out.push("--retries".into());
                out.push(r.to_string());
            }
        }
        other => return Err(format!("unknown tool '{other}'")),
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn mcp_initialize_ping_and_tools_list() {
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"nonexistent\"}\n",
        );
        let mut out = Vec::new();
        serve_stdio(
            Cursor::new(input.as_bytes()),
            &mut out,
            &McpDefaults::default(),
        )
        .unwrap();

        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines.len(),
            4,
            "notification must not produce a reply: {text}"
        );

        let r1 = parse_json(lines[0]).unwrap();
        assert_eq!(r1.get("id").and_then(|v| v.as_i64()), Some(1));
        assert_eq!(
            r1.get("result")
                .and_then(|v| v.get("serverInfo"))
                .and_then(|v| v.get("name"))
                .and_then(|v| v.as_str()),
            Some("serial-bmc")
        );

        let r2 = parse_json(lines[1]).unwrap();
        assert_eq!(r2.get("id").and_then(|v| v.as_i64()), Some(2));
        assert!(r2.get("result").is_some());

        let r3 = parse_json(lines[2]).unwrap();
        let tools = match r3.get("result").and_then(|v| v.get("tools")) {
            Some(JsonValue::Array(arr)) => arr,
            other => panic!("expected tools array, got {other:?}"),
        };
        assert_eq!(tools.len(), 7);
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t.get("name").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(
            names,
            vec![
                "sbmc_probe",
                "sbmc_send",
                "sbmc_console",
                "sbmc_put",
                "sbmc_get",
                "sbmc_qmp",
                "sbmc_health"
            ]
        );

        let r4 = parse_json(lines[3]).unwrap();
        assert_eq!(
            r4.get("error")
                .and_then(|e| e.get("code"))
                .and_then(|c| c.as_i64()),
            Some(-32601)
        );
    }

    #[test]
    fn mcp_content_length_framing_supported() {
        let body = r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#;
        let framed = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
        let mut out = Vec::new();
        serve_stdio(
            Cursor::new(framed.as_bytes()),
            &mut out,
            &McpDefaults::default(),
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("Content-Length: "));
        let (_, json_part) = text.split_once("\r\n\r\n").unwrap();
        let parsed = parse_json(json_part).unwrap();
        assert_eq!(parsed.get("id").and_then(|v| v.as_i64()), Some(7));
    }
}
