//! CLI parser and command dispatcher for `sbmc`.

use std::env;
use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use crate::arq::{capture_console, SbmcClient};
use crate::json::JsonValue;
use crate::qmp::QmpClient;
use crate::transport::{Endpoint, SerialStream};

const GLOBAL_HELP: &str = "\
sbmc - Serial-BMC (SBMC/1) noisy-UART multiplexer & Out-of-Band Agent BMC

USAGE:
    sbmc <SUBCOMMAND> [OPTIONS]

SUBCOMMANDS:
    probe       Send framed PING heartbeat over noisy UART and measure RTT
    send        Send framed control command (info, uptime, echo, noise, hang, panic)
    console     Capture raw noisy console output (optionally stripping in-band frames)
    transfer    Reliable CRC32 chunked file/payload put/get over framed UART
    qmp         Out-of-Band QEMU QMP control (status, reset, quit, registers, hmc, screendump, raw)
    health      Composite BMC health check (QMP + console + framed UART) with optional --recover

ENVIRONMENT DEFAULTS:
    SBMC_CTRL       Default --ctrl endpoint (e.g. unix:/tmp/sbmc/uart1.sock)
    SBMC_CONSOLE    Default --console endpoint (e.g. unix:/tmp/sbmc/uart0.sock)
    SBMC_QMP        Default --qmp endpoint (e.g. unix:/tmp/sbmc/qmp.sock)

Run `sbmc <SUBCOMMAND> --help` for subcommand options.
";

#[derive(Debug)]
pub struct CliOutcome {
    pub exit_code: i32,
    pub stdout: String,
}

impl CliOutcome {
    fn ok(json: JsonValue) -> Self {
        Self {
            exit_code: 0,
            stdout: json.to_json_string(),
        }
    }

    fn err(code: i32, command: &str, msg: impl Into<String>) -> Self {
        Self {
            exit_code: code,
            stdout: JsonValue::obj(vec![
                ("ok", JsonValue::Bool(false)),
                ("command", JsonValue::Str(command.to_string())),
                ("error", JsonValue::Str(msg.into())),
            ])
            .to_json_string(),
        }
    }

    fn help(text: &str) -> Self {
        Self {
            exit_code: 0,
            stdout: text.to_string(),
        }
    }
}

pub fn run(args: &[String]) -> CliOutcome {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        return CliOutcome::help(GLOBAL_HELP);
    }

    let sub = args[0].as_str();
    let rest = &args[1..];

    match sub {
        "probe" => cmd_probe(rest),
        "send" => cmd_send(rest),
        "console" => cmd_console(rest),
        "transfer" => cmd_transfer(rest),
        "qmp" => cmd_qmp(rest),
        "health" => cmd_health(rest),
        other => CliOutcome::err(2, "cli", format!("unknown subcommand '{other}' (run `sbmc --help`)")),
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

fn resolve_endpoint(explicit: Option<String>, env_key: &str, flag_name: &str) -> Result<Endpoint, String> {
    let raw = explicit
        .or_else(|| env::var(env_key).ok().filter(|v| !v.trim().is_empty()))
        .ok_or_else(|| format!("missing {flag_name} (or env {env_key})"))?;
    Endpoint::parse(&raw)
}

fn cmd_probe(args: &[String]) -> CliOutcome {
    const HELP: &str = "\
USAGE:
    sbmc probe [--ctrl <addr>] [--payload <text>] [--timeout-ms <ms>] [--retries <n>]

OPTIONS:
    --ctrl <addr>         Framed serial endpoint (default: $SBMC_CTRL)
    --payload <text>      Ping echo payload (default: sbmc-probe)
    --timeout-ms <ms>     Per-attempt timeout in ms (default: 300)
    --retries <n>         Max ARQ retries after first attempt (default: 8)
";
    let mut ctrl = None;
    let mut payload = "sbmc-probe".to_string();
    let mut timeout_ms = 300u64;
    let mut retries = 8u32;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return CliOutcome::help(HELP),
            "--ctrl" => match next_val(args, &mut i, "--ctrl") {
                Ok(v) => ctrl = Some(v.to_string()),
                Err(e) => return CliOutcome::err(2, "probe", e),
            },
            "--payload" => match next_val(args, &mut i, "--payload") {
                Ok(v) => payload = v.to_string(),
                Err(e) => return CliOutcome::err(2, "probe", e),
            },
            "--timeout-ms" => match parse_u64_flag(args, &mut i, "--timeout-ms") {
                Ok(v) => timeout_ms = v,
                Err(e) => return CliOutcome::err(2, "probe", e),
            },
            "--retries" => match parse_u32_flag(args, &mut i, "--retries") {
                Ok(v) => retries = v,
                Err(e) => return CliOutcome::err(2, "probe", e),
            },
            other => return CliOutcome::err(2, "probe", format!("unknown option '{other}'")),
        }
        i += 1;
    }

    let ep = match resolve_endpoint(ctrl, "SBMC_CTRL", "--ctrl") {
        Ok(ep) => ep,
        Err(e) => return CliOutcome::err(2, "probe", e),
    };
    let timeout = Duration::from_millis(timeout_ms.max(10));
    let stream = match SerialStream::connect(&ep, timeout) {
        Ok(s) => s,
        Err(e) => return CliOutcome::err(1, "probe", format!("connect failed: {e}")),
    };

    let mut client = SbmcClient::new(stream);
    match client.probe(&payload, timeout, retries) {
        Ok(res) => CliOutcome::ok(JsonValue::obj(vec![
            ("ok", JsonValue::Bool(true)),
            ("command", JsonValue::Str("probe".into())),
            ("seq", JsonValue::Int(res.seq as i64)),
            ("attempts", JsonValue::Int(res.attempts as i64)),
            ("rtt_ms", JsonValue::Int(res.rtt_ms as i64)),
            ("payload", JsonValue::Str(res.payload)),
            ("noise_bytes", JsonValue::Int(res.noise_bytes as i64)),
            ("bad_frames", JsonValue::Int(res.bad_frames as i64)),
        ])),
        Err(e) => CliOutcome::err(1, "probe", e),
    }
}

fn cmd_send(args: &[String]) -> CliOutcome {
    const HELP: &str = "\
USAGE:
    sbmc send [--ctrl <addr>] [--timeout-ms <ms>] [--retries <n>] [--no-reply] <cmd...>

OPTIONS:
    --ctrl <addr>         Framed serial endpoint (default: $SBMC_CTRL)
    --timeout-ms <ms>     Per-attempt timeout in ms (default: 400)
    --retries <n>         Max ARQ retries after first attempt (default: 8)
    --no-reply            Transmit command frame without waiting for RESP
";
    let mut ctrl = None;
    let mut timeout_ms = 400u64;
    let mut retries = 8u32;
    let mut no_reply = false;
    let mut positional: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" if positional.is_empty() => return CliOutcome::help(HELP),
            "--ctrl" if positional.is_empty() => match next_val(args, &mut i, "--ctrl") {
                Ok(v) => ctrl = Some(v.to_string()),
                Err(e) => return CliOutcome::err(2, "send", e),
            },
            "--timeout-ms" if positional.is_empty() => {
                match parse_u64_flag(args, &mut i, "--timeout-ms") {
                    Ok(v) => timeout_ms = v,
                    Err(e) => return CliOutcome::err(2, "send", e),
                }
            }
            "--retries" if positional.is_empty() => {
                match parse_u32_flag(args, &mut i, "--retries") {
                    Ok(v) => retries = v,
                    Err(e) => return CliOutcome::err(2, "send", e),
                }
            }
            "--no-reply" if positional.is_empty() => no_reply = true,
            "--" => {
                positional.extend(args[i + 1..].iter().cloned());
                break;
            }
            other if positional.is_empty() && other.starts_with('-') => {
                return CliOutcome::err(2, "send", format!("unknown option '{other}'"));
            }
            other => positional.push(other.to_string()),
        }
        i += 1;
    }

    if positional.is_empty() {
        return CliOutcome::err(2, "send", "missing command string (e.g. `sbmc send info`)");
    }
    let cmd_str = positional.join(" ");

    let ep = match resolve_endpoint(ctrl, "SBMC_CTRL", "--ctrl") {
        Ok(ep) => ep,
        Err(e) => return CliOutcome::err(2, "send", e),
    };
    let timeout = Duration::from_millis(timeout_ms.max(10));
    let stream = match SerialStream::connect(&ep, timeout) {
        Ok(s) => s,
        Err(e) => return CliOutcome::err(1, "send", format!("connect failed: {e}")),
    };

    let mut client = SbmcClient::new(stream);
    match client.send_cmd(&cmd_str, timeout, retries, no_reply) {
        Ok(res) => CliOutcome::ok(JsonValue::obj(vec![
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
        ])),
        Err(e) => CliOutcome::err(1, "send", e),
    }
}

fn cmd_console(args: &[String]) -> CliOutcome {
    const HELP: &str = "\
USAGE:
    sbmc console [--console <addr>] [--duration-ms <ms>] [--max-bytes <n>] [--until <substr>] [--send <text>] [--strip-frames]

OPTIONS:
    --console <addr>      Raw console endpoint (default: $SBMC_CONSOLE)
    --duration-ms <ms>    Capture duration in ms (default: 1000)
    --max-bytes <n>       Maximum bytes to capture (default: 65536)
    --until <substr>      Stop early once substring appears in captured output
    --send <text>         Optional raw text to transmit before capturing
    --strip-frames        Strip valid in-band SBMC/1 frames from raw console output
";
    let mut console_ep = None;
    let mut duration_ms = 1000u64;
    let mut max_bytes = 65536usize;
    let mut until: Option<String> = None;
    let mut send_text: Option<String> = None;
    let mut strip_frames = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return CliOutcome::help(HELP),
            "--console" => match next_val(args, &mut i, "--console") {
                Ok(v) => console_ep = Some(v.to_string()),
                Err(e) => return CliOutcome::err(2, "console", e),
            },
            "--duration-ms" => match parse_u64_flag(args, &mut i, "--duration-ms") {
                Ok(v) => duration_ms = v,
                Err(e) => return CliOutcome::err(2, "console", e),
            },
            "--max-bytes" => match parse_usize_flag(args, &mut i, "--max-bytes") {
                Ok(v) => max_bytes = v,
                Err(e) => return CliOutcome::err(2, "console", e),
            },
            "--until" => match next_val(args, &mut i, "--until") {
                Ok(v) => until = Some(v.to_string()),
                Err(e) => return CliOutcome::err(2, "console", e),
            },
            "--send" => match next_val(args, &mut i, "--send") {
                Ok(v) => send_text = Some(v.to_string()),
                Err(e) => return CliOutcome::err(2, "console", e),
            },
            "--strip-frames" => strip_frames = true,
            other => return CliOutcome::err(2, "console", format!("unknown option '{other}'")),
        }
        i += 1;
    }

    let ep = match resolve_endpoint(console_ep, "SBMC_CONSOLE", "--console") {
        Ok(ep) => ep,
        Err(e) => return CliOutcome::err(2, "console", e),
    };
    let dur = Duration::from_millis(duration_ms.max(10));
    let mut stream = match SerialStream::connect(&ep, dur.min(Duration::from_secs(2))) {
        Ok(s) => s,
        Err(e) => return CliOutcome::err(1, "console", format!("connect failed: {e}")),
    };

    match capture_console(
        &mut stream,
        dur,
        max_bytes,
        until.as_deref(),
        send_text.as_deref(),
        strip_frames,
    ) {
        Ok(res) => CliOutcome::ok(JsonValue::obj(vec![
            ("ok", JsonValue::Bool(true)),
            ("command", JsonValue::Str("console".into())),
            ("bytes", JsonValue::Int(res.bytes as i64)),
            ("matched", JsonValue::Bool(res.matched)),
            ("frames_stripped", JsonValue::Int(res.frames_stripped as i64)),
            ("text", JsonValue::Str(res.text)),
        ])),
        Err(e) => CliOutcome::err(1, "console", e),
    }
}

fn cmd_transfer(args: &[String]) -> CliOutcome {
    const HELP: &str = "\
USAGE:
    sbmc transfer [--ctrl <addr>] (--put <local-path> | --get <local-path>) [--name <remote-name>] [--chunk-size <n>] [--verify] [--timeout-ms <ms>] [--retries <n>]

OPTIONS:
    --ctrl <addr>         Framed serial endpoint (default: $SBMC_CTRL)
    --put <path>          Upload local file to target
    --get <path>          Download stored file from target into local file
    --name <name>         Remote filename metadata for --put (default: basename)
    --chunk-size <n>      Chunk payload size in 1..=252 (default: 200)
    --verify              After --put, read back full payload and verify byte equality
    --timeout-ms <ms>     Per-attempt timeout in ms (default: 400)
    --retries <n>         Max ARQ retries per frame (default: 10)
";
    let mut ctrl = None;
    let mut put_path: Option<String> = None;
    let mut get_path: Option<String> = None;
    let mut remote_name: Option<String> = None;
    let mut chunk_size = 200usize;
    let mut verify = false;
    let mut timeout_ms = 400u64;
    let mut retries = 10u32;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return CliOutcome::help(HELP),
            "--ctrl" => match next_val(args, &mut i, "--ctrl") {
                Ok(v) => ctrl = Some(v.to_string()),
                Err(e) => return CliOutcome::err(2, "transfer", e),
            },
            "--put" => match next_val(args, &mut i, "--put") {
                Ok(v) => put_path = Some(v.to_string()),
                Err(e) => return CliOutcome::err(2, "transfer", e),
            },
            "--get" => match next_val(args, &mut i, "--get") {
                Ok(v) => get_path = Some(v.to_string()),
                Err(e) => return CliOutcome::err(2, "transfer", e),
            },
            "--name" => match next_val(args, &mut i, "--name") {
                Ok(v) => remote_name = Some(v.to_string()),
                Err(e) => return CliOutcome::err(2, "transfer", e),
            },
            "--chunk-size" => match parse_usize_flag(args, &mut i, "--chunk-size") {
                Ok(v) => chunk_size = v,
                Err(e) => return CliOutcome::err(2, "transfer", e),
            },
            "--verify" => verify = true,
            "--timeout-ms" => match parse_u64_flag(args, &mut i, "--timeout-ms") {
                Ok(v) => timeout_ms = v,
                Err(e) => return CliOutcome::err(2, "transfer", e),
            },
            "--retries" => match parse_u32_flag(args, &mut i, "--retries") {
                Ok(v) => retries = v,
                Err(e) => return CliOutcome::err(2, "transfer", e),
            },
            other => return CliOutcome::err(2, "transfer", format!("unknown option '{other}'")),
        }
        i += 1;
    }

    if put_path.is_some() == get_path.is_some() {
        return CliOutcome::err(2, "transfer", "specify exactly one of --put <path> or --get <path>");
    }

    let ep = match resolve_endpoint(ctrl, "SBMC_CTRL", "--ctrl") {
        Ok(ep) => ep,
        Err(e) => return CliOutcome::err(2, "transfer", e),
    };
    let timeout = Duration::from_millis(timeout_ms.max(10));
    let stream = match SerialStream::connect(&ep, timeout) {
        Ok(s) => s,
        Err(e) => return CliOutcome::err(1, "transfer", format!("connect failed: {e}")),
    };
    let mut client = SbmcClient::new(stream);

    if let Some(local_path) = put_path {
        let data = match fs::read(&local_path) {
            Ok(d) => d,
            Err(e) => return CliOutcome::err(1, "transfer", format!("failed to read '{local_path}': {e}")),
        };
        let name = remote_name.unwrap_or_else(|| {
            Path::new(&local_path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("payload.bin")
                .to_string()
        });
        match client.transfer_put(&name, &data, chunk_size, verify, timeout, retries) {
            Ok(res) => CliOutcome::ok(JsonValue::obj(vec![
                ("ok", JsonValue::Bool(true)),
                ("command", JsonValue::Str("transfer".into())),
                ("direction", JsonValue::Str(res.direction)),
                ("name", JsonValue::Str(res.name)),
                ("bytes", JsonValue::Int(res.bytes as i64)),
                ("crc32", JsonValue::Str(format!("0x{:08x}", res.crc32))),
                ("chunks", JsonValue::Int(res.chunks as i64)),
                ("retries", JsonValue::Int(res.retries as i64)),
                ("verified", JsonValue::Bool(res.verified)),
                ("noise_bytes", JsonValue::Int(res.noise_bytes as i64)),
                ("bad_frames", JsonValue::Int(res.bad_frames as i64)),
                ("elapsed_ms", JsonValue::Int(res.elapsed_ms as i64)),
            ])),
            Err(e) => CliOutcome::err(1, "transfer", e),
        }
    } else if let Some(out_path) = get_path {
        match client.transfer_get(chunk_size, timeout, retries) {
            Ok((data, res)) => {
                if let Err(e) = fs::write(&out_path, &data) {
                    return CliOutcome::err(1, "transfer", format!("failed to write '{out_path}': {e}"));
                }
                CliOutcome::ok(JsonValue::obj(vec![
                    ("ok", JsonValue::Bool(true)),
                    ("command", JsonValue::Str("transfer".into())),
                    ("direction", JsonValue::Str(res.direction)),
                    ("name", JsonValue::Str(out_path)),
                    ("bytes", JsonValue::Int(res.bytes as i64)),
                    ("crc32", JsonValue::Str(format!("0x{:08x}", res.crc32))),
                    ("chunks", JsonValue::Int(res.chunks as i64)),
                    ("retries", JsonValue::Int(res.retries as i64)),
                    ("verified", JsonValue::Bool(res.verified)),
                    ("noise_bytes", JsonValue::Int(res.noise_bytes as i64)),
                    ("bad_frames", JsonValue::Int(res.bad_frames as i64)),
                    ("elapsed_ms", JsonValue::Int(res.elapsed_ms as i64)),
                ]))
            }
            Err(e) => CliOutcome::err(1, "transfer", e),
        }
    } else {
        unreachable!()
    }
}

fn cmd_qmp(args: &[String]) -> CliOutcome {
    const HELP: &str = "\
USAGE:
    sbmc qmp [--qmp <addr>] [--timeout-ms <ms>] <action> [args...]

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
            "--qmp" if positional.is_empty() => match next_val(args, &mut i, "--qmp") {
                Ok(v) => qmp_ep = Some(v.to_string()),
                Err(e) => return CliOutcome::err(2, "qmp", e),
            },
            "--timeout-ms" if positional.is_empty() => {
                match parse_u64_flag(args, &mut i, "--timeout-ms") {
                    Ok(v) => timeout_ms = v,
                    Err(e) => return CliOutcome::err(2, "qmp", e),
                }
            }
            other if positional.is_empty() && other.starts_with('-') => {
                return CliOutcome::err(2, "qmp", format!("unknown option '{other}'"));
            }
            other => positional.push(other.to_string()),
        }
        i += 1;
    }

    if positional.is_empty() {
        return CliOutcome::err(2, "qmp", "missing QMP action (status|reset|quit|registers|hmc|screendump|raw)");
    }

    let ep = match resolve_endpoint(qmp_ep, "SBMC_QMP", "--qmp") {
        Ok(ep) => ep,
        Err(e) => return CliOutcome::err(2, "qmp", e),
    };
    let timeout = Duration::from_millis(timeout_ms.max(50));
    let mut client = match QmpClient::connect(&ep, timeout) {
        Ok(c) => c,
        Err(e) => return CliOutcome::err(1, "qmp", e),
    };

    let action = positional[0].as_str();
    let result = match action {
        "status" => client.query_status(),
        "reset" => client.system_reset(),
        "quit" => client.quit(),
        "registers" => client.human_monitor_command("info registers"),
        "hmc" => {
            if positional.len() < 2 {
                return CliOutcome::err(2, "qmp", "hmc requires a monitor command string");
            }
            let cmd_line = positional[1..].join(" ");
            client.human_monitor_command(&cmd_line)
        }
        "screendump" => {
            if positional.len() < 2 {
                return CliOutcome::err(2, "qmp", "screendump requires an output file path");
            }
            client.screendump(&positional[1])
        }
        "raw" => {
            if positional.len() < 2 {
                return CliOutcome::err(2, "qmp", "raw requires a JSON object string");
            }
            let raw_str = positional[1..].join(" ");
            client.execute_raw(&raw_str)
        }
        other => return CliOutcome::err(2, "qmp", format!("unknown QMP action '{other}'")),
    };

    match result {
        Ok(val) => CliOutcome::ok(JsonValue::obj(vec![
            ("ok", JsonValue::Bool(true)),
            ("command", JsonValue::Str("qmp".into())),
            ("action", JsonValue::Str(action.to_string())),
            ("qmp_version", JsonValue::Str(client.qmp_version)),
            ("result", val),
        ])),
        Err(e) => CliOutcome::err(1, "qmp", e),
    }
}

fn detect_panic(text: &str) -> bool {
    let upper = text.to_ascii_uppercase();
    upper.contains("KERNEL PANIC") || upper.contains("PANIC") || upper.contains("BUG:") || upper.contains("HANG")
}

fn cmd_health(args: &[String]) -> CliOutcome {
    const HELP: &str = "\
USAGE:
    sbmc health [--ctrl <addr>] [--console <addr>] [--qmp <addr>] [--recover] [--wait-boot-ms <ms>] [--console-ms <ms>] [--timeout-ms <ms>] [--retries <n>]

OPTIONS:
    --ctrl <addr>         Framed serial endpoint (fallback: $SBMC_CTRL)
    --console <addr>      Raw console endpoint (fallback: $SBMC_CONSOLE)
    --qmp <addr>          QEMU QMP endpoint (fallback: $SBMC_QMP)
    --recover             If --ctrl fails while --qmp is reachable, OOB system_reset and wait for recovery
    --wait-boot-ms <ms>   Max wait for post-reset link recovery (default: 5000)
    --console-ms <ms>     Console sampling window in ms (default: 300)
    --timeout-ms <ms>     Per-attempt probe timeout in ms (default: 300)
    --retries <n>         Max ARQ retries for initial probe (default: 4)
";
    let mut ctrl = None;
    let mut console = None;
    let mut qmp = None;
    let mut recover = false;
    let mut wait_boot_ms = 5000u64;
    let mut console_ms = 300u64;
    let mut timeout_ms = 300u64;
    let mut retries = 4u32;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return CliOutcome::help(HELP),
            "--ctrl" => match next_val(args, &mut i, "--ctrl") {
                Ok(v) => ctrl = Some(v.to_string()),
                Err(e) => return CliOutcome::err(2, "health", e),
            },
            "--console" => match next_val(args, &mut i, "--console") {
                Ok(v) => console = Some(v.to_string()),
                Err(e) => return CliOutcome::err(2, "health", e),
            },
            "--qmp" => match next_val(args, &mut i, "--qmp") {
                Ok(v) => qmp = Some(v.to_string()),
                Err(e) => return CliOutcome::err(2, "health", e),
            },
            "--recover" => recover = true,
            "--wait-boot-ms" => match parse_u64_flag(args, &mut i, "--wait-boot-ms") {
                Ok(v) => wait_boot_ms = v,
                Err(e) => return CliOutcome::err(2, "health", e),
            },
            "--console-ms" => match parse_u64_flag(args, &mut i, "--console-ms") {
                Ok(v) => console_ms = v,
                Err(e) => return CliOutcome::err(2, "health", e),
            },
            "--timeout-ms" => match parse_u64_flag(args, &mut i, "--timeout-ms") {
                Ok(v) => timeout_ms = v,
                Err(e) => return CliOutcome::err(2, "health", e),
            },
            "--retries" => match parse_u32_flag(args, &mut i, "--retries") {
                Ok(v) => retries = v,
                Err(e) => return CliOutcome::err(2, "health", e),
            },
            other => return CliOutcome::err(2, "health", format!("unknown option '{other}'")),
        }
        i += 1;
    }

    let ctrl_ep = ctrl
        .or_else(|| env::var("SBMC_CTRL").ok().filter(|v| !v.trim().is_empty()))
        .map(|s| Endpoint::parse(&s))
        .transpose();
    let ctrl_ep = match ctrl_ep {
        Ok(v) => v,
        Err(e) => return CliOutcome::err(2, "health", e),
    };

    let console_ep = console
        .or_else(|| env::var("SBMC_CONSOLE").ok().filter(|v| !v.trim().is_empty()))
        .map(|s| Endpoint::parse(&s))
        .transpose();
    let console_ep = match console_ep {
        Ok(v) => v,
        Err(e) => return CliOutcome::err(2, "health", e),
    };

    let qmp_ep = qmp
        .or_else(|| env::var("SBMC_QMP").ok().filter(|v| !v.trim().is_empty()))
        .map(|s| Endpoint::parse(&s))
        .transpose();
    let qmp_ep = match qmp_ep {
        Ok(v) => v,
        Err(e) => return CliOutcome::err(2, "health", e),
    };

    if ctrl_ep.is_none() && console_ep.is_none() && qmp_ep.is_none() {
        return CliOutcome::err(
            2,
            "health",
            "provide at least one of --ctrl, --console, or --qmp (or set SBMC_* env vars)",
        );
    }

    let timeout = Duration::from_millis(timeout_ms.max(20));

    // 1. QMP probe
    let mut qmp_reachable = false;
    let mut qmp_running = false;
    let mut qmp_status = String::new();
    let mut qmp_error = String::new();
    if let Some(ep) = &qmp_ep {
        match QmpClient::connect(ep, Duration::from_millis(1500))
            .and_then(|mut c| c.query_status())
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
        match SerialStream::connect(ep, dur.min(Duration::from_secs(1)))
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
        match SerialStream::connect(ep, timeout)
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
                        let probe_timeout = Duration::from_millis(timeout_ms.clamp(50, 300));
                        if let Ok(s) = SerialStream::connect(c_ep, probe_timeout) {
                            if let Ok(res) = SbmcClient::new(s).probe("sbmc-recover", probe_timeout, 1)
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
        ("status", JsonValue::Str(qmp_status)),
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
        fields.push(("error", JsonValue::Str(recovery_error)));
    }

    CliOutcome {
        exit_code: if failed_recovery { 1 } else { 0 },
        stdout: JsonValue::obj(fields).to_json_string(),
    }
}
