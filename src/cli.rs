//! CLI parser and command dispatcher for `sbmc`.

use std::env;
use std::fs;
use std::io::{BufRead, Write};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use crate::arq::{capture_console, SbmcClient, MAX_XFER_WINDOW};
use crate::inject::{run_inject, InjectConfig, InjectMode};
use crate::json::JsonValue;
use crate::mcp::{self, McpDefaults};
use crate::qmp::QmpClient;
use crate::transport::{default_device_reconnect, Endpoint, SerialStream};
use std::path::PathBuf;

const GLOBAL_HELP: &str = "\
sbmc - Serial-BMC (SBMC/1) noisy-UART multiplexer & Out-of-Band Agent BMC

USAGE:
    sbmc [--json | --text] <SUBCOMMAND> [OPTIONS]

SUBCOMMANDS:
    probe       Send framed PING heartbeat over noisy UART and measure RTT
    send        Send framed control command (info, uptime, echo, xfer-info, noise, hang, panic)
    console     Capture raw noisy console output (optionally stripping in-band frames)
    put         Reliable CRC32 + SHA-256 chunked file upload over framed UART
    get         Reliable CRC32 + SHA-256 chunked file download over framed UART
    transfer    Reliable CRC32 + SHA-256 chunked file transfer (--put or --get)
    qmp         Out-of-Band QEMU QMP control (status, reset, quit, registers, hmc, screendump, raw)
    health      Composite BMC health check (QMP + console + framed UART) with optional --recover
    inject      Bootstrap target-c99 responder onto a virgin Linux target over raw serial console
    mcp         Zero-dependency stdio JSON-RPC 2.0 MCP server exposing BMC & transfer tools

OUTPUT FORMAT:
    --json      Compact single-line JSON output (default; also accepted per subcommand)
    --text      Concise human-readable text output

ENVIRONMENT DEFAULTS:
    SBMC_CTRL         Default --ctrl endpoint (e.g. unix:/tmp/sbmc/uart1.sock or serial:/dev/ttyACM1@115200)
    SBMC_CONSOLE      Default --console endpoint (e.g. unix:/tmp/sbmc/uart0.sock)
    SBMC_QMP          Default --qmp endpoint (e.g. unix:/tmp/sbmc/qmp.sock)
    SBMC_RECONNECT_MS Default USB/PTY reconnect window in ms for serial:/pty: (default: 5000, 0=disable)
    SBMC_FORMAT       Default output format ('json' or 'text'; overridden by --json/--text)

Run `sbmc <SUBCOMMAND> --help` for subcommand options.
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Json,
    Text,
}

impl OutputFormat {
    fn from_env() -> Self {
        match env::var("SBMC_FORMAT").ok().as_deref() {
            Some("text") => OutputFormat::Text,
            _ => OutputFormat::Json,
        }
    }
}

#[derive(Debug)]
pub struct CliOutcome {
    pub exit_code: i32,
    pub stdout: String,
}

impl CliOutcome {
    fn ok(format: OutputFormat, json: JsonValue, text: String) -> Self {
        Self {
            exit_code: 0,
            stdout: match format {
                OutputFormat::Json => json.to_json_string(),
                OutputFormat::Text => text,
            },
        }
    }

    fn err(format: OutputFormat, code: i32, command: &str, msg: impl Into<String>) -> Self {
        let msg = msg.into();
        let stdout = match format {
            OutputFormat::Json => JsonValue::obj(vec![
                ("ok", JsonValue::Bool(false)),
                ("command", JsonValue::Str(command.to_string())),
                ("error", JsonValue::Str(msg)),
            ])
            .to_json_string(),
            OutputFormat::Text => format!("error ({command}): {msg}"),
        };
        Self {
            exit_code: code,
            stdout,
        }
    }

    fn help(text: &str) -> Self {
        Self {
            exit_code: 0,
            stdout: text.to_string(),
        }
    }
}

/// If the command line invokes `sbmc [global flags] mcp [args...]`, return the slice after `mcp`.
pub fn extract_mcp_args(args: &[String]) -> Option<&[String]> {
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" | "--text" => i += 1,
            "mcp" => return Some(&args[i + 1..]),
            _ => return None,
        }
    }
    None
}

/// Execute `sbmc mcp` over caller-provided stdio streams.
pub fn run_mcp<R: BufRead, W: Write>(args: &[String], reader: R, mut writer: W) -> i32 {
    const HELP: &str = "\
USAGE:
    sbmc mcp [--ctrl <addr>] [--console <addr>] [--qmp <addr>]

DESCRIPTION:
    Run a zero-dependency stdio JSON-RPC 2.0 MCP server exposing 7 Serial-BMC tools:
    sbmc_probe, sbmc_send, sbmc_console, sbmc_put, sbmc_get, sbmc_qmp, sbmc_health.

OPTIONS:
    --ctrl <addr>         Default framed serial endpoint for tool calls (fallback: $SBMC_CTRL)
    --console <addr>      Default raw console endpoint for tool calls (fallback: $SBMC_CONSOLE)
    --qmp <addr>          Default QEMU QMP endpoint for tool calls (fallback: $SBMC_QMP)
";
    let mut defaults = McpDefaults::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                let _ = write!(writer, "{HELP}");
                let _ = writer.flush();
                return 0;
            }
            "--ctrl" => match next_val(args, &mut i, "--ctrl") {
                Ok(v) => defaults.ctrl = Some(v.to_string()),
                Err(e) => {
                    let out = CliOutcome::err(OutputFormat::Json, 2, "mcp", e);
                    let _ = writeln!(writer, "{}", out.stdout);
                    return 2;
                }
            },
            "--console" => match next_val(args, &mut i, "--console") {
                Ok(v) => defaults.console = Some(v.to_string()),
                Err(e) => {
                    let out = CliOutcome::err(OutputFormat::Json, 2, "mcp", e);
                    let _ = writeln!(writer, "{}", out.stdout);
                    return 2;
                }
            },
            "--qmp" => match next_val(args, &mut i, "--qmp") {
                Ok(v) => defaults.qmp = Some(v.to_string()),
                Err(e) => {
                    let out = CliOutcome::err(OutputFormat::Json, 2, "mcp", e);
                    let _ = writeln!(writer, "{}", out.stdout);
                    return 2;
                }
            },
            other => {
                let out = CliOutcome::err(
                    OutputFormat::Json,
                    2,
                    "mcp",
                    format!("unknown option '{other}'"),
                );
                let _ = writeln!(writer, "{}", out.stdout);
                return 2;
            }
        }
        i += 1;
    }

    match mcp::serve_stdio(reader, writer, &defaults) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("sbmc mcp error: {e}");
            1
        }
    }
}

pub fn run(args: &[String]) -> CliOutcome {
    let mut format = OutputFormat::from_env();
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--json" => {
                format = OutputFormat::Json;
                idx += 1;
            }
            "--text" => {
                format = OutputFormat::Text;
                idx += 1;
            }
            _ => break,
        }
    }

    if idx >= args.len() || matches!(args[idx].as_str(), "-h" | "--help" | "help") {
        return CliOutcome::help(GLOBAL_HELP);
    }

    let sub = args[idx].as_str();
    let rest = &args[idx + 1..];

    match sub {
        "probe" => cmd_probe(rest, format),
        "send" => cmd_send(rest, format),
        "console" => cmd_console(rest, format),
        "put" => cmd_put(rest, format),
        "get" => cmd_get(rest, format),
        "transfer" => cmd_transfer(rest, format),
        "qmp" => cmd_qmp(rest, format),
        "health" => cmd_health(rest, format),
        "inject" => cmd_inject(rest, format),
        "mcp" => {
            if rest.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
                let mut buf = Vec::new();
                let _ = run_mcp(rest, std::io::Cursor::new(&[][..]), &mut buf);
                CliOutcome::help(&String::from_utf8_lossy(&buf))
            } else {
                CliOutcome::err(
                    format,
                    2,
                    "mcp",
                    "invoke `sbmc mcp` via the binary entrypoint for stdio JSON-RPC",
                )
            }
        }
        other => CliOutcome::err(
            format,
            2,
            "cli",
            format!("unknown subcommand '{other}' (run `sbmc --help`)"),
        ),
    }
}

fn next_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    *i += 1;
    args.get(*i)
        .map(|s| s.as_str())
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn parse_u64_flag(args: &[String], i: &mut usize, flag: &str) -> Result<u64, String> {
    let raw = next_val(args, i, flag)?;
    raw.parse::<u64>()
        .map_err(|_| format!("invalid integer for {flag}: '{raw}'"))
}

fn parse_u32_flag(args: &[String], i: &mut usize, flag: &str) -> Result<u32, String> {
    let raw = next_val(args, i, flag)?;
    raw.parse::<u32>()
        .map_err(|_| format!("invalid integer for {flag}: '{raw}'"))
}

fn parse_usize_flag(args: &[String], i: &mut usize, flag: &str) -> Result<usize, String> {
    let raw = next_val(args, i, flag)?;
    raw.parse::<usize>()
        .map_err(|_| format!("invalid integer for {flag}: '{raw}'"))
}

fn resolve_endpoint(
    explicit: Option<String>,
    env_key: &str,
    flag_name: &str,
) -> Result<Endpoint, String> {
    let raw = explicit
        .or_else(|| env::var(env_key).ok().filter(|v| !v.trim().is_empty()))
        .ok_or_else(|| format!("missing {flag_name} (or env {env_key})"))?;
    Endpoint::parse(&raw)
}

fn resolve_reconnect(explicit: Option<u64>) -> Duration {
    explicit
        .map(Duration::from_millis)
        .unwrap_or_else(default_device_reconnect)
}

fn cmd_probe(args: &[String], mut format: OutputFormat) -> CliOutcome {
    const HELP: &str = "\
USAGE:
    sbmc probe [--ctrl <addr>] [--payload <text>] [--timeout-ms <ms>] [--retries <n>] [--reconnect-ms <ms>] [--json | --text]

OPTIONS:
    --ctrl <addr>         Framed serial endpoint (default: $SBMC_CTRL)
    --payload <text>      Ping echo payload (default: sbmc-probe)
    --timeout-ms <ms>     Per-attempt timeout in ms (default: 300)
    --retries <n>         Max ARQ retries after first attempt (default: 8)
    --reconnect-ms <ms>   USB/PTY reconnect window in ms for serial:/pty: (default: 5000, 0=disable)
    --json                Structured JSON output (default)
    --text                Concise human-readable output
";
    let mut ctrl = None;
    let mut payload = "sbmc-probe".to_string();
    let mut timeout_ms = 300u64;
    let mut retries = 8u32;
    let mut reconnect_ms: Option<u64> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return CliOutcome::help(HELP),
            "--json" => format = OutputFormat::Json,
            "--text" => format = OutputFormat::Text,
            "--ctrl" => match next_val(args, &mut i, "--ctrl") {
                Ok(v) => ctrl = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "probe", e),
            },
            "--payload" => match next_val(args, &mut i, "--payload") {
                Ok(v) => payload = v.to_string(),
                Err(e) => return CliOutcome::err(format, 2, "probe", e),
            },
            "--timeout-ms" => match parse_u64_flag(args, &mut i, "--timeout-ms") {
                Ok(v) => timeout_ms = v,
                Err(e) => return CliOutcome::err(format, 2, "probe", e),
            },
            "--retries" => match parse_u32_flag(args, &mut i, "--retries") {
                Ok(v) => retries = v,
                Err(e) => return CliOutcome::err(format, 2, "probe", e),
            },
            "--reconnect-ms" => match parse_u64_flag(args, &mut i, "--reconnect-ms") {
                Ok(v) => reconnect_ms = Some(v),
                Err(e) => return CliOutcome::err(format, 2, "probe", e),
            },
            other => {
                return CliOutcome::err(format, 2, "probe", format!("unknown option '{other}'"))
            }
        }
        i += 1;
    }

    let ep = match resolve_endpoint(ctrl, "SBMC_CTRL", "--ctrl") {
        Ok(ep) => ep,
        Err(e) => return CliOutcome::err(format, 2, "probe", e),
    };
    let timeout = Duration::from_millis(timeout_ms.max(10));
    let stream =
        match SerialStream::connect_with_reconnect(&ep, timeout, resolve_reconnect(reconnect_ms)) {
            Ok(s) => s,
            Err(e) => return CliOutcome::err(format, 1, "probe", format!("connect failed: {e}")),
        };

    let mut client = SbmcClient::new(stream);
    match client.probe(&payload, timeout, retries) {
        Ok(res) => {
            let text = format!(
                "probe ok seq={} rtt={}ms attempts={} noise={}B bad_frames={} reconnects={} payload={}",
                res.seq, res.rtt_ms, res.attempts, res.noise_bytes, res.bad_frames, res.reconnects, res.payload
            );
            CliOutcome::ok(
                format,
                JsonValue::obj(vec![
                    ("ok", JsonValue::Bool(true)),
                    ("command", JsonValue::Str("probe".into())),
                    ("seq", JsonValue::Int(res.seq as i64)),
                    ("attempts", JsonValue::Int(res.attempts as i64)),
                    ("rtt_ms", JsonValue::Int(res.rtt_ms as i64)),
                    ("payload", JsonValue::Str(res.payload)),
                    ("noise_bytes", JsonValue::Int(res.noise_bytes as i64)),
                    ("bad_frames", JsonValue::Int(res.bad_frames as i64)),
                    ("reconnects", JsonValue::Int(res.reconnects as i64)),
                ]),
                text,
            )
        }
        Err(e) => CliOutcome::err(format, 1, "probe", e),
    }
}

fn cmd_send(args: &[String], mut format: OutputFormat) -> CliOutcome {
    const HELP: &str = "\
USAGE:
    sbmc send [--ctrl <addr>] [--timeout-ms <ms>] [--retries <n>] [--reconnect-ms <ms>] [--no-reply] [--json | --text] <cmd...>

OPTIONS:
    --ctrl <addr>         Framed serial endpoint (default: $SBMC_CTRL)
    --timeout-ms <ms>     Per-attempt timeout in ms (default: 400)
    --retries <n>         Max ARQ retries after first attempt (default: 8)
    --reconnect-ms <ms>   USB/PTY reconnect window in ms for serial:/pty: (default: 5000, 0=disable)
    --no-reply            Transmit command frame without waiting for RESP
    --json                Structured JSON output (default)
    --text                Concise human-readable output
";
    let mut ctrl = None;
    let mut timeout_ms = 400u64;
    let mut retries = 8u32;
    let mut reconnect_ms: Option<u64> = None;
    let mut no_reply = false;
    let mut positional: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" if positional.is_empty() => return CliOutcome::help(HELP),
            "--json" if positional.is_empty() => format = OutputFormat::Json,
            "--text" if positional.is_empty() => format = OutputFormat::Text,
            "--ctrl" if positional.is_empty() => match next_val(args, &mut i, "--ctrl") {
                Ok(v) => ctrl = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "send", e),
            },
            "--timeout-ms" if positional.is_empty() => {
                match parse_u64_flag(args, &mut i, "--timeout-ms") {
                    Ok(v) => timeout_ms = v,
                    Err(e) => return CliOutcome::err(format, 2, "send", e),
                }
            }
            "--retries" if positional.is_empty() => {
                match parse_u32_flag(args, &mut i, "--retries") {
                    Ok(v) => retries = v,
                    Err(e) => return CliOutcome::err(format, 2, "send", e),
                }
            }
            "--reconnect-ms" if positional.is_empty() => {
                match parse_u64_flag(args, &mut i, "--reconnect-ms") {
                    Ok(v) => reconnect_ms = Some(v),
                    Err(e) => return CliOutcome::err(format, 2, "send", e),
                }
            }
            "--no-reply" if positional.is_empty() => no_reply = true,
            "--" => {
                positional.extend(args[i + 1..].iter().cloned());
                break;
            }
            other if positional.is_empty() && other.starts_with('-') => {
                return CliOutcome::err(format, 2, "send", format!("unknown option '{other}'"));
            }
            other => positional.push(other.to_string()),
        }
        i += 1;
    }

    if positional.is_empty() {
        return CliOutcome::err(
            format,
            2,
            "send",
            "missing command string (e.g. `sbmc send info`)",
        );
    }
    let cmd_str = positional.join(" ");

    let ep = match resolve_endpoint(ctrl, "SBMC_CTRL", "--ctrl") {
        Ok(ep) => ep,
        Err(e) => return CliOutcome::err(format, 2, "send", e),
    };
    let timeout = Duration::from_millis(timeout_ms.max(10));
    let stream =
        match SerialStream::connect_with_reconnect(&ep, timeout, resolve_reconnect(reconnect_ms)) {
            Ok(s) => s,
            Err(e) => return CliOutcome::err(format, 1, "send", format!("connect failed: {e}")),
        };

    let mut client = SbmcClient::new(stream);
    match client.send_cmd(&cmd_str, timeout, retries, no_reply) {
        Ok(res) => {
            let text = if res.response.is_empty() {
                format!("send ok cmd='{}' seq={}", res.cmd, res.seq)
            } else {
                res.response.clone()
            };
            CliOutcome::ok(
                format,
                JsonValue::obj(vec![
                    ("ok", JsonValue::Bool(true)),
                    ("command", JsonValue::Str("send".into())),
                    ("cmd", JsonValue::Str(res.cmd)),
                    ("seq", JsonValue::Int(res.seq as i64)),
                    ("attempts", JsonValue::Int(res.attempts as i64)),
                    ("rtt_ms", JsonValue::Int(res.rtt_ms as i64)),
                    ("response", JsonValue::Str(res.response)),
                    ("is_error", JsonValue::Bool(res.is_error)),
                    ("noise_bytes", JsonValue::Int(res.noise_bytes as i64)),
                    ("bad_frames", JsonValue::Int(res.bad_frames as i64)),
                    ("reconnects", JsonValue::Int(res.reconnects as i64)),
                ]),
                text,
            )
        }
        Err(e) => CliOutcome::err(format, 1, "send", e),
    }
}

fn cmd_console(args: &[String], mut format: OutputFormat) -> CliOutcome {
    const HELP: &str = "\
USAGE:
    sbmc console [--console <addr>] [--duration-ms <ms>] [--max-bytes <n>] [--until <substr>] [--send <text>] [--strip-frames] [--reconnect-ms <ms>] [--json | --text]

OPTIONS:
    --console <addr>      Raw console endpoint (default: $SBMC_CONSOLE)
    --duration-ms <ms>    Capture duration in ms (default: 1000)
    --max-bytes <n>       Maximum bytes to capture (default: 65536)
    --until <substr>      Stop early once substring appears in captured output
    --send <text>         Optional raw text to transmit before capturing
    --strip-frames        Strip valid in-band SBMC/1 frames from raw console output
    --reconnect-ms <ms>   USB/PTY reconnect window in ms for serial:/pty: (default: 5000, 0=disable)
    --json                Structured JSON output (default)
    --text                Raw captured console text
";
    let mut console_ep = None;
    let mut duration_ms = 1000u64;
    let mut max_bytes = 65536usize;
    let mut until: Option<String> = None;
    let mut send_text: Option<String> = None;
    let mut strip_frames = false;
    let mut reconnect_ms: Option<u64> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return CliOutcome::help(HELP),
            "--json" => format = OutputFormat::Json,
            "--text" => format = OutputFormat::Text,
            "--console" => match next_val(args, &mut i, "--console") {
                Ok(v) => console_ep = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "console", e),
            },
            "--duration-ms" => match parse_u64_flag(args, &mut i, "--duration-ms") {
                Ok(v) => duration_ms = v,
                Err(e) => return CliOutcome::err(format, 2, "console", e),
            },
            "--max-bytes" => match parse_usize_flag(args, &mut i, "--max-bytes") {
                Ok(v) => max_bytes = v,
                Err(e) => return CliOutcome::err(format, 2, "console", e),
            },
            "--until" => match next_val(args, &mut i, "--until") {
                Ok(v) => until = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "console", e),
            },
            "--send" => match next_val(args, &mut i, "--send") {
                Ok(v) => send_text = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "console", e),
            },
            "--strip-frames" => strip_frames = true,
            "--reconnect-ms" => match parse_u64_flag(args, &mut i, "--reconnect-ms") {
                Ok(v) => reconnect_ms = Some(v),
                Err(e) => return CliOutcome::err(format, 2, "console", e),
            },
            other => {
                return CliOutcome::err(format, 2, "console", format!("unknown option '{other}'"))
            }
        }
        i += 1;
    }

    let ep = match resolve_endpoint(console_ep, "SBMC_CONSOLE", "--console") {
        Ok(ep) => ep,
        Err(e) => return CliOutcome::err(format, 2, "console", e),
    };
    let dur = Duration::from_millis(duration_ms.max(10));
    let mut stream = match SerialStream::connect_with_reconnect(
        &ep,
        dur.min(Duration::from_secs(2)),
        resolve_reconnect(reconnect_ms),
    ) {
        Ok(s) => s,
        Err(e) => return CliOutcome::err(format, 1, "console", format!("connect failed: {e}")),
    };

    match capture_console(
        &mut stream,
        dur,
        max_bytes,
        until.as_deref(),
        send_text.as_deref(),
        strip_frames,
    ) {
        Ok(res) => {
            let text = res.text.clone();
            CliOutcome::ok(
                format,
                JsonValue::obj(vec![
                    ("ok", JsonValue::Bool(true)),
                    ("command", JsonValue::Str("console".into())),
                    ("bytes", JsonValue::Int(res.bytes as i64)),
                    ("matched", JsonValue::Bool(res.matched)),
                    (
                        "frames_stripped",
                        JsonValue::Int(res.frames_stripped as i64),
                    ),
                    ("text", JsonValue::Str(res.text)),
                ]),
                text,
            )
        }
        Err(e) => CliOutcome::err(format, 1, "console", e),
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_put(
    command_name: &str,
    format: OutputFormat,
    ctrl: Option<String>,
    local_path: &str,
    remote_name: Option<String>,
    chunk_size: usize,
    window: usize,
    verify: bool,
    timeout_ms: u64,
    retries: u32,
    reconnect_ms: Option<u64>,
) -> CliOutcome {
    if window == 0 || window > MAX_XFER_WINDOW {
        return CliOutcome::err(
            format,
            2,
            command_name,
            format!("--window must be in 1..={MAX_XFER_WINDOW}"),
        );
    }
    let ep = match resolve_endpoint(ctrl, "SBMC_CTRL", "--ctrl") {
        Ok(ep) => ep,
        Err(e) => return CliOutcome::err(format, 2, command_name, e),
    };
    let data = match fs::read(local_path) {
        Ok(d) => d,
        Err(e) => {
            return CliOutcome::err(
                format,
                1,
                command_name,
                format!("failed to read '{local_path}': {e}"),
            )
        }
    };
    let name = remote_name.unwrap_or_else(|| {
        Path::new(local_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("payload.bin")
            .to_string()
    });
    let timeout = Duration::from_millis(timeout_ms.max(10));
    let stream =
        match SerialStream::connect_with_reconnect(&ep, timeout, resolve_reconnect(reconnect_ms)) {
            Ok(s) => s,
            Err(e) => {
                return CliOutcome::err(format, 1, command_name, format!("connect failed: {e}"))
            }
        };
    let mut client = SbmcClient::new(stream);
    match client.transfer_put_windowed(&name, &data, chunk_size, window, verify, timeout, retries) {
        Ok(res) => {
            let text = format!(
                "put ok name={} bytes={} crc32=0x{:08x} sha256={} chunks={} window={} retries={} reconnects={} verified={} elapsed={}ms",
                res.name,
                res.bytes,
                res.crc32,
                res.sha256,
                res.chunks,
                res.window,
                res.retries,
                res.reconnects,
                res.verified,
                res.elapsed_ms
            );
            CliOutcome::ok(
                format,
                JsonValue::obj(vec![
                    ("ok", JsonValue::Bool(true)),
                    ("command", JsonValue::Str(command_name.into())),
                    ("direction", JsonValue::Str(res.direction)),
                    ("name", JsonValue::Str(res.name)),
                    ("bytes", JsonValue::Int(res.bytes as i64)),
                    ("crc32", JsonValue::Str(format!("0x{:08x}", res.crc32))),
                    ("sha256", JsonValue::Str(res.sha256)),
                    ("chunks", JsonValue::Int(res.chunks as i64)),
                    ("window", JsonValue::Int(res.window as i64)),
                    ("retries", JsonValue::Int(res.retries as i64)),
                    ("verified", JsonValue::Bool(res.verified)),
                    ("noise_bytes", JsonValue::Int(res.noise_bytes as i64)),
                    ("bad_frames", JsonValue::Int(res.bad_frames as i64)),
                    ("reconnects", JsonValue::Int(res.reconnects as i64)),
                    ("elapsed_ms", JsonValue::Int(res.elapsed_ms as i64)),
                ]),
                text,
            )
        }
        Err(e) => CliOutcome::err(format, 1, command_name, e),
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_get(
    command_name: &str,
    format: OutputFormat,
    ctrl: Option<String>,
    out_path: &str,
    chunk_size: usize,
    window: usize,
    timeout_ms: u64,
    retries: u32,
    reconnect_ms: Option<u64>,
) -> CliOutcome {
    if window == 0 || window > MAX_XFER_WINDOW {
        return CliOutcome::err(
            format,
            2,
            command_name,
            format!("--window must be in 1..={MAX_XFER_WINDOW}"),
        );
    }
    let ep = match resolve_endpoint(ctrl, "SBMC_CTRL", "--ctrl") {
        Ok(ep) => ep,
        Err(e) => return CliOutcome::err(format, 2, command_name, e),
    };
    let timeout = Duration::from_millis(timeout_ms.max(10));
    let stream =
        match SerialStream::connect_with_reconnect(&ep, timeout, resolve_reconnect(reconnect_ms)) {
            Ok(s) => s,
            Err(e) => {
                return CliOutcome::err(format, 1, command_name, format!("connect failed: {e}"))
            }
        };
    let mut client = SbmcClient::new(stream);
    match client.transfer_get_windowed(chunk_size, window, timeout, retries) {
        Ok((data, res)) => {
            if let Err(e) = fs::write(out_path, &data) {
                return CliOutcome::err(
                    format,
                    1,
                    command_name,
                    format!("failed to write '{out_path}': {e}"),
                );
            }
            let text = format!(
                "get ok path={} remote={} bytes={} crc32=0x{:08x} sha256={} chunks={} window={} retries={} reconnects={} verified={} elapsed={}ms",
                out_path,
                res.name,
                res.bytes,
                res.crc32,
                res.sha256,
                res.chunks,
                res.window,
                res.retries,
                res.reconnects,
                res.verified,
                res.elapsed_ms
            );
            CliOutcome::ok(
                format,
                JsonValue::obj(vec![
                    ("ok", JsonValue::Bool(true)),
                    ("command", JsonValue::Str(command_name.into())),
                    ("direction", JsonValue::Str(res.direction)),
                    ("name", JsonValue::Str(out_path.to_string())),
                    ("remote_name", JsonValue::Str(res.name)),
                    ("bytes", JsonValue::Int(res.bytes as i64)),
                    ("crc32", JsonValue::Str(format!("0x{:08x}", res.crc32))),
                    ("sha256", JsonValue::Str(res.sha256)),
                    ("chunks", JsonValue::Int(res.chunks as i64)),
                    ("window", JsonValue::Int(res.window as i64)),
                    ("retries", JsonValue::Int(res.retries as i64)),
                    ("verified", JsonValue::Bool(res.verified)),
                    ("noise_bytes", JsonValue::Int(res.noise_bytes as i64)),
                    ("bad_frames", JsonValue::Int(res.bad_frames as i64)),
                    ("reconnects", JsonValue::Int(res.reconnects as i64)),
                    ("elapsed_ms", JsonValue::Int(res.elapsed_ms as i64)),
                ]),
                text,
            )
        }
        Err(e) => CliOutcome::err(format, 1, command_name, e),
    }
}

fn cmd_put(args: &[String], mut format: OutputFormat) -> CliOutcome {
    const HELP: &str = "\
USAGE:
    sbmc put [--ctrl <addr>] [--name <remote-name>] [--chunk-size <n>] [--window <n>] [--verify] [--timeout-ms <ms>] [--retries <n>] [--reconnect-ms <ms>] [--json | --text] <local-path>

OPTIONS:
    --ctrl <addr>         Framed serial endpoint (default: $SBMC_CTRL)
    --name <name>         Remote filename metadata (default: basename)
    --chunk-size <n>      Chunk payload size in 1..=252 (default: 200)
    --window <n>          Selective-repeat sliding window size in 1..=8 (default: 1)
    --verify              After upload, read back full payload and verify exact equality
    --timeout-ms <ms>     Per-attempt timeout in ms (default: 400)
    --retries <n>         Max ARQ retries per chunk (default: 10)
    --reconnect-ms <ms>   USB/PTY reconnect window in ms for serial:/pty: (default: 5000, 0=disable)
    --json                Structured JSON output (default)
    --text                Concise human-readable output
";
    let mut ctrl = None;
    let mut local_path: Option<String> = None;
    let mut remote_name: Option<String> = None;
    let mut chunk_size = 200usize;
    let mut window = 1usize;
    let mut verify = false;
    let mut timeout_ms = 400u64;
    let mut retries = 10u32;
    let mut reconnect_ms: Option<u64> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return CliOutcome::help(HELP),
            "--json" => format = OutputFormat::Json,
            "--text" => format = OutputFormat::Text,
            "--ctrl" => match next_val(args, &mut i, "--ctrl") {
                Ok(v) => ctrl = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "put", e),
            },
            "--put" => match next_val(args, &mut i, "--put") {
                Ok(v) => local_path = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "put", e),
            },
            "--name" => match next_val(args, &mut i, "--name") {
                Ok(v) => remote_name = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "put", e),
            },
            "--chunk-size" => match parse_usize_flag(args, &mut i, "--chunk-size") {
                Ok(v) => chunk_size = v,
                Err(e) => return CliOutcome::err(format, 2, "put", e),
            },
            "--window" => match parse_usize_flag(args, &mut i, "--window") {
                Ok(v) => window = v,
                Err(e) => return CliOutcome::err(format, 2, "put", e),
            },
            "--verify" => verify = true,
            "--timeout-ms" => match parse_u64_flag(args, &mut i, "--timeout-ms") {
                Ok(v) => timeout_ms = v,
                Err(e) => return CliOutcome::err(format, 2, "put", e),
            },
            "--retries" => match parse_u32_flag(args, &mut i, "--retries") {
                Ok(v) => retries = v,
                Err(e) => return CliOutcome::err(format, 2, "put", e),
            },
            "--reconnect-ms" => match parse_u64_flag(args, &mut i, "--reconnect-ms") {
                Ok(v) => reconnect_ms = Some(v),
                Err(e) => return CliOutcome::err(format, 2, "put", e),
            },
            "--" => {
                if let Some(p) = args.get(i + 1) {
                    local_path = Some(p.clone());
                }
                break;
            }
            other if other.starts_with('-') => {
                return CliOutcome::err(format, 2, "put", format!("unknown option '{other}'"));
            }
            other => {
                if local_path.is_some() {
                    return CliOutcome::err(
                        format,
                        2,
                        "put",
                        format!("unexpected extra argument '{other}'"),
                    );
                }
                local_path = Some(other.to_string());
            }
        }
        i += 1;
    }

    let Some(path) = local_path else {
        return CliOutcome::err(format, 2, "put", "missing <local-path>");
    };

    execute_put(
        "put",
        format,
        ctrl,
        &path,
        remote_name,
        chunk_size,
        window,
        verify,
        timeout_ms,
        retries,
        reconnect_ms,
    )
}

fn cmd_get(args: &[String], mut format: OutputFormat) -> CliOutcome {
    const HELP: &str = "\
USAGE:
    sbmc get [--ctrl <addr>] [--chunk-size <n>] [--window <n>] [--timeout-ms <ms>] [--retries <n>] [--reconnect-ms <ms>] [--json | --text] <local-path>

OPTIONS:
    --ctrl <addr>         Framed serial endpoint (default: $SBMC_CTRL)
    --chunk-size <n>      Chunk payload size in 1..=252 (default: 200)
    --window <n>          Selective-repeat sliding window size in 1..=8 (default: 1)
    --timeout-ms <ms>     Per-attempt timeout in ms (default: 400)
    --retries <n>         Max ARQ retries per chunk (default: 10)
    --reconnect-ms <ms>   USB/PTY reconnect window in ms for serial:/pty: (default: 5000, 0=disable)
    --json                Structured JSON output (default)
    --text                Concise human-readable output
";
    let mut ctrl = None;
    let mut out_path: Option<String> = None;
    let mut chunk_size = 200usize;
    let mut window = 1usize;
    let mut timeout_ms = 400u64;
    let mut retries = 10u32;
    let mut reconnect_ms: Option<u64> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return CliOutcome::help(HELP),
            "--json" => format = OutputFormat::Json,
            "--text" => format = OutputFormat::Text,
            "--ctrl" => match next_val(args, &mut i, "--ctrl") {
                Ok(v) => ctrl = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "get", e),
            },
            "--get" => match next_val(args, &mut i, "--get") {
                Ok(v) => out_path = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "get", e),
            },
            "--chunk-size" => match parse_usize_flag(args, &mut i, "--chunk-size") {
                Ok(v) => chunk_size = v,
                Err(e) => return CliOutcome::err(format, 2, "get", e),
            },
            "--window" => match parse_usize_flag(args, &mut i, "--window") {
                Ok(v) => window = v,
                Err(e) => return CliOutcome::err(format, 2, "get", e),
            },
            "--timeout-ms" => match parse_u64_flag(args, &mut i, "--timeout-ms") {
                Ok(v) => timeout_ms = v,
                Err(e) => return CliOutcome::err(format, 2, "get", e),
            },
            "--retries" => match parse_u32_flag(args, &mut i, "--retries") {
                Ok(v) => retries = v,
                Err(e) => return CliOutcome::err(format, 2, "get", e),
            },
            "--reconnect-ms" => match parse_u64_flag(args, &mut i, "--reconnect-ms") {
                Ok(v) => reconnect_ms = Some(v),
                Err(e) => return CliOutcome::err(format, 2, "get", e),
            },
            "--" => {
                if let Some(p) = args.get(i + 1) {
                    out_path = Some(p.clone());
                }
                break;
            }
            other if other.starts_with('-') => {
                return CliOutcome::err(format, 2, "get", format!("unknown option '{other}'"));
            }
            other => {
                if out_path.is_some() {
                    return CliOutcome::err(
                        format,
                        2,
                        "get",
                        format!("unexpected extra argument '{other}'"),
                    );
                }
                out_path = Some(other.to_string());
            }
        }
        i += 1;
    }

    let Some(path) = out_path else {
        return CliOutcome::err(format, 2, "get", "missing <local-path>");
    };

    execute_get(
        "get",
        format,
        ctrl,
        &path,
        chunk_size,
        window,
        timeout_ms,
        retries,
        reconnect_ms,
    )
}

fn cmd_transfer(args: &[String], mut format: OutputFormat) -> CliOutcome {
    const HELP: &str = "\
USAGE:
    sbmc transfer [--ctrl <addr>] (--put <local-path> | --get <local-path>) [--name <remote-name>] [--chunk-size <n>] [--window <n>] [--verify] [--timeout-ms <ms>] [--retries <n>] [--reconnect-ms <ms>] [--json | --text]

OPTIONS:
    --ctrl <addr>         Framed serial endpoint (default: $SBMC_CTRL)
    --put <path>          Upload local file to target
    --get <path>          Download stored file from target into local file
    --name <name>         Remote filename metadata for --put (default: basename)
    --chunk-size <n>      Chunk payload size in 1..=252 (default: 200)
    --window <n>          Selective-repeat sliding window size in 1..=8 (default: 1)
    --verify              After --put, read back full payload and verify byte equality
    --timeout-ms <ms>     Per-attempt timeout in ms (default: 400)
    --retries <n>         Max ARQ retries per frame (default: 10)
    --reconnect-ms <ms>   USB/PTY reconnect window in ms for serial:/pty: (default: 5000, 0=disable)
    --json                Structured JSON output (default)
    --text                Concise human-readable output
";
    let mut ctrl = None;
    let mut put_path: Option<String> = None;
    let mut get_path: Option<String> = None;
    let mut remote_name: Option<String> = None;
    let mut chunk_size = 200usize;
    let mut window = 1usize;
    let mut verify = false;
    let mut timeout_ms = 400u64;
    let mut retries = 10u32;
    let mut reconnect_ms: Option<u64> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return CliOutcome::help(HELP),
            "--json" => format = OutputFormat::Json,
            "--text" => format = OutputFormat::Text,
            "--ctrl" => match next_val(args, &mut i, "--ctrl") {
                Ok(v) => ctrl = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "transfer", e),
            },
            "--put" => match next_val(args, &mut i, "--put") {
                Ok(v) => put_path = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "transfer", e),
            },
            "--get" => match next_val(args, &mut i, "--get") {
                Ok(v) => get_path = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "transfer", e),
            },
            "--name" => match next_val(args, &mut i, "--name") {
                Ok(v) => remote_name = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "transfer", e),
            },
            "--chunk-size" => match parse_usize_flag(args, &mut i, "--chunk-size") {
                Ok(v) => chunk_size = v,
                Err(e) => return CliOutcome::err(format, 2, "transfer", e),
            },
            "--window" => match parse_usize_flag(args, &mut i, "--window") {
                Ok(v) => window = v,
                Err(e) => return CliOutcome::err(format, 2, "transfer", e),
            },
            "--verify" => verify = true,
            "--timeout-ms" => match parse_u64_flag(args, &mut i, "--timeout-ms") {
                Ok(v) => timeout_ms = v,
                Err(e) => return CliOutcome::err(format, 2, "transfer", e),
            },
            "--retries" => match parse_u32_flag(args, &mut i, "--retries") {
                Ok(v) => retries = v,
                Err(e) => return CliOutcome::err(format, 2, "transfer", e),
            },
            "--reconnect-ms" => match parse_u64_flag(args, &mut i, "--reconnect-ms") {
                Ok(v) => reconnect_ms = Some(v),
                Err(e) => return CliOutcome::err(format, 2, "transfer", e),
            },
            other => {
                return CliOutcome::err(format, 2, "transfer", format!("unknown option '{other}'"))
            }
        }
        i += 1;
    }

    if put_path.is_some() == get_path.is_some() {
        return CliOutcome::err(
            format,
            2,
            "transfer",
            "specify exactly one of --put <path> or --get <path>",
        );
    }

    if let Some(local_path) = put_path {
        execute_put(
            "transfer",
            format,
            ctrl,
            &local_path,
            remote_name,
            chunk_size,
            window,
            verify,
            timeout_ms,
            retries,
            reconnect_ms,
        )
    } else if let Some(out_path) = get_path {
        execute_get(
            "transfer",
            format,
            ctrl,
            &out_path,
            chunk_size,
            window,
            timeout_ms,
            retries,
            reconnect_ms,
        )
    } else {
        unreachable!()
    }
}

fn cmd_qmp(args: &[String], mut format: OutputFormat) -> CliOutcome {
    const HELP: &str = "\
USAGE:
    sbmc qmp [--qmp <addr>] [--timeout-ms <ms>] [--json | --text] <action> [args...]

ACTIONS:
    status                Execute QMP query-status
    reset                 Execute QMP system_reset (OOB hard reset)
    quit                  Execute QMP quit
    registers             Execute human-monitor-command 'info registers'
    hmc <command...>      Execute arbitrary QEMU Human Monitor command
    screendump <path>     Save guest display screendump to PPM file
    raw <json-object>     Execute raw QMP JSON object
";
    let mut qmp_ep = None;
    let mut timeout_ms = 2000u64;
    let mut positional: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" if positional.is_empty() => return CliOutcome::help(HELP),
            "--json" if positional.is_empty() => format = OutputFormat::Json,
            "--text" if positional.is_empty() => format = OutputFormat::Text,
            "--qmp" if positional.is_empty() => match next_val(args, &mut i, "--qmp") {
                Ok(v) => qmp_ep = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "qmp", e),
            },
            "--timeout-ms" if positional.is_empty() => {
                match parse_u64_flag(args, &mut i, "--timeout-ms") {
                    Ok(v) => timeout_ms = v,
                    Err(e) => return CliOutcome::err(format, 2, "qmp", e),
                }
            }
            other if positional.is_empty() && other.starts_with('-') => {
                return CliOutcome::err(format, 2, "qmp", format!("unknown option '{other}'"));
            }
            other => positional.push(other.to_string()),
        }
        i += 1;
    }

    if positional.is_empty() {
        return CliOutcome::err(
            format,
            2,
            "qmp",
            "missing QMP action (status|reset|quit|registers|hmc|screendump|raw)",
        );
    }

    let ep = match resolve_endpoint(qmp_ep, "SBMC_QMP", "--qmp") {
        Ok(ep) => ep,
        Err(e) => return CliOutcome::err(format, 2, "qmp", e),
    };
    let timeout = Duration::from_millis(timeout_ms.max(50));
    let mut client = match QmpClient::connect(&ep, timeout) {
        Ok(c) => c,
        Err(e) => return CliOutcome::err(format, 1, "qmp", e),
    };

    let action = positional[0].as_str();
    let result = match action {
        "status" => client.query_status(),
        "reset" => client.system_reset(),
        "quit" => client.quit(),
        "registers" => client.human_monitor_command("info registers"),
        "hmc" => {
            if positional.len() < 2 {
                return CliOutcome::err(format, 2, "qmp", "hmc requires a monitor command string");
            }
            let cmd_line = positional[1..].join(" ");
            client.human_monitor_command(&cmd_line)
        }
        "screendump" => {
            if positional.len() < 2 {
                return CliOutcome::err(
                    format,
                    2,
                    "qmp",
                    "screendump requires an output file path",
                );
            }
            client.screendump(&positional[1])
        }
        "raw" => {
            if positional.len() < 2 {
                return CliOutcome::err(format, 2, "qmp", "raw requires a JSON object string");
            }
            let raw_str = positional[1..].join(" ");
            client.execute_raw(&raw_str)
        }
        other => return CliOutcome::err(format, 2, "qmp", format!("unknown QMP action '{other}'")),
    };

    match result {
        Ok(val) => {
            let text = match &val {
                JsonValue::Str(s) => s.clone(),
                other => format!("qmp {action} ok (v{}): {}", client.qmp_version, other),
            };
            CliOutcome::ok(
                format,
                JsonValue::obj(vec![
                    ("ok", JsonValue::Bool(true)),
                    ("command", JsonValue::Str("qmp".into())),
                    ("action", JsonValue::Str(action.to_string())),
                    ("qmp_version", JsonValue::Str(client.qmp_version)),
                    ("result", val),
                ]),
                text,
            )
        }
        Err(e) => CliOutcome::err(format, 1, "qmp", e),
    }
}

fn detect_panic(text: &str) -> bool {
    let upper = text.to_ascii_uppercase();
    upper.contains("KERNEL PANIC")
        || upper.contains("PANIC")
        || upper.contains("BUG:")
        || upper.contains("HANG")
}

fn cmd_health(args: &[String], mut format: OutputFormat) -> CliOutcome {
    const HELP: &str = "\
USAGE:
    sbmc health [--ctrl <addr>] [--console <addr>] [--qmp <addr>] [--recover] [--wait-boot-ms <ms>] [--console-ms <ms>] [--timeout-ms <ms>] [--retries <n>] [--reconnect-ms <ms>] [--json | --text]

OPTIONS:
    --ctrl <addr>         Framed serial endpoint (fallback: $SBMC_CTRL)
    --console <addr>      Raw console endpoint (fallback: $SBMC_CONSOLE)
    --qmp <addr>          QEMU QMP endpoint (fallback: $SBMC_QMP)
    --recover             If --ctrl fails while --qmp is reachable, OOB system_reset and wait for recovery
    --wait-boot-ms <ms>   Max wait for post-reset link recovery (default: 5000)
    --console-ms <ms>     Console sampling window in ms (default: 300)
    --timeout-ms <ms>     Per-attempt probe timeout in ms (default: 300)
    --retries <n>         Max ARQ retries for initial probe (default: 4)
    --reconnect-ms <ms>   USB/PTY reconnect window in ms for serial:/pty: (default: 5000, 0=disable)
    --json                Structured JSON output (default)
    --text                Concise human-readable output
";
    let mut ctrl = None;
    let mut console = None;
    let mut qmp = None;
    let mut recover = false;
    let mut wait_boot_ms = 5000u64;
    let mut console_ms = 300u64;
    let mut timeout_ms = 300u64;
    let mut retries = 4u32;
    let mut reconnect_ms: Option<u64> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return CliOutcome::help(HELP),
            "--json" => format = OutputFormat::Json,
            "--text" => format = OutputFormat::Text,
            "--ctrl" => match next_val(args, &mut i, "--ctrl") {
                Ok(v) => ctrl = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "health", e),
            },
            "--console" => match next_val(args, &mut i, "--console") {
                Ok(v) => console = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "health", e),
            },
            "--qmp" => match next_val(args, &mut i, "--qmp") {
                Ok(v) => qmp = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "health", e),
            },
            "--recover" => recover = true,
            "--wait-boot-ms" => match parse_u64_flag(args, &mut i, "--wait-boot-ms") {
                Ok(v) => wait_boot_ms = v,
                Err(e) => return CliOutcome::err(format, 2, "health", e),
            },
            "--console-ms" => match parse_u64_flag(args, &mut i, "--console-ms") {
                Ok(v) => console_ms = v,
                Err(e) => return CliOutcome::err(format, 2, "health", e),
            },
            "--timeout-ms" => match parse_u64_flag(args, &mut i, "--timeout-ms") {
                Ok(v) => timeout_ms = v,
                Err(e) => return CliOutcome::err(format, 2, "health", e),
            },
            "--retries" => match parse_u32_flag(args, &mut i, "--retries") {
                Ok(v) => retries = v,
                Err(e) => return CliOutcome::err(format, 2, "health", e),
            },
            "--reconnect-ms" => match parse_u64_flag(args, &mut i, "--reconnect-ms") {
                Ok(v) => reconnect_ms = Some(v),
                Err(e) => return CliOutcome::err(format, 2, "health", e),
            },
            other => {
                return CliOutcome::err(format, 2, "health", format!("unknown option '{other}'"))
            }
        }
        i += 1;
    }

    let ctrl_ep = ctrl
        .or_else(|| env::var("SBMC_CTRL").ok().filter(|v| !v.trim().is_empty()))
        .map(|s| Endpoint::parse(&s))
        .transpose();
    let ctrl_ep = match ctrl_ep {
        Ok(v) => v,
        Err(e) => return CliOutcome::err(format, 2, "health", e),
    };

    let console_ep = console
        .or_else(|| {
            env::var("SBMC_CONSOLE")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .map(|s| Endpoint::parse(&s))
        .transpose();
    let console_ep = match console_ep {
        Ok(v) => v,
        Err(e) => return CliOutcome::err(format, 2, "health", e),
    };

    let qmp_ep = qmp
        .or_else(|| env::var("SBMC_QMP").ok().filter(|v| !v.trim().is_empty()))
        .map(|s| Endpoint::parse(&s))
        .transpose();
    let qmp_ep = match qmp_ep {
        Ok(v) => v,
        Err(e) => return CliOutcome::err(format, 2, "health", e),
    };

    if ctrl_ep.is_none() && console_ep.is_none() && qmp_ep.is_none() {
        return CliOutcome::err(
            format,
            2,
            "health",
            "provide at least one of --ctrl, --console, or --qmp (or set SBMC_* env vars)",
        );
    }

    let timeout = Duration::from_millis(timeout_ms.max(20));
    let reconnect_win = resolve_reconnect(reconnect_ms);

    // 1. QMP probe
    let mut qmp_reachable = false;
    let mut qmp_running = false;
    let mut qmp_status = String::new();
    let mut qmp_error = String::new();
    if let Some(ep) = &qmp_ep {
        match QmpClient::connect(ep, Duration::from_millis(1500)).and_then(|mut c| c.query_status())
        {
            Ok(st) => {
                qmp_reachable = true;
                qmp_running = st.get("running").and_then(|v| v.as_bool()).unwrap_or(false);
                qmp_status = st
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();
            }
            Err(e) => qmp_error = e,
        }
    }

    // 2. Console sample
    let mut console_reachable = false;
    let mut console_bytes = 0usize;
    let mut panic_detected = false;
    let mut console_error = String::new();
    if let Some(ep) = &console_ep {
        let dur = Duration::from_millis(console_ms.max(20));
        match SerialStream::connect_with_reconnect(
            ep,
            dur.min(Duration::from_secs(1)),
            reconnect_win,
        )
        .map_err(|e| format!("{e}"))
        .and_then(|mut s| capture_console(&mut s, dur, 16384, None, None, false))
        {
            Ok(res) => {
                console_reachable = true;
                console_bytes = res.bytes;
                panic_detected = detect_panic(&res.text);
            }
            Err(e) => console_error = e,
        }
    }

    // 3. Framed CTRL probe
    let mut ctrl_reachable = false;
    let mut ctrl_rtt_ms = 0u64;
    let mut ctrl_attempts = 0u32;
    let mut ctrl_noise_bytes = 0u64;
    let mut ctrl_bad_frames = 0u64;
    let mut ctrl_error = String::new();
    if let Some(ep) = &ctrl_ep {
        match SerialStream::connect_with_reconnect(ep, timeout, reconnect_win)
            .map_err(|e| format!("{e}"))
            .and_then(|s| SbmcClient::new(s).probe("sbmc-health", timeout, retries))
        {
            Ok(res) => {
                ctrl_reachable = true;
                ctrl_rtt_ms = res.rtt_ms;
                ctrl_attempts = res.attempts;
                ctrl_noise_bytes = res.noise_bytes;
                ctrl_bad_frames = res.bad_frames;
            }
            Err(e) => ctrl_error = e,
        }
    }

    // 4. Optional OOB recovery via QMP system_reset
    let mut recovered = false;
    let mut recovery_ms = 0u64;
    let mut recovery_error = String::new();

    if recover && ctrl_ep.is_some() && !ctrl_reachable && qmp_reachable {
        if let (Some(q_ep), Some(c_ep)) = (&qmp_ep, &ctrl_ep) {
            let rec_start = Instant::now();
            match QmpClient::connect(q_ep, Duration::from_millis(1500))
                .and_then(|mut c| c.system_reset())
            {
                Ok(_) => {
                    let deadline = Instant::now() + Duration::from_millis(wait_boot_ms.max(200));
                    while Instant::now() < deadline {
                        thread::sleep(Duration::from_millis(100));
                        let probe_timeout = Duration::from_millis(timeout_ms.clamp(50, 1000));
                        if let Ok(s) =
                            SerialStream::connect_with_reconnect(c_ep, probe_timeout, reconnect_win)
                        {
                            if let Ok(res) =
                                SbmcClient::new(s).probe("sbmc-recover", probe_timeout, 1)
                            {
                                ctrl_reachable = true;
                                ctrl_rtt_ms = res.rtt_ms;
                                ctrl_attempts = res.attempts;
                                ctrl_noise_bytes = res.noise_bytes;
                                ctrl_bad_frames = res.bad_frames;
                                ctrl_error.clear();
                                recovered = true;
                                recovery_ms = rec_start.elapsed().as_millis() as u64;
                                break;
                            }
                        }
                    }
                    if !recovered {
                        recovery_error = format!(
                            "QMP system_reset issued, but ctrl did not recover within {wait_boot_ms}ms"
                        );
                    }
                }
                Err(e) => {
                    recovery_error = format!("QMP system_reset failed: {e}");
                }
            }
        }
    }

    let state = if qmp_ep.is_some() && qmp_reachable && !qmp_running {
        "stopped"
    } else if ctrl_ep.is_some() && !ctrl_reachable {
        if qmp_reachable || console_reachable {
            "degraded"
        } else {
            "unreachable"
        }
    } else if (ctrl_ep.is_none() || ctrl_reachable)
        && (qmp_ep.is_none() || (qmp_reachable && qmp_running))
        && (console_ep.is_none() || console_reachable)
    {
        "healthy"
    } else if qmp_reachable || console_reachable || ctrl_reachable {
        "degraded"
    } else {
        "unreachable"
    };

    let qmp_json = JsonValue::obj(vec![
        ("configured", JsonValue::Bool(qmp_ep.is_some())),
        ("reachable", JsonValue::Bool(qmp_reachable)),
        ("running", JsonValue::Bool(qmp_running)),
        ("status", JsonValue::Str(qmp_status.clone())),
        ("error", JsonValue::Str(qmp_error)),
    ]);

    let ctrl_json = JsonValue::obj(vec![
        ("configured", JsonValue::Bool(ctrl_ep.is_some())),
        ("reachable", JsonValue::Bool(ctrl_reachable)),
        ("rtt_ms", JsonValue::Int(ctrl_rtt_ms as i64)),
        ("attempts", JsonValue::Int(ctrl_attempts as i64)),
        ("noise_bytes", JsonValue::Int(ctrl_noise_bytes as i64)),
        ("bad_frames", JsonValue::Int(ctrl_bad_frames as i64)),
        ("error", JsonValue::Str(ctrl_error)),
    ]);

    let console_json = JsonValue::obj(vec![
        ("configured", JsonValue::Bool(console_ep.is_some())),
        ("reachable", JsonValue::Bool(console_reachable)),
        ("bytes", JsonValue::Int(console_bytes as i64)),
        ("panic_detected", JsonValue::Bool(panic_detected)),
        ("error", JsonValue::Str(console_error)),
    ]);

    let failed_recovery = recover && !recovery_error.is_empty();
    let mut fields = vec![
        ("ok", JsonValue::Bool(!failed_recovery)),
        ("command", JsonValue::Str("health".into())),
        ("state", JsonValue::Str(state.to_string())),
        ("recovered", JsonValue::Bool(recovered)),
        ("recovery_ms", JsonValue::Int(recovery_ms as i64)),
        ("qmp", qmp_json),
        ("ctrl", ctrl_json),
        ("console", console_json),
    ];
    if failed_recovery {
        fields.push(("error", JsonValue::Str(recovery_error.clone())));
    }

    let text = if failed_recovery {
        format!("health state={state} recovery_failed: {recovery_error}")
    } else {
        format!(
            "health state={state} recovered={recovered} qmp={qmp_reachable}({qmp_status}) ctrl={ctrl_reachable}({ctrl_rtt_ms}ms) console={console_reachable}(panic={panic_detected})"
        )
    };

    CliOutcome {
        exit_code: if failed_recovery { 1 } else { 0 },
        stdout: match format {
            OutputFormat::Json => JsonValue::obj(fields).to_json_string(),
            OutputFormat::Text => text,
        },
    }
}

fn cmd_inject(args: &[String], mut format: OutputFormat) -> CliOutcome {
    const HELP: &str = "\
USAGE:
    sbmc inject [--console <addr>] [--mode bin|src] [--payload <path> | --src-dir <path>]
                [--cc <compiler>] [--remote-bin <path>] [--target-serial <dev>] [--baud <rate>]
                [--enable-exec] [--in-place] [--no-compress]
                [--user <user>] [--password <pass>]
                [--line-bytes <n>] [--line-delay-ms <ms>] [--timeout-ms <ms>]
                [--reconnect-ms <ms>] [--json | --text]

OPTIONS:
    --console <addr>      Raw serial console shell endpoint (default: $SBMC_CONSOLE)
    --mode bin|src        Bootstrap mode: prebuilt binary (default) or C99 source compile
    --payload <path>      Local responder binary for --mode bin (default: target-c99/sbmc_target_tty)
    --src-dir <path>      Local C99 source dir for --mode src (default: target-c99)
    --cc <compiler>       C compiler for --mode src (default: auto-detect cc, clang, gcc on target)
    --remote-bin <path>   Destination path on target (default: /tmp/sbmc-responder)
    --target-serial <dev> Target TTY device for responder (default: /dev/ttyS1)
    --baud <rate>         Serial baud rate passed to responder (default: 115200)
    --enable-exec         Start responder with --enable-exec (sh/stage-get/save-put)
    --in-place            Hot-upgrade current console TTY in place via exec (single-serial mode)
    --no-compress         Skip gzip compression in --mode bin
    --user <user>         Optional username for automatic serial getty login
    --password <pass>     Optional password for automatic serial getty login
    --line-bytes <n>      Base64 line width in 16..=256 (default: 64)
    --line-delay-ms <ms>  Pacing delay between base64 lines in ms (default: 8)
    --timeout-ms <ms>     Overall inject timeout in ms (default: 30000)
    --reconnect-ms <ms>   USB/PTY reconnect window in ms for serial:/pty: (default: 5000, 0=disable)
    --json                Structured JSON output (default)
    --text                Concise human-readable output
";
    let mut console_ep = None;
    let mut mode = InjectMode::Bin;
    let mut payload_path: Option<PathBuf> = None;
    let mut src_dir: Option<PathBuf> = None;
    let mut cc: Option<String> = None;
    let mut remote_bin = "/tmp/sbmc-responder".to_string();
    let mut target_serial = "/dev/ttyS1".to_string();
    let mut target_serial_explicit = false;
    let mut baud = 115200u32;
    let mut enable_exec = false;
    let mut in_place = false;
    let mut no_compress = false;
    let mut user: Option<String> = None;
    let mut password: Option<String> = None;
    let mut line_bytes = 64usize;
    let mut line_delay_ms = 8u64;
    let mut timeout_ms = 30000u64;
    let mut reconnect_ms: Option<u64> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return CliOutcome::help(HELP),
            "--json" => format = OutputFormat::Json,
            "--text" => format = OutputFormat::Text,
            "--console" => match next_val(args, &mut i, "--console") {
                Ok(v) => console_ep = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "inject", e),
            },
            "--mode" => match next_val(args, &mut i, "--mode") {
                Ok("bin") => mode = InjectMode::Bin,
                Ok("src") => mode = InjectMode::Src,
                Ok(other) => {
                    return CliOutcome::err(
                        format,
                        2,
                        "inject",
                        format!("invalid --mode '{other}' (expected 'bin' or 'src')"),
                    )
                }
                Err(e) => return CliOutcome::err(format, 2, "inject", e),
            },
            "--payload" => match next_val(args, &mut i, "--payload") {
                Ok(v) => payload_path = Some(PathBuf::from(v)),
                Err(e) => return CliOutcome::err(format, 2, "inject", e),
            },
            "--src-dir" => match next_val(args, &mut i, "--src-dir") {
                Ok(v) => src_dir = Some(PathBuf::from(v)),
                Err(e) => return CliOutcome::err(format, 2, "inject", e),
            },
            "--cc" => match next_val(args, &mut i, "--cc") {
                Ok(v) => cc = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "inject", e),
            },
            "--remote-bin" => match next_val(args, &mut i, "--remote-bin") {
                Ok(v) => remote_bin = v.to_string(),
                Err(e) => return CliOutcome::err(format, 2, "inject", e),
            },
            "--target-serial" => match next_val(args, &mut i, "--target-serial") {
                Ok(v) => {
                    target_serial = v.to_string();
                    target_serial_explicit = true;
                }
                Err(e) => return CliOutcome::err(format, 2, "inject", e),
            },
            "--baud" => match parse_u32_flag(args, &mut i, "--baud") {
                Ok(v) => baud = v,
                Err(e) => return CliOutcome::err(format, 2, "inject", e),
            },
            "--enable-exec" => enable_exec = true,
            "--in-place" => in_place = true,
            "--no-compress" => no_compress = true,
            "--user" => match next_val(args, &mut i, "--user") {
                Ok(v) => user = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "inject", e),
            },
            "--password" => match next_val(args, &mut i, "--password") {
                Ok(v) => password = Some(v.to_string()),
                Err(e) => return CliOutcome::err(format, 2, "inject", e),
            },
            "--line-bytes" => match parse_usize_flag(args, &mut i, "--line-bytes") {
                Ok(v) => line_bytes = v,
                Err(e) => return CliOutcome::err(format, 2, "inject", e),
            },
            "--line-delay-ms" => match parse_u64_flag(args, &mut i, "--line-delay-ms") {
                Ok(v) => line_delay_ms = v,
                Err(e) => return CliOutcome::err(format, 2, "inject", e),
            },
            "--timeout-ms" => match parse_u64_flag(args, &mut i, "--timeout-ms") {
                Ok(v) => timeout_ms = v,
                Err(e) => return CliOutcome::err(format, 2, "inject", e),
            },
            "--reconnect-ms" => match parse_u64_flag(args, &mut i, "--reconnect-ms") {
                Ok(v) => reconnect_ms = Some(v),
                Err(e) => return CliOutcome::err(format, 2, "inject", e),
            },
            other => {
                return CliOutcome::err(format, 2, "inject", format!("unknown option '{other}'"))
            }
        }
        i += 1;
    }

    let ep = match resolve_endpoint(console_ep, "SBMC_CONSOLE", "--console") {
        Ok(ep) => ep,
        Err(e) => return CliOutcome::err(format, 2, "inject", e),
    };

    let cfg = InjectConfig {
        console: ep,
        mode,
        payload_path,
        src_dir,
        cc,
        remote_bin,
        target_serial,
        target_serial_explicit,
        baud,
        enable_exec,
        in_place,
        no_compress,
        user,
        password,
        line_bytes,
        line_delay_ms,
        timeout_ms,
        reconnect_window: resolve_reconnect(reconnect_ms),
    };

    match run_inject(&cfg) {
        Ok(res) => {
            let text = format!(
                "inject ok mode={} raw={}B wire={}B sha256={} remote={} target={} pid={} in_place={} elapsed={}ms",
                res.mode,
                res.bytes_raw,
                res.bytes_wire,
                res.sha256,
                res.remote_bin,
                res.target_serial,
                res.pid,
                res.in_place,
                res.elapsed_ms
            );
            CliOutcome::ok(
                format,
                JsonValue::obj(vec![
                    ("ok", JsonValue::Bool(true)),
                    ("command", JsonValue::Str("inject".into())),
                    ("mode", JsonValue::Str(res.mode)),
                    ("bytes_raw", JsonValue::Int(res.bytes_raw as i64)),
                    ("bytes_wire", JsonValue::Int(res.bytes_wire as i64)),
                    ("sha256", JsonValue::Str(res.sha256)),
                    ("elapsed_ms", JsonValue::Int(res.elapsed_ms as i64)),
                    ("remote_bin", JsonValue::Str(res.remote_bin)),
                    ("target_serial", JsonValue::Str(res.target_serial)),
                    ("pid", JsonValue::Int(res.pid as i64)),
                    ("in_place", JsonValue::Bool(res.in_place)),
                ]),
                text,
            )
        }
        Err(e) => CliOutcome::err(format, 1, "inject", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inject_cli_cc_flag_validation() {
        let missing = run(&["inject".into(), "--cc".into()]);
        assert_eq!(missing.exit_code, 2);
        assert!(missing.stdout.contains("missing value for --cc"));

        let unsafe_cc = run(&[
            "inject".into(),
            "--console".into(),
            "unix:/tmp/nonexistent.sock".into(),
            "--mode".into(),
            "src".into(),
            "--cc".into(),
            "clang;id".into(),
        ]);
        assert_eq!(unsafe_cc.exit_code, 1);
        assert!(unsafe_cc.stdout.contains("unsafe shell characters"));

        let help = run(&["inject".into(), "--help".into()]);
        assert_eq!(help.exit_code, 0);
        assert!(help.stdout.contains("--cc <compiler>"));
    }
}
