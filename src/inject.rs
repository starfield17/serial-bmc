//! Virgin Linux target bootstrap (`sbmc inject`) over a raw serial console shell.
//!
//! Zero unsafe code, zero external crates. Supports both prebuilt binary injection
//! (`--mode bin`, gzip+base64 with SHA-256 verification) and C99 source bootstrap
//! (`--mode src`, tar.gz+base64 + remote compile).

use std::env;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::sha256::{sha256, sha256_hex};
use crate::transport::{Endpoint, SerialStream, Transport};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectMode {
    Bin,
    Src,
}

impl InjectMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            InjectMode::Bin => "bin",
            InjectMode::Src => "src",
        }
    }
}

#[derive(Debug, Clone)]
pub struct InjectConfig {
    pub console: Endpoint,
    pub mode: InjectMode,
    pub payload_path: Option<PathBuf>,
    pub src_dir: Option<PathBuf>,
    pub cc: Option<String>,
    pub remote_bin: String,
    pub target_serial: String,
    pub target_serial_explicit: bool,
    pub baud: u32,
    pub enable_exec: bool,
    pub in_place: bool,
    pub no_compress: bool,
    pub user: Option<String>,
    pub password: Option<String>,
    pub line_bytes: usize,
    pub line_delay_ms: u64,
    pub timeout_ms: u64,
    pub reconnect_window: Duration,
}

#[derive(Debug, Clone)]
pub struct InjectResult {
    pub mode: String,
    pub bytes_raw: usize,
    pub bytes_wire: usize,
    pub sha256: String,
    pub elapsed_ms: u64,
    pub remote_bin: String,
    pub target_serial: String,
    pub pid: u32,
    pub in_place: bool,
}

const SRC_FILES: [&str; 5] = [
    "sbmc_proto.h",
    "sbmc_proto.c",
    "sbmc_responder.h",
    "sbmc_responder.c",
    "sbmc_posix_demo.c",
];

/// Pure safe Rust RFC 4648 base64 encoder.
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(n & 0x3F) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push('=');
    }
    out
}

pub fn wrap_lines(s: &str, width: usize) -> Vec<String> {
    let w = width.clamp(16, 256);
    let bytes = s.as_bytes();
    let mut lines = Vec::with_capacity(bytes.len().div_ceil(w));
    let mut i = 0;
    while i < bytes.len() {
        let end = (i + w).min(bytes.len());
        lines.push(String::from_utf8_lossy(&bytes[i..end]).into_owned());
        i = end;
    }
    lines
}

fn validate_shell_safe_path(label: &str, s: &str) -> Result<(), String> {
    if s.is_empty() {
        return Err(format!("{label} cannot be empty"));
    }
    if s.contains('\'') || s.contains('\n') || s.contains('\r') || s.contains('\0') {
        return Err(format!("{label} contains unsafe characters: '{s}'"));
    }
    Ok(())
}

fn make_nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    let pid = std::process::id() as u128;
    let mixed = (nanos ^ (pid << 32)) as u64;
    format!("{mixed:016x}")
}

fn resolve_default_repo_path(rel: &str) -> PathBuf {
    let direct = PathBuf::from(rel);
    if direct.exists() {
        return direct;
    }
    if let Ok(exe) = env::current_exe() {
        let mut cur = exe.parent();
        for _ in 0..5 {
            if let Some(dir) = cur {
                let candidate = dir.join(rel);
                if candidate.exists() {
                    return candidate;
                }
                cur = dir.parent();
            } else {
                break;
            }
        }
    }
    direct
}

fn gzip_compress(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut child = Command::new("gzip")
        .args(["-9", "-c"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn gzip: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(raw)
            .map_err(|e| format!("failed to pipe payload to gzip: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("failed waiting on gzip: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "gzip failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

fn tar_gz_sources(src_dir: &Path) -> Result<(Vec<u8>, usize), String> {
    let mut raw_total = 0usize;
    for f in SRC_FILES {
        let p = src_dir.join(f);
        let meta =
            fs::metadata(&p).map_err(|e| format!("missing C99 source '{}': {e}", p.display()))?;
        raw_total += meta.len() as usize;
    }

    let mut cmd = Command::new("tar");
    cmd.args(["-czf", "-", "-C"]).arg(src_dir);
    for f in SRC_FILES {
        cmd.arg(f);
    }
    let out = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("failed to run tar: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "tar failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok((out.stdout, raw_total))
}

struct PreparedPayload {
    bytes_raw: usize,
    expected_sha256: String,
    b64_lines: Vec<String>,
    compressed_bin: bool,
}

fn prepare_payload(cfg: &InjectConfig) -> Result<PreparedPayload, String> {
    match cfg.mode {
        InjectMode::Bin => {
            let path = cfg
                .payload_path
                .clone()
                .unwrap_or_else(|| resolve_default_repo_path("target-c99/sbmc_target_tty"));
            let raw = fs::read(&path)
                .map_err(|e| format!("failed to read payload '{}': {e}", path.display()))?;
            if raw.is_empty() {
                return Err(format!("payload '{}' is empty", path.display()));
            }
            let expected_sha256 = sha256_hex(&sha256(&raw));
            let wire_bytes = if cfg.no_compress {
                raw.clone()
            } else {
                gzip_compress(&raw)?
            };
            let b64 = base64_encode(&wire_bytes);
            let b64_lines = wrap_lines(&b64, cfg.line_bytes);
            Ok(PreparedPayload {
                bytes_raw: raw.len(),
                expected_sha256,
                b64_lines,
                compressed_bin: !cfg.no_compress,
            })
        }
        InjectMode::Src => {
            let dir = cfg
                .src_dir
                .clone()
                .unwrap_or_else(|| resolve_default_repo_path("target-c99"));
            let (archive, bytes_raw) = tar_gz_sources(&dir)?;
            let expected_sha256 = sha256_hex(&sha256(&archive));
            let b64 = base64_encode(&archive);
            let b64_lines = wrap_lines(&b64, cfg.line_bytes);
            Ok(PreparedPayload {
                bytes_raw,
                expected_sha256,
                b64_lines,
                compressed_bin: false,
            })
        }
    }
}

struct ConsoleSession {
    stream: SerialStream,
    buf: String,
}

impl ConsoleSession {
    fn new(stream: SerialStream) -> Self {
        Self {
            stream,
            buf: String::new(),
        }
    }

    fn write_cmd(&mut self, line: &str) -> Result<usize, String> {
        let _ = self.stream.set_write_timeout(Some(Duration::from_secs(5)));
        let bytes = line.as_bytes();
        self.stream
            .write_all(bytes)
            .map_err(|e| format!("console write failed: {e}"))?;
        self.stream
            .flush()
            .map_err(|e| format!("console flush failed: {e}"))?;
        Ok(bytes.len())
    }

    fn drain_nonblocking(&mut self) {
        if self.stream.is_device() {
            // Avoid blocking 100ms per line on TTY VTIME=1; device reads happen at step boundaries.
            return;
        }
        let _ = self.stream.set_read_timeout(Some(Duration::from_millis(2)));
        let mut tmp = [0u8; 1024];
        for _ in 0..8 {
            match self.stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    self.append_rx(&tmp[..n]);
                }
                Err(_) => break,
            }
        }
    }

    fn append_rx(&mut self, bytes: &[u8]) {
        let s = String::from_utf8_lossy(bytes);
        for ch in s.chars() {
            if ch != '\r' {
                self.buf.push(ch);
            }
        }
        // Keep a bounded sliding window (64 KiB) to avoid unbounded memory growth.
        if self.buf.len() > 65536 {
            let cut = self.buf.len() - 32768;
            let mut idx = cut;
            while idx < self.buf.len() && !self.buf.is_char_boundary(idx) {
                idx += 1;
            }
            self.buf.drain(..idx);
        }
    }

    fn read_for(&mut self, dur: Duration) -> Result<(), String> {
        let deadline = Instant::now() + dur;
        let mut tmp = [0u8; 512];
        while Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let _ = self
                .stream
                .set_read_timeout(Some(rem.min(Duration::from_millis(50))));
            match self.stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => self.append_rx(&tmp[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(format!("console read failed: {e}")),
            }
        }
        Ok(())
    }

    fn wait_for_marker_line(
        &mut self,
        marker: &str,
        start_pos: usize,
        deadline: Instant,
    ) -> Result<String, String> {
        let mut tmp = [0u8; 512];
        loop {
            let search_from = start_pos.min(self.buf.len());
            if let Some(rel) = self.buf[search_from..].find(marker) {
                let abs = search_from + rel;
                let after = &self.buf[abs + marker.len()..];
                if let Some(nl) = after.find('\n') {
                    return Ok(after[..nl].trim().to_string());
                }
            }

            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                let tail_start = self.buf.len().saturating_sub(400);
                let mut ts = tail_start;
                while ts < self.buf.len() && !self.buf.is_char_boundary(ts) {
                    ts += 1;
                }
                return Err(format!(
                    "timeout waiting for console marker '{marker}' (tail: {:?})",
                    &self.buf[ts..]
                ));
            }
            let _ = self
                .stream
                .set_read_timeout(Some(rem.min(Duration::from_millis(50))));
            match self.stream.read(&mut tmp) {
                Ok(0) => {
                    return Err(format!("console EOF while waiting for marker '{marker}'"));
                }
                Ok(n) => self.append_rx(&tmp[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(format!("console read failed: {e}")),
            }
        }
    }

    fn attach_and_login(
        &mut self,
        nonce: &str,
        user: Option<&str>,
        password: Option<&str>,
        deadline: Instant,
    ) -> Result<(), String> {
        let ready_marker = format!("__SBMC_INJECT_READY_{nonce}__");
        let ready_cmd = format!("printf '%s%s\\n' '__SBMC_INJECT_READY_' '{nonce}__'\n");

        // First drain any already-buffered prompt (e.g. `login:` emitted during boot)
        // before sending a wakeup newline, so we don't feed an empty username into getty.
        self.read_for(Duration::from_millis(250))?;
        if self.buf.trim().is_empty() {
            let _ = self.write_cmd("\n")?;
            self.read_for(Duration::from_millis(250))?;
        }

        let mut sent_user = false;
        let mut sent_pass = false;

        while Instant::now() < deadline {
            let tail = recent_tail(&self.buf, 300).to_ascii_lowercase();

            if let Some(u) = user {
                if !sent_user && looks_like_login_prompt(&tail) {
                    let _ = self.write_cmd(&format!("{u}\n"))?;
                    sent_user = true;
                    sent_pass = false;
                    // If a password is configured, wait explicitly for `Password:` before
                    // sending any shell probe so we never feed probe text into PAM.
                    if password.is_some() {
                        let pw_deadline = (Instant::now() + Duration::from_secs(4)).min(deadline);
                        let mut tmp = [0u8; 256];
                        while Instant::now() < pw_deadline {
                            let t = recent_tail(&self.buf, 240).to_ascii_lowercase();
                            if t.contains("password:") {
                                break;
                            }
                            let rem = pw_deadline.saturating_duration_since(Instant::now());
                            if rem.is_zero() {
                                break;
                            }
                            let _ = self
                                .stream
                                .set_read_timeout(Some(rem.min(Duration::from_millis(50))));
                            match self.stream.read(&mut tmp) {
                                Ok(0) => break,
                                Ok(n) => self.append_rx(&tmp[..n]),
                                Err(e)
                                    if matches!(
                                        e.kind(),
                                        ErrorKind::WouldBlock
                                            | ErrorKind::TimedOut
                                            | ErrorKind::Interrupted
                                    ) =>
                                {
                                    continue;
                                }
                                Err(e) => {
                                    return Err(format!(
                                        "console read failed waiting for Password: {e}"
                                    ));
                                }
                            }
                        }
                    } else {
                        self.read_for(Duration::from_millis(400))?;
                    }
                    continue;
                }
            }
            if let Some(p) = password {
                if !sent_pass && tail.contains("password:") {
                    let _ = self.write_cmd(&format!("{p}\n"))?;
                    sent_pass = true;
                    self.read_for(Duration::from_millis(800))?;
                    continue;
                }
            }

            // Probe for live shell using echo-proof split printf.
            let mark_pos = self.buf.len();
            let _ = self.write_cmd(&ready_cmd)?;
            let probe_deadline = (Instant::now() + Duration::from_millis(1200)).min(deadline);

            let mut tmp = [0u8; 512];
            while Instant::now() < probe_deadline {
                let s_from = mark_pos.min(self.buf.len());
                if self.buf[s_from..].contains(&ready_marker) {
                    return Ok(());
                }
                let t = recent_tail(&self.buf, 240).to_ascii_lowercase();
                if user.is_some() && looks_like_login_prompt(&t) {
                    sent_user = false;
                    break;
                }
                if password.is_some() && !sent_pass && t.contains("password:") {
                    break;
                }

                let rem = probe_deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let _ = self
                    .stream
                    .set_read_timeout(Some(rem.min(Duration::from_millis(50))));
                match self.stream.read(&mut tmp) {
                    Ok(0) => return Err("console EOF during shell attach/login".to_string()),
                    Ok(n) => self.append_rx(&tmp[..n]),
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    Err(e) => return Err(format!("console read failed during attach: {e}")),
                }
            }
        }

        Err(format!(
            "timeout attaching to remote console shell (tail: {:?})",
            recent_tail(&self.buf, 300)
        ))
    }

    fn stream_heredoc(
        &mut self,
        header_cmd: &str,
        eof_tag: &str,
        lines: &[String],
        line_delay_ms: u64,
    ) -> Result<usize, String> {
        let mut wire_bytes = 0usize;
        wire_bytes += self.write_cmd(header_cmd)?;
        if line_delay_ms > 0 {
            thread::sleep(Duration::from_millis(line_delay_ms.max(10)));
        }
        let delay = Duration::from_millis(line_delay_ms);
        for (idx, line) in lines.iter().enumerate() {
            let mut chunk = String::with_capacity(line.len() + 1);
            chunk.push_str(line);
            chunk.push('\n');
            wire_bytes += self.write_cmd(&chunk)?;
            if idx % 4 == 3 {
                self.drain_nonblocking();
            }
            if !delay.is_zero() {
                thread::sleep(delay);
            }
        }
        wire_bytes += self.write_cmd(&format!("{eof_tag}\n"))?;
        self.drain_nonblocking();
        Ok(wire_bytes)
    }
}

fn recent_tail(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

fn looks_like_login_prompt(lower_tail: &str) -> bool {
    let last_line = lower_tail.rsplit('\n').next().unwrap_or(lower_tail).trim();
    last_line.ends_with("login:")
}

fn validate_shell_safe_compiler(s: &str) -> Result<(), String> {
    validate_shell_safe_path("--cc", s)?;
    if s.chars().any(|c| {
        c.is_whitespace() || matches!(c, ';' | '|' | '&' | '$' | '`' | '"' | '(' | ')' | '<' | '>')
    }) {
        return Err(format!("--cc contains unsafe shell characters: '{s}'"));
    }
    Ok(())
}

pub fn build_src_compile_cmd(
    build_dir: &str,
    remote_bin: &str,
    nonce: &str,
    cc: Option<&str>,
) -> String {
    let cc_select = match cc {
        Some(compiler) => format!("CC_BIN='{compiler}'"),
        None => {
            "CC_BIN=\"$(command -v cc || command -v clang || command -v gcc || true)\"".to_string()
        }
    };
    format!(
        "if tar -xzf '{build_dir}/src.tar.gz' -C '{build_dir}'; then {cc_select}; if [ -z \"$CC_BIN\" ]; then echo 'err:no-c-compiler' >&2; _rc=127; else \"$CC_BIN\" -std=c99 -Os -DSBMC_DEFAULT_BANNER='\"sbmc-injected\"' -o '{remote_bin}' '{build_dir}/sbmc_posix_demo.c' '{build_dir}/sbmc_proto.c' '{build_dir}/sbmc_responder.c' && chmod +x '{remote_bin}' && rm -rf '{build_dir}'; _rc=$?; fi; else _rc=$?; fi; printf '%s%s:%s\\n' '__SBMC_BUILD_' '{nonce}__' \"$_rc\"\n"
    )
}

pub fn run_inject(cfg: &InjectConfig) -> Result<InjectResult, String> {
    validate_shell_safe_path("--remote-bin", &cfg.remote_bin)?;
    validate_shell_safe_path("--target-serial", &cfg.target_serial)?;
    if let Some(compiler) = cfg.cc.as_deref() {
        validate_shell_safe_compiler(compiler)?;
    }
    if cfg.baud == 0 {
        return Err("invalid --baud 0".to_string());
    }

    let start = Instant::now();
    let prepared = prepare_payload(cfg)?;
    let nonce = make_nonce();
    let eof_tag = format!("EOF_SBMC_{}", &nonce[..8]);

    let timeout = Duration::from_millis(cfg.timeout_ms.max(2000));
    let deadline = start + timeout;

    let stream = SerialStream::connect_with_reconnect(
        &cfg.console,
        Duration::from_secs(2),
        cfg.reconnect_window,
    )
    .map_err(|e| format!("console connect failed: {e}"))?;
    let mut sess = ConsoleSession::new(stream);

    // 1. Attach to remote shell (and auto-login if --user/--password provided).
    sess.attach_and_login(
        &nonce,
        cfg.user.as_deref(),
        cfg.password.as_deref(),
        deadline,
    )?;

    // Switch into a clean, line-editor-free POSIX /bin/sh with echo disabled so
    // interactive shells (e.g. zsh ZLE / oh-my-zsh, fish, readline bracketed-paste)
    // do not flood the low-speed serial line with ANSI redraws during heredoc streaming.
    // Retry the probe command because shells like zsh may flush unread tty input
    // (TCSAFLUSH) while tearing down their line editor during `exec`.
    let sh_marker = format!("__SBMC_SH_{nonce}__:");
    let enter_sh = if cfg.in_place {
        "exec env PS1='' PS2='' TERM=dumb /bin/sh\n"
    } else {
        "env PS1='' PS2='' TERM=dumb /bin/sh\n"
    };
    let _ = sess.write_cmd(enter_sh)?;
    let sh_probe = format!(
        "\nstty -echo 2>/dev/null || true; mkdir -p \"$(dirname '{}')\" 2>/dev/null; printf '%s%s:%s\\n' '__SBMC_SH_' '{nonce}__' \"$?\"\n",
        cfg.remote_bin
    );
    thread::sleep(Duration::from_millis(350));
    loop {
        let sh_pos = sess.buf.len();
        let _ = sess.write_cmd(&sh_probe)?;
        let step_deadline = (Instant::now() + Duration::from_millis(2000)).min(deadline);
        match sess.wait_for_marker_line(&sh_marker, sh_pos, step_deadline) {
            Ok(_) => break,
            Err(e) if Instant::now() >= deadline => return Err(e),
            Err(_) => continue,
        }
    }

    // 2. Stream base64 payload into heredoc & verify SHA-256.
    let bytes_wire = match cfg.mode {
        InjectMode::Bin => {
            let header = if prepared.compressed_bin {
                format!(
                    "base64 -d << '{}' | gunzip > '{}'\n",
                    eof_tag, cfg.remote_bin
                )
            } else {
                format!("base64 -d << '{}' > '{}'\n", eof_tag, cfg.remote_bin)
            };
            let sent =
                sess.stream_heredoc(&header, &eof_tag, &prepared.b64_lines, cfg.line_delay_ms)?;

            let sha_marker = format!("__SBMC_SHA_{nonce}__:");
            let pos = sess.buf.len();
            let _ = sess.write_cmd(&format!(
                "_s=$(sha256sum '{}' 2>/dev/null | cut -d' ' -f1); chmod +x '{}' 2>/dev/null; printf '%s%s:%s\\n' '__SBMC_SHA_' '{nonce}__' \"$_s\"\n",
                cfg.remote_bin, cfg.remote_bin
            ))?;
            let remote_sha = sess.wait_for_marker_line(&sha_marker, pos, deadline)?;
            if remote_sha != prepared.expected_sha256 {
                return Err(format!(
                    "injected binary sha256 mismatch: remote='{remote_sha}', expected='{}'",
                    prepared.expected_sha256
                ));
            }
            sent
        }
        InjectMode::Src => {
            let build_dir = format!("/tmp/sbmc-build-{}", &nonce[..8]);
            let header = format!(
                "mkdir -p '{build_dir}' && base64 -d << '{eof_tag}' > '{build_dir}/src.tar.gz'\n"
            );
            let sent =
                sess.stream_heredoc(&header, &eof_tag, &prepared.b64_lines, cfg.line_delay_ms)?;

            let sha_marker = format!("__SBMC_SHA_{nonce}__:");
            let pos = sess.buf.len();
            let _ = sess.write_cmd(&format!(
                "_s=$(sha256sum '{build_dir}/src.tar.gz' 2>/dev/null | cut -d' ' -f1); printf '%s%s:%s\\n' '__SBMC_SHA_' '{nonce}__' \"$_s\"\n"
            ))?;
            let remote_sha = sess.wait_for_marker_line(&sha_marker, pos, deadline)?;
            if remote_sha != prepared.expected_sha256 {
                return Err(format!(
                    "injected source archive sha256 mismatch: remote='{remote_sha}', expected='{}'",
                    prepared.expected_sha256
                ));
            }

            let build_marker = format!("__SBMC_BUILD_{nonce}__:");
            let bpos = sess.buf.len();
            let compile_cmd =
                build_src_compile_cmd(&build_dir, &cfg.remote_bin, &nonce, cfg.cc.as_deref());
            let _ = sess.write_cmd(&compile_cmd)?;
            let rc_str = sess.wait_for_marker_line(&build_marker, bpos, deadline)?;
            if rc_str != "0" {
                let tail = recent_tail(&sess.buf, 400);
                return Err(format!(
                    "remote C99 compile failed (rc={rc_str}); console tail: {tail:?}"
                ));
            }
            sent
        }
    };

    // 3. Launch responder (dual-serial background daemon OR single-serial --in-place exec).
    let exec_flag = if cfg.enable_exec {
        " --enable-exec"
    } else {
        ""
    };

    let (pid, resolved_serial) = if cfg.in_place {
        let inplace_marker = format!("__SBMC_INPLACE_{nonce}__:");
        let lpos = sess.buf.len();
        let tty_expr = if cfg.target_serial_explicit {
            format!("'{}'", cfg.target_serial)
        } else {
            "$(tty 2>/dev/null || echo /dev/ttyS0)".to_string()
        };
        let cmd = format!(
            "_t={tty_expr}; _run=''; if [ ! -r \"$_t\" ] || [ ! -w \"$_t\" ]; then if command -v sudo >/dev/null 2>&1 && sudo -n true 2>/dev/null; then _run='sudo -n'; fi; fi; printf '%s%s:%s\\n' '__SBMC_INPLACE_' '{nonce}__' \"$_t\"; dmesg -n 1 2>/dev/null || true; exec $_run '{}' --serial \"$_t\" --baud {}{exec_flag}\n",
            cfg.remote_bin, cfg.baud
        );
        let _ = sess.write_cmd(&cmd)?;
        let tty_used = sess.wait_for_marker_line(&inplace_marker, lpos, deadline)?;
        (
            0u32,
            if tty_used.is_empty() {
                cfg.target_serial.clone()
            } else {
                tty_used
            },
        )
    } else {
        let launch_marker = format!("__SBMC_LAUNCH_{nonce}__:");
        let lpos = sess.buf.len();
        let cmd = format!(
            "_t='{}'; _run=''; if [ ! -r \"$_t\" ] || [ ! -w \"$_t\" ]; then if command -v sudo >/dev/null 2>&1 && sudo -n true 2>/dev/null; then _run='sudo -n'; fi; fi; nohup $_run '{}' --serial \"$_t\" --baud {}{exec_flag} >/dev/null 2>&1 </dev/null & _pid=$!; sleep 0.2; if $_run kill -0 \"$_pid\" 2>/dev/null || kill -0 \"$_pid\" 2>/dev/null; then _alive=1; else _alive=0; fi; printf '%s%s:%s:%s\\n' '__SBMC_LAUNCH_' '{nonce}__' \"$_pid\" \"$_alive\"\n",
            cfg.target_serial, cfg.remote_bin, cfg.baud
        );
        let _ = sess.write_cmd(&cmd)?;
        let reply = sess.wait_for_marker_line(&launch_marker, lpos, deadline)?;
        let mut parts = reply.split(':');
        let pid_val = parts
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(|| format!("malformed launch pid reply: '{reply}'"))?;
        let alive_val = parts.next().unwrap_or("0");
        if alive_val != "1" {
            let _ = sess.write_cmd("stty echo 2>/dev/null || true; exit\n");
            return Err(format!(
                "injected responder exited immediately (pid={pid_val}, target_serial={})",
                cfg.target_serial
            ));
        }
        let _ = sess.write_cmd("stty echo 2>/dev/null || true; exit\n");
        (pid_val, cfg.target_serial.clone())
    };

    Ok(InjectResult {
        mode: cfg.mode.as_str().to_string(),
        bytes_raw: prepared.bytes_raw,
        bytes_wire,
        sha256: prepared.expected_sha256,
        elapsed_ms: start.elapsed().as_millis() as u64,
        remote_bin: cfg.remote_bin.clone(),
        target_serial: resolved_serial,
        pid,
        in_place: cfg.in_place,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(&[0x00, 0x11, 0x13, 0xFF]), "ABET/w==");
    }

    #[test]
    fn wrap_lines_clamps_and_chunks() {
        let lines = wrap_lines("ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789", 16);
        assert_eq!(lines, vec!["ABCDEFGHIJKLMNOP", "QRSTUVWXYZ012345", "6789"]);
    }

    #[test]
    fn login_prompt_detection_matches_serial_getty() {
        assert!(looks_like_login_prompt(
            "ubuntu 26.04 lts\nsbmc-ubuntu login: "
        ));
        assert!(looks_like_login_prompt("localhost login:"));
        assert!(!looks_like_login_prompt("ubuntu@sbmc-ubuntu:~$ "));
    }

    #[test]
    fn src_compile_cmd_auto_detects_or_uses_explicit_cc() {
        let auto = build_src_compile_cmd("/tmp/b", "/tmp/out", "abcd", None);
        assert!(auto
            .contains("CC_BIN=\"$(command -v cc || command -v clang || command -v gcc || true)\""));
        assert!(auto.contains("_rc=127"));
        assert!(auto.contains("\"$CC_BIN\" -std=c99 -Os"));

        let explicit = build_src_compile_cmd("/tmp/b", "/tmp/out", "abcd", Some("clang"));
        assert!(explicit.contains("CC_BIN='clang'"));
        assert!(!explicit.contains("command -v gcc"));

        assert!(validate_shell_safe_compiler("clang").is_ok());
        assert!(validate_shell_safe_compiler("/usr/bin/clang-23").is_ok());
        assert!(validate_shell_safe_compiler("aarch64-linux-gnu-gcc").is_ok());
        assert!(validate_shell_safe_compiler("").is_err());
        assert!(validate_shell_safe_compiler("clang; rm -rf /").is_err());
        assert!(validate_shell_safe_compiler("$(evil)").is_err());
    }
}
