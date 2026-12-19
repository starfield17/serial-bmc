use std::collections::VecDeque;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serial_bmc::arq::{capture_console, SbmcClient};
use serial_bmc::cli;
use serial_bmc::json::parse_json;
use serial_bmc::proto::{
    crc32, encode_frame, DecoderEvent, Frame, StreamDecoder, CH_CONSOLE, CH_CTRL, CH_EVENT,
    ERR_SHA256_MISMATCH, ERR_UNKNOWN_CMD, FLAG_ACK_REQ, FLAG_ERR, FLAG_FINAL, MSG_ACK, MSG_CMD,
    MSG_CONSOLE_DATA, MSG_EVENT, MSG_NACK, MSG_PING, MSG_PONG, MSG_RESP, MSG_XFER_BEGIN,
    MSG_XFER_DATA, MSG_XFER_END, MSG_XFER_READ_REQ, MSG_XFER_READ_RESP, MSG_XFER_STAT, SHA256_LEN,
};
use serial_bmc::sha256::{sha256, sha256_hex};
use serial_bmc::transport::Transport;

struct XorShift64(u64);

impl XorShift64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_u8(&mut self) -> u8 {
        (self.next() & 0xFF) as u8
    }
}

fn unique_tmp_dir(tag: &str) -> PathBuf {
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("sbmc_test_{tag}_{pid}_{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn fuzz_random_noise_injection_and_bitflips() {
    let mut rng = XorShift64(0xDEAD_BEEF_CAFE_BABEu64);
    let mut expected_frames = Vec::new();
    let mut wire_stream = Vec::new();

    for i in 0..500u16 {
        // Inject varied noise before every frame
        match i % 5 {
            0 => wire_stream
                .extend_from_slice(b"[   1.234567] printk: serial8250: too much work for irq4\n"),
            1 => {
                // Random binary garbage including NULs and fake "SB\x01" magic
                wire_stream.extend_from_slice(b"SB\x01\x01\x01\x00");
                for _ in 0..64 {
                    wire_stream.push(rng.next_u8());
                }
            }
            2 => {
                // Continuous non-NUL overflow burst (> MAX_WIRE_BODY)
                for _ in 0..600 {
                    let b = rng.next_u8();
                    wire_stream.push(if b == 0 { 0x41 } else { b });
                }
            }
            3 => {
                // Truncated frame with no trailing 0x00
                let dummy = Frame::new(CH_CTRL, MSG_PING, 0, i, 0, b"trunc".to_vec());
                let w = encode_frame(&dummy).unwrap();
                wire_stream.extend_from_slice(&w[..w.len() / 2]);
            }
            _ => {
                // Corrupted 1-bit flip frame
                let dummy = Frame::new(CH_CTRL, MSG_PING, 0, i, 0, b"flipme".to_vec());
                let mut w = encode_frame(&dummy).unwrap();
                w[4] ^= 0x04;
                wire_stream.extend_from_slice(&w);
            }
        }

        let payload_len = (rng.next() as usize) % 257; // 0..=256
        let mut payload = Vec::with_capacity(payload_len);
        for _ in 0..payload_len {
            payload.push(rng.next_u8());
        }
        let frame = Frame::new(
            (i % 4) as u8,
            MSG_CMD,
            FLAG_ACK_REQ,
            i.wrapping_add(1),
            i,
            payload,
        );
        wire_stream.extend_from_slice(&encode_frame(&frame).unwrap());
        expected_frames.push(frame);
    }

    let mut dec = StreamDecoder::new();
    let mut decoded = Vec::new();
    let mut pos = 0;
    while pos < wire_stream.len() {
        let step = ((rng.next() as usize) % 37) + 1;
        let end = (pos + step).min(wire_stream.len());
        for ev in dec.feed(&wire_stream[pos..end], false) {
            if let DecoderEvent::Frame(f) = ev {
                decoded.push(f);
            }
        }
        pos = end;
    }

    assert_eq!(decoded.len(), expected_frames.len());
    assert_eq!(decoded, expected_frames);
    assert!(dec.rx_bad_frames >= 200);
    assert!(dec.rx_noise_bytes >= 50_000);
}

/// Deterministic lossy + noisy in-memory transport wrapping a mini protocol responder.
struct NoisyLoopback {
    rx_queue: VecDeque<u8>,
    target_dec: StreamDecoder,
    rng: XorShift64,
    drop_percent: u64,
    xfer_buf: Vec<u8>,
    xfer_name: String,
    xfer_expected_len: usize,
    xfer_expected_crc: u32,
    xfer_expected_sha: Option<[u8; SHA256_LEN]>,
    xfer_stored_crc: u32,
    xfer_stored_sha: [u8; SHA256_LEN],
    support_stat: bool,
    tamper_readback: bool,
    tx_seq: u16,
}

impl NoisyLoopback {
    fn new(seed: u64, drop_percent: u64) -> Self {
        Self {
            rx_queue: VecDeque::new(),
            target_dec: StreamDecoder::new(),
            rng: XorShift64(seed),
            drop_percent,
            xfer_buf: Vec::new(),
            xfer_name: String::new(),
            xfer_expected_len: 0,
            xfer_expected_crc: 0,
            xfer_expected_sha: None,
            xfer_stored_crc: 0,
            xfer_stored_sha: [0u8; SHA256_LEN],
            support_stat: true,
            tamper_readback: false,
            tx_seq: 1,
        }
    }

    fn push_noise(&mut self) {
        self.rx_queue
            .extend(b"[  42.001] printk: spurious UART noise burst\n");
    }

    fn push_frame(&mut self, f: Frame) {
        self.push_noise();
        let mut wire = encode_frame(&f).unwrap();
        if (self.rng.next() % 100) < self.drop_percent {
            // Corrupt one byte in flight to force ARQ retry!
            if wire.len() > 6 {
                wire[5] ^= 0x80;
            }
        }
        self.rx_queue.extend(wire);
        self.push_noise();
    }

    fn handle_frame(&mut self, req: Frame) {
        // Occasionally inject an unsolicited async EVENT frame
        if self.rng.next().is_multiple_of(4) {
            let ev = Frame::new(CH_EVENT, MSG_EVENT, 0, self.tx_seq, 0, b"hb:ok".to_vec());
            self.tx_seq = self.tx_seq.wrapping_add(1).max(1);
            self.rx_queue.extend(encode_frame(&ev).unwrap());
        }

        let seq = self.tx_seq;
        self.tx_seq = self.tx_seq.wrapping_add(1).max(1);

        match req.msg_type {
            MSG_PING => {
                self.push_frame(Frame::new(
                    req.channel,
                    MSG_PONG,
                    0,
                    seq,
                    req.seq,
                    req.payload,
                ));
            }
            MSG_CMD => {
                let mut resp = b"ok:".to_vec();
                resp.extend_from_slice(&req.payload);
                self.push_frame(Frame::new(req.channel, MSG_RESP, 0, seq, req.seq, resp));
            }
            MSG_XFER_BEGIN => {
                let total_len = u32::from_le_bytes(req.payload[0..4].try_into().unwrap()) as usize;
                let total_crc = u32::from_le_bytes(req.payload[4..8].try_into().unwrap());
                let name_len = req.payload[8] as usize;
                self.xfer_name =
                    String::from_utf8_lossy(&req.payload[9..9 + name_len]).into_owned();
                self.xfer_expected_len = total_len;
                self.xfer_expected_crc = total_crc;
                if req.payload.len() >= 9 + name_len + SHA256_LEN {
                    let mut arr = [0u8; SHA256_LEN];
                    arr.copy_from_slice(&req.payload[9 + name_len..9 + name_len + SHA256_LEN]);
                    self.xfer_expected_sha = Some(arr);
                } else {
                    self.xfer_expected_sha = None;
                }
                self.xfer_buf = vec![0u8; total_len];
                self.push_frame(Frame::new(req.channel, MSG_ACK, 0, seq, req.seq, vec![]));
            }
            MSG_XFER_DATA => {
                let off = u32::from_le_bytes(req.payload[0..4].try_into().unwrap()) as usize;
                let chunk = &req.payload[4..];
                self.xfer_buf[off..off + chunk.len()].copy_from_slice(chunk);
                self.push_frame(Frame::new(
                    req.channel,
                    MSG_ACK,
                    0,
                    seq,
                    req.seq,
                    (off as u32).to_le_bytes().to_vec(),
                ));
            }
            MSG_XFER_END => {
                let c = crc32(&self.xfer_buf);
                let s = sha256(&self.xfer_buf);
                assert_eq!(c, self.xfer_expected_crc);
                if let Some(exp_s) = self.xfer_expected_sha {
                    if s != exp_s {
                        self.push_frame(Frame::new(
                            req.channel,
                            MSG_NACK,
                            FLAG_ERR,
                            seq,
                            req.seq,
                            vec![ERR_SHA256_MISMATCH],
                        ));
                        return;
                    }
                }
                self.xfer_stored_crc = c;
                self.xfer_stored_sha = s;
                let mut body = Vec::new();
                body.extend_from_slice(&(self.xfer_buf.len() as u32).to_le_bytes());
                body.extend_from_slice(&c.to_le_bytes());
                body.extend_from_slice(&s);
                self.push_frame(Frame::new(req.channel, MSG_ACK, 0, seq, req.seq, body));
            }
            MSG_XFER_STAT => {
                if !self.support_stat {
                    self.push_frame(Frame::new(
                        req.channel,
                        MSG_NACK,
                        FLAG_ERR,
                        seq,
                        req.seq,
                        vec![ERR_UNKNOWN_CMD],
                    ));
                    return;
                }
                let mut body = Vec::new();
                body.extend_from_slice(&(self.xfer_buf.len() as u32).to_le_bytes());
                body.extend_from_slice(&self.xfer_stored_crc.to_le_bytes());
                body.extend_from_slice(&self.xfer_stored_sha);
                let nb = self.xfer_name.as_bytes();
                body.push(nb.len() as u8);
                body.extend_from_slice(nb);
                self.push_frame(Frame::new(req.channel, MSG_ACK, 0, seq, req.seq, body));
            }
            MSG_XFER_READ_REQ => {
                let off = u32::from_le_bytes(req.payload[0..4].try_into().unwrap()) as usize;
                let max_len = u16::from_le_bytes(req.payload[4..6].try_into().unwrap()) as usize;
                let end = (off + max_len).min(self.xfer_buf.len());
                let flags = if end >= self.xfer_buf.len() {
                    FLAG_FINAL
                } else {
                    0
                };
                let mut body = Vec::new();
                body.extend_from_slice(&(off as u32).to_le_bytes());
                let mut slice = self.xfer_buf[off..end].to_vec();
                if self.tamper_readback && off == 0 && !slice.is_empty() {
                    slice[0] ^= 0x55;
                }
                body.extend_from_slice(&slice);
                self.push_frame(Frame::new(
                    req.channel,
                    MSG_XFER_READ_RESP,
                    flags,
                    seq,
                    req.seq,
                    body,
                ));
            }
            _ => {}
        }
    }
}

impl Read for NoisyLoopback {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.rx_queue.is_empty() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "no bytes ready"));
        }
        let n = buf.len().min(self.rx_queue.len()).min(23); // fragmented serial reads
        for slot in buf.iter_mut().take(n) {
            *slot = self.rx_queue.pop_front().unwrap();
        }
        Ok(n)
    }
}

impl Write for NoisyLoopback {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let events = self.target_dec.feed(buf, false);
        for ev in events {
            if let DecoderEvent::Frame(f) = ev {
                self.handle_frame(f);
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Transport for NoisyLoopback {
    fn set_read_timeout(&mut self, _dur: Option<Duration>) -> io::Result<()> {
        Ok(())
    }
    fn set_write_timeout(&mut self, _dur: Option<Duration>) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn arq_survives_heavy_packet_loss_and_printk_storms() {
    let loopback = NoisyLoopback::new(0x1234_5678, 35);
    let mut client = SbmcClient::new(loopback);
    let timeout = Duration::from_millis(15);

    let p = client.probe("kermit-2026", timeout, 20).unwrap();
    assert_eq!(p.payload, "kermit-2026");

    let c = client.send_cmd("info", timeout, 20, false).unwrap();
    assert_eq!(c.response, "ok:info");

    // 1500-byte binary payload with zeros and 0xFF (stop-and-wait + sha256)
    let payload: Vec<u8> = (0..1500).map(|i| ((i * 73 + 17) & 0xFF) as u8).collect();
    let expected_sha = sha256_hex(&sha256(&payload));
    let xfer = client
        .transfer_put("firmware.bin", &payload, 190, true, timeout, 25)
        .unwrap();
    assert_eq!(xfer.bytes, 1500);
    assert_eq!(xfer.sha256, expected_sha);
    assert_eq!(xfer.window, 1);
    assert!(xfer.verified);
    assert!(
        xfer.retries > 0,
        "expected ARQ retries under 35% corruption"
    );
    assert!(xfer.noise_bytes > 500);
    assert!(xfer.bad_frames > 0);
}

#[test]
fn sliding_window_transfer_survives_heavy_corruption_and_detects_tamper() {
    // 1. Sliding window (window=4) PUT + GET under 35% corruption + printk storms
    let loopback = NoisyLoopback::new(0xCAFE_BABE_9999, 35);
    let mut client = SbmcClient::new(loopback);
    let timeout = Duration::from_millis(15);

    let payload: Vec<u8> = (0..3072)
        .map(|i| ((i * 97 + (i >> 3) + 5) & 0xFF) as u8)
        .collect();
    let expected_sha = sha256_hex(&sha256(&payload));

    let put_res = client
        .transfer_put_windowed("kernel.bin", &payload, 180, 4, true, timeout, 30)
        .unwrap();
    assert_eq!(put_res.bytes, payload.len());
    assert_eq!(put_res.sha256, expected_sha);
    assert_eq!(put_res.window, 4);
    assert!(put_res.verified);
    assert!(put_res.retries > 0);
    assert!(put_res.bad_frames > 0);

    let (got, get_res) = client.transfer_get_windowed(180, 4, timeout, 30).unwrap();
    assert_eq!(got, payload);
    assert_eq!(get_res.name, "kernel.bin");
    assert_eq!(get_res.sha256, expected_sha);
    assert_eq!(get_res.window, 4);
    assert!(get_res.verified);

    // 2. End-to-end SHA-256 / CRC32 tamper detection on GET
    let mut tamper_lb = client.into_inner();
    tamper_lb.drop_percent = 0;
    tamper_lb.tamper_readback = true;
    let mut client2 = SbmcClient::new(tamper_lb);
    let err = client2
        .transfer_get_windowed(180, 4, timeout, 5)
        .expect_err("expected integrity mismatch when readback is tampered");
    assert!(err.contains("integrity mismatch"), "unexpected err: {err}");

    // 3. Legacy responder fallback (no XFER_STAT support)
    let mut legacy_lb = client2.into_inner();
    legacy_lb.tamper_readback = false;
    legacy_lb.support_stat = false;
    let mut client3 = SbmcClient::new(legacy_lb);
    let (legacy_got, legacy_res) = client3.transfer_get_windowed(180, 4, timeout, 5).unwrap();
    assert_eq!(legacy_got, payload);
    assert_eq!(legacy_res.sha256, expected_sha);
    assert!(!legacy_res.verified);
}

struct SliceTransport(VecDeque<u8>);

impl Read for SliceTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.0.is_empty() {
            return Ok(0);
        }
        let n = buf.len().min(self.0.len()).min(17);
        for slot in buf.iter_mut().take(n) {
            *slot = self.0.pop_front().unwrap();
        }
        Ok(n)
    }
}

impl Write for SliceTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Transport for SliceTransport {
    fn set_read_timeout(&mut self, _dur: Option<Duration>) -> io::Result<()> {
        Ok(())
    }
    fn set_write_timeout(&mut self, _dur: Option<Duration>) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn console_capture_strips_inband_frames() {
    let mut wire = Vec::new();
    wire.extend_from_slice(b"[ 0.001] boot start\n");
    let ctrl_frame = Frame::new(CH_CTRL, MSG_PONG, 0, 1, 1, b"secret".to_vec());
    wire.extend_from_slice(&encode_frame(&ctrl_frame).unwrap());
    let con_frame = Frame::new(
        CH_CONSOLE,
        MSG_CONSOLE_DATA,
        0,
        2,
        0,
        b"[ 0.002] framed console\n".to_vec(),
    );
    wire.extend_from_slice(&encode_frame(&con_frame).unwrap());
    wire.extend_from_slice(b"[ 0.003] ready\n");

    let mut t = SliceTransport(wire.into());
    let res = capture_console(
        &mut t,
        Duration::from_millis(200),
        4096,
        Some("ready"),
        None,
        true,
    )
    .unwrap();

    assert!(res.matched);
    assert_eq!(res.frames_stripped, 2);
    assert!(res.text.contains("boot start"));
    assert!(res.text.contains("framed console"));
    assert!(res.text.contains("ready"));
    assert!(!res.text.contains("secret"));
}

#[test]
fn rust_cli_vs_c99_responder_end_to_end() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let c99_dir = manifest_dir.join("target-c99");
    let status = Command::new("make")
        .arg("sbmc-target-demo")
        .current_dir(&c99_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("failed to build target-c99/sbmc-target-demo");
    assert!(status.success(), "make sbmc-target-demo failed");

    let tmp = unique_tmp_dir("c99");
    let sock_path = tmp.join("uart1.sock");
    let sock_arg = format!("unix:{}", sock_path.display());

    let child = Command::new(c99_dir.join("sbmc-target-demo"))
        .args(["--unix", sock_path.to_str().unwrap(), "--noise"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn sbmc-target-demo");
    let _guard = ChildGuard(child);

    // Wait for socket to appear
    let deadline = Instant::now() + Duration::from_secs(2);
    while !sock_path.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(sock_path.exists(), "C99 unix socket did not appear");

    let run = |args: &[&str]| {
        let vec: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let out = cli::run(&vec);
        let json = parse_json(&out.stdout)
            .unwrap_or_else(|e| panic!("invalid JSON '{}': {e}", out.stdout));
        (out.exit_code, json)
    };

    // 1. probe with --json (both global and subcommand) and --text
    let (code, j) = run(&[
        "--json",
        "probe",
        "--ctrl",
        &sock_arg,
        "--payload",
        "hello-c99",
    ]);
    assert_eq!(code, 0, "probe failed: {j}");
    assert_eq!(j.get("ok").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(j.get("payload").and_then(|v| v.as_str()), Some("hello-c99"));
    assert!(j.get("noise_bytes").and_then(|v| v.as_i64()).unwrap_or(0) > 0);

    let (code, j) = run(&[
        "probe",
        "--json",
        "--ctrl",
        &sock_arg,
        "--payload",
        "flag-json",
    ]);
    assert_eq!(code, 0, "probe --json failed: {j}");
    assert_eq!(j.get("payload").and_then(|v| v.as_str()), Some("flag-json"));

    let text_out = cli::run(&[
        "probe".into(),
        "--text".into(),
        "--ctrl".into(),
        sock_arg.clone(),
        "--payload".into(),
        "human".into(),
    ]);
    assert_eq!(text_out.exit_code, 0);
    assert!(text_out.stdout.contains("probe ok") && text_out.stdout.contains("payload=human"));

    // 2. send info & echo
    let (code, j) = run(&["send", "--json", "--ctrl", &sock_arg, "info"]);
    assert_eq!(code, 0, "send info failed: {j}");
    let info_resp = j.get("response").and_then(|v| v.as_str()).unwrap_or("");
    assert!(info_resp.contains("sbmc-posix-demo v1"), "resp={info_resp}");

    let (code, j) = run(&["send", "--ctrl", &sock_arg, "echo", "2026", "kermit"]);
    assert_eq!(code, 0);
    assert_eq!(
        j.get("response").and_then(|v| v.as_str()),
        Some("2026 kermit")
    );

    // 3. send noise 256 then probe again
    let (code, j) = run(&["send", "--ctrl", &sock_arg, "noise", "256"]);
    assert_eq!(code, 0);
    assert_eq!(
        j.get("response").and_then(|v| v.as_str()),
        Some("ok:noise=256")
    );

    // 3b. Verify exec/stage/save commands are gated off unless --enable-exec is passed
    let (code, j) = run(&["send", "--ctrl", &sock_arg, "sh", "echo", "hi"]);
    assert_eq!(code, 0);
    assert_eq!(j.get("is_error").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(
        j.get("response").and_then(|v| v.as_str()),
        Some("err:exec-disabled")
    );

    // 4. `sbmc put` (sliding window=4 + CRC32 + SHA-256 + --verify) and `sbmc get`
    let put_file = tmp.join("upload.bin");
    let get_file = tmp.join("download.bin");
    let get_file_2 = tmp.join("download_transfer.bin");
    let data: Vec<u8> = (0..1024)
        .map(|i| ((i * 29 + (i % 13)) & 0xFF) as u8)
        .collect();
    let expected_sha = sha256_hex(&sha256(&data));
    fs::write(&put_file, &data).unwrap();

    let (code, j) = run(&[
        "put",
        "--json",
        "--ctrl",
        &sock_arg,
        "--chunk-size",
        "180",
        "--window",
        "4",
        "--verify",
        put_file.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "put failed: {j}");
    assert_eq!(j.get("command").and_then(|v| v.as_str()), Some("put"));
    assert_eq!(j.get("bytes").and_then(|v| v.as_i64()), Some(1024));
    assert_eq!(j.get("window").and_then(|v| v.as_i64()), Some(4));
    assert_eq!(
        j.get("sha256").and_then(|v| v.as_str()),
        Some(expected_sha.as_str())
    );
    assert_eq!(j.get("verified").and_then(|v| v.as_bool()), Some(true));

    let (code, j) = run(&[
        "get",
        "--json",
        "--ctrl",
        &sock_arg,
        "--window",
        "4",
        get_file.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "get failed: {j}");
    assert_eq!(j.get("command").and_then(|v| v.as_str()), Some("get"));
    assert_eq!(
        j.get("remote_name").and_then(|v| v.as_str()),
        Some("upload.bin")
    );
    assert_eq!(
        j.get("sha256").and_then(|v| v.as_str()),
        Some(expected_sha.as_str())
    );
    assert_eq!(j.get("verified").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(fs::read(&get_file).unwrap(), data);

    // Also confirm backward-compatible `sbmc transfer --get`
    let (code, j) = run(&[
        "transfer",
        "--ctrl",
        &sock_arg,
        "--get",
        get_file_2.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "transfer get failed: {j}");
    assert_eq!(
        j.get("sha256").and_then(|v| v.as_str()),
        Some(expected_sha.as_str())
    );
    assert_eq!(fs::read(&get_file_2).unwrap(), data);

    let (code, j) = run(&["send", "--ctrl", &sock_arg, "xfer-info"]);
    assert_eq!(code, 0);
    let xinfo = j.get("response").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        xinfo.contains("name=upload.bin")
            && xinfo.contains("len=1024")
            && xinfo.contains(&format!("sha256={expected_sha}")),
        "xinfo={xinfo}"
    );

    // 5. MCP stdio server end-to-end against live C99 responder!
    let mcp_get_file = tmp.join("mcp_download.bin");
    let mcp_input = format!(
        concat!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{}}}}\n",
            "{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}}\n",
            "{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{{\"name\":\"sbmc_probe\",\"arguments\":{{\"payload\":\"mcp-ping\"}}}}}}\n",
            "{{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{{\"name\":\"sbmc_send\",\"arguments\":{{\"cmd\":\"echo hello mcp\"}}}}}}\n",
            "{{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{{\"name\":\"sbmc_put\",\"arguments\":{{\"path\":\"{}\",\"name\":\"mcp.bin\",\"window\":4,\"verify\":true}}}}}}\n",
            "{{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"tools/call\",\"params\":{{\"name\":\"sbmc_get\",\"arguments\":{{\"path\":\"{}\",\"window\":4}}}}}}\n",
        ),
        put_file.display(),
        mcp_get_file.display()
    );
    let mut mcp_out = Vec::new();
    let mcp_rc = cli::run_mcp(
        &["--ctrl".into(), sock_arg.clone()],
        io::Cursor::new(mcp_input.as_bytes()),
        &mut mcp_out,
    );
    assert_eq!(mcp_rc, 0);
    let mcp_text = String::from_utf8(mcp_out).unwrap();
    let mcp_lines: Vec<&str> = mcp_text.lines().collect();
    assert_eq!(mcp_lines.len(), 5, "unexpected MCP replies: {mcp_text}");

    let probe_reply = parse_json(mcp_lines[1]).unwrap();
    assert_eq!(
        probe_reply
            .get("result")
            .and_then(|r| r.get("isError"))
            .and_then(|v| v.as_bool()),
        Some(false)
    );
    assert_eq!(
        probe_reply
            .get("result")
            .and_then(|r| r.get("structuredContent"))
            .and_then(|s| s.get("payload"))
            .and_then(|v| v.as_str()),
        Some("mcp-ping")
    );

    let send_reply = parse_json(mcp_lines[2]).unwrap();
    assert_eq!(
        send_reply
            .get("result")
            .and_then(|r| r.get("structuredContent"))
            .and_then(|s| s.get("response"))
            .and_then(|v| v.as_str()),
        Some("hello mcp")
    );

    let put_reply = parse_json(mcp_lines[3]).unwrap();
    assert_eq!(
        put_reply
            .get("result")
            .and_then(|r| r.get("structuredContent"))
            .and_then(|s| s.get("sha256"))
            .and_then(|v| v.as_str()),
        Some(expected_sha.as_str())
    );

    let get_reply = parse_json(mcp_lines[4]).unwrap();
    assert_eq!(
        get_reply
            .get("result")
            .and_then(|r| r.get("structuredContent"))
            .and_then(|s| s.get("remote_name"))
            .and_then(|v| v.as_str()),
        Some("mcp.bin")
    );
    assert_eq!(fs::read(&mcp_get_file).unwrap(), data);

    // 6. trigger hang and verify subsequent probe times out cleanly
    let (code, j) = run(&["send", "--ctrl", &sock_arg, "hang"]);
    assert_eq!(code, 0);
    assert_eq!(
        j.get("response").and_then(|v| v.as_str()),
        Some("ok:hanging")
    );

    let (code, j) = run(&[
        "probe",
        "--ctrl",
        &sock_arg,
        "--timeout-ms",
        "80",
        "--retries",
        "1",
    ]);
    assert_eq!(code, 1);
    assert_eq!(j.get("ok").and_then(|v| v.as_bool()), Some(false));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn qmp_and_health_oob_recovery_end_to_end() {
    let tmp = unique_tmp_dir("qmp");
    let qmp_path = tmp.join("qmp.sock");
    let ctrl_path = tmp.join("uart1.sock");
    let con_path = tmp.join("uart0.sock");

    let stop = Arc::new(AtomicBool::new(false));
    let hung = Arc::new(AtomicBool::new(true)); // start in simulated hung/panicked state!

    // Mock QMP server
    let qmp_listener = UnixListener::bind(&qmp_path).unwrap();
    qmp_listener.set_nonblocking(true).unwrap();
    let stop_q = Arc::clone(&stop);
    let hung_q = Arc::clone(&hung);
    let qmp_thread = thread::spawn(move || {
        while !stop_q.load(Ordering::Relaxed) {
            match qmp_listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let _ = stream.write_all(
                        b"{\"QMP\":{\"version\":{\"qemu\":{\"micro\":3,\"minor\":1,\"major\":11},\"package\":\"mock\"},\"capabilities\":[\"oob\"]}}\r\n",
                    );
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    while let Ok(n) = reader.read_line(&mut line) {
                        if n == 0 {
                            break;
                        }
                        if let Ok(req) = parse_json(line.trim()) {
                            let cmd = req.get("execute").and_then(|v| v.as_str()).unwrap_or("");
                            let reply = match cmd {
                                "qmp_capabilities" => "{\"return\":{}}\r\n".to_string(),
                                "query-status" => {
                                    "{\"return\":{\"running\":true,\"singlestep\":false,\"status\":\"running\"}}\r\n".to_string()
                                }
                                "system_reset" => {
                                    hung_q.store(false, Ordering::SeqCst);
                                    "{\"event\":\"RESET\",\"data\":{\"guest\":false}}\r\n{\"return\":{}}\r\n".to_string()
                                }
                                "human-monitor-command" => {
                                    "{\"return\":\"EAX=00000001 EIP=00100042\\r\\n\"}\r\n".to_string()
                                }
                                "quit" => "{\"return\":{}}\r\n".to_string(),
                                _ => "{\"error\":{\"class\":\"CommandNotFound\",\"desc\":\"unknown\"}}\r\n".to_string(),
                            };
                            let _ = stream.write_all(reply.as_bytes());
                            if cmd == "quit" {
                                break;
                            }
                        }
                        line.clear();
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    // Mock UART0 console server (emits panic banner while hung)
    let con_listener = UnixListener::bind(&con_path).unwrap();
    con_listener.set_nonblocking(true).unwrap();
    let stop_con = Arc::clone(&stop);
    let hung_con = Arc::clone(&hung);
    let con_thread = thread::spawn(move || {
        while !stop_con.load(Ordering::Relaxed) {
            match con_listener.accept() {
                Ok((mut stream, _)) => {
                    if hung_con.load(Ordering::SeqCst) {
                        let _ = stream.write_all(b"[ 9.99] Kernel panic - not syncing: hung!\n");
                    } else {
                        let _ = stream.write_all(b"[ 0.01] sbmc guest booted cleanly\n");
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    // Mock UART1 framed ctrl server (silent when hung, replies PONG after QMP reset!)
    let ctrl_listener = UnixListener::bind(&ctrl_path).unwrap();
    ctrl_listener.set_nonblocking(true).unwrap();
    let stop_ctrl = Arc::clone(&stop);
    let hung_ctrl = Arc::clone(&hung);
    let ctrl_thread = thread::spawn(move || {
        while !stop_ctrl.load(Ordering::Relaxed) {
            match ctrl_listener.accept() {
                Ok((mut stream, _)) => {
                    handle_mock_ctrl(&mut stream, &hung_ctrl);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let qmp_arg = format!("unix:{}", qmp_path.display());
    let ctrl_arg = format!("unix:{}", ctrl_path.display());
    let con_arg = format!("unix:{}", con_path.display());

    let run = |args: &[&str]| {
        let vec: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let out = cli::run(&vec);
        let json = parse_json(&out.stdout)
            .unwrap_or_else(|e| panic!("invalid JSON '{}': {e}", out.stdout));
        (out.exit_code, json)
    };

    // 1. QMP status & registers
    let (code, j) = run(&["qmp", "--qmp", &qmp_arg, "status"]);
    assert_eq!(code, 0, "qmp status failed: {j}");
    assert_eq!(
        j.get("qmp_version").and_then(|v| v.as_str()),
        Some("11.1.3")
    );
    assert_eq!(
        j.get("result")
            .and_then(|r| r.get("running"))
            .and_then(|v| v.as_bool()),
        Some(true)
    );

    let (code, j) = run(&["qmp", "--qmp", &qmp_arg, "registers"]);
    assert_eq!(code, 0, "qmp registers failed: {j}");
    assert!(j
        .get("result")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .contains("EIP=00100042"));

    // 2. Health check while hung -> degraded + panic_detected
    let (code, j) = run(&[
        "health",
        "--ctrl",
        &ctrl_arg,
        "--console",
        &con_arg,
        "--qmp",
        &qmp_arg,
        "--console-ms",
        "100",
        "--timeout-ms",
        "60",
        "--retries",
        "1",
    ]);
    assert_eq!(code, 0, "health failed: {j}");
    assert_eq!(j.get("state").and_then(|v| v.as_str()), Some("degraded"));
    assert_eq!(
        j.get("console")
            .and_then(|c| c.get("panic_detected"))
            .and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(
        j.get("ctrl")
            .and_then(|c| c.get("reachable"))
            .and_then(|v| v.as_bool()),
        Some(false)
    );

    // 3. Health --recover triggers QMP system_reset and restores serial link!
    let (code, j) = run(&[
        "health",
        "--ctrl",
        &ctrl_arg,
        "--console",
        &con_arg,
        "--qmp",
        &qmp_arg,
        "--recover",
        "--wait-boot-ms",
        "2000",
        "--console-ms",
        "80",
        "--timeout-ms",
        "60",
        "--retries",
        "1",
    ]);
    assert_eq!(code, 0, "health --recover failed: {j}");
    assert_eq!(j.get("ok").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(j.get("state").and_then(|v| v.as_str()), Some("healthy"));
    assert_eq!(j.get("recovered").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(
        j.get("ctrl")
            .and_then(|c| c.get("reachable"))
            .and_then(|v| v.as_bool()),
        Some(true)
    );

    // 4. Real `sbmc mcp` subprocess over stdio pipes against mock QMP + console + ctrl
    let mut mcp_child = Command::new(env!("CARGO_BIN_EXE_sbmc"))
        .args([
            "mcp",
            "--qmp",
            &qmp_arg,
            "--ctrl",
            &ctrl_arg,
            "--console",
            &con_arg,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn `sbmc mcp` binary");
    {
        let stdin = mcp_child.stdin.as_mut().unwrap();
        stdin
            .write_all(
                concat!(
                    "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
                    "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
                    "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"sbmc_qmp\",\"arguments\":{\"action\":\"status\"}}}\n",
                    "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"sbmc_health\",\"arguments\":{\"console_ms\":80,\"timeout_ms\":100,\"retries\":1}}}\n",
                )
                .as_bytes(),
            )
            .unwrap();
    }
    let output = mcp_child.wait_with_output().expect("wait `sbmc mcp`");
    assert!(
        output.status.success(),
        "sbmc mcp exited non-zero: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout_str = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout_str.lines().collect();
    assert_eq!(lines.len(), 3, "expected 3 JSON-RPC replies: {stdout_str}");

    let qmp_mcp = parse_json(lines[1]).unwrap();
    assert_eq!(
        qmp_mcp
            .get("result")
            .and_then(|r| r.get("isError"))
            .and_then(|v| v.as_bool()),
        Some(false)
    );
    assert_eq!(
        qmp_mcp
            .get("result")
            .and_then(|r| r.get("structuredContent"))
            .and_then(|s| s.get("result"))
            .and_then(|r| r.get("running"))
            .and_then(|v| v.as_bool()),
        Some(true)
    );

    let health_mcp = parse_json(lines[2]).unwrap();
    assert_eq!(
        health_mcp
            .get("result")
            .and_then(|r| r.get("structuredContent"))
            .and_then(|s| s.get("state"))
            .and_then(|v| v.as_str()),
        Some("healthy")
    );

    stop.store(true, Ordering::Relaxed);
    let _ = qmp_thread.join();
    let _ = con_thread.join();
    let _ = ctrl_thread.join();
    let _ = fs::remove_dir_all(&tmp);
}

fn handle_mock_ctrl(stream: &mut UnixStream, hung: &AtomicBool) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let mut dec = StreamDecoder::new();
    let mut buf = [0u8; 256];
    while let Ok(n) = stream.read(&mut buf) {
        if n == 0 {
            break;
        }
        if hung.load(Ordering::SeqCst) {
            continue;
        }
        for ev in dec.feed(&buf[..n], false) {
            if let DecoderEvent::Frame(req) = ev {
                if req.msg_type == MSG_PING {
                    let pong = Frame::new(req.channel, MSG_PONG, 0, 1, req.seq, req.payload);
                    let _ = stream.write_all(b"[ 0.02] printk post-reset noise\n");
                    let _ = stream.write_all(&encode_frame(&pong).unwrap());
                }
            }
        }
    }
}

#[test]
fn rust_cli_vs_c99_tty_responder_over_real_pty() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let c99_dir = manifest_dir.join("target-c99");
    let status = Command::new("make")
        .arg("sbmc_target_tty")
        .current_dir(&c99_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("failed to build target-c99/sbmc_target_tty");
    assert!(status.success(), "make sbmc_target_tty failed");

    let tmp = unique_tmp_dir("tty_pty");
    let spool_path = tmp.join("last-out.bin");

    // Spawn a tiny Python raw PTY pair bridge linking host_pty <-> target_pty so both
    // Rust `SerialStream::Device` (`stty`) and C99 `sbmc_target_tty` (`tcsetattr`) operate
    // on real Linux TTY character devices.
    let pty_bridge_script = r#"
import os, pty, select, sys, termios

m1, s1 = pty.openpty()
m2, s2 = pty.openpty()
for fd in (m1, s1, m2, s2):
    t = termios.tcgetattr(fd)
    # raw mode on masters/slaves before handing off
    t[0] = 0
    t[1] = 0
    t[2] = (t[2] & ~(termios.CSIZE | termios.PARENB | termios.CSTOPB | termios.HUPCL)) | termios.CS8 | termios.CLOCAL | termios.CREAD
    t[3] = 0
    termios.tcsetattr(fd, termios.TCSANOW, t)

print(os.ttyname(s1), os.ttyname(s2), flush=True)

try:
    while True:
        r, _, _ = select.select([m1, m2], [], [], 0.2)
        if m1 in r:
            try:
                data = os.read(m1, 4096)
                if data:
                    os.write(m2, data)
            except OSError:
                pass
        if m2 in r:
            try:
                data = os.read(m2, 4096)
                if data:
                    os.write(m1, data)
            except OSError:
                pass
except KeyboardInterrupt:
    pass
"#;

    let mut bridge = Command::new("python3")
        .args(["-u", "-c", pty_bridge_script])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn python3 PTY bridge");

    let mut bridge_out = BufReader::new(bridge.stdout.take().unwrap());
    let mut line = String::new();
    bridge_out.read_line(&mut line).expect("read PTY paths");
    let _bridge_guard = ChildGuard(bridge);

    let parts: Vec<&str> = line.split_whitespace().collect();
    assert_eq!(parts.len(), 2, "unexpected PTY bridge output: {line:?}");
    let host_tty = parts[0].to_string();
    let target_tty = parts[1].to_string();
    let ctrl_arg = format!("serial:{host_tty}@115200");

    let target = Command::new(c99_dir.join("sbmc_target_tty"))
        .args([
            "--serial",
            &target_tty,
            "--baud",
            "115200",
            "--enable-exec",
            "--exec-timeout-s",
            "1",
            "--spool",
            spool_path.to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn sbmc_target_tty");
    let _target_guard = ChildGuard(target);

    thread::sleep(Duration::from_millis(120));

    let run = |args: &[&str]| {
        let vec: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let out = cli::run(&vec);
        let json = parse_json(&out.stdout)
            .unwrap_or_else(|e| panic!("invalid JSON '{}': {e}", out.stdout));
        (out.exit_code, json)
    };

    // 1. Health & info & selftest over serial:<tty>@115200
    let (code, j) = run(&["health", "--ctrl", &ctrl_arg]);
    assert_eq!(code, 0, "health failed: {j}");
    assert_eq!(j.get("state").and_then(|v| v.as_str()), Some("healthy"));

    let (code, j) = run(&["send", "--ctrl", &ctrl_arg, "info"]);
    assert_eq!(code, 0, "info failed: {j}");
    let info = j.get("response").and_then(|v| v.as_str()).unwrap_or("");
    assert!(info.contains("sbmc-target-tty v1"), "info={info}");
    assert!(info.contains("cap=65536"), "info={info}");

    let (code, j) = run(&["send", "--ctrl", &ctrl_arg, "selftest"]);
    assert_eq!(code, 0, "selftest failed: {j}");
    let st = j.get("response").and_then(|v| v.as_str()).unwrap_or("");
    assert!(st.contains("selftest=ok"), "selftest={st}");

    // 2. Full binary 4096B payload containing ALL byte values 0x00..=0xFF
    //    (explicitly exercises 0x11 XON, 0x13 XOFF, 0x03 Ctrl-C, 0x04 EOF, 0x00 NUL, CR/LF)
    let mut bin_payload = Vec::with_capacity(4096);
    for i in 0..4096usize {
        bin_payload.push((i & 0xFF) as u8);
    }
    let in_path = tmp.join("all_bytes.bin");
    let out_path = tmp.join("all_bytes_out.bin");
    fs::write(&in_path, &bin_payload).unwrap();

    let (code, j) = run(&[
        "put",
        "--ctrl",
        &ctrl_arg,
        "--window",
        "4",
        "--verify",
        in_path.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "put --window 4 --verify failed: {j}");
    assert_eq!(j.get("verified").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(
        j.get("sha256").and_then(|v| v.as_str()),
        Some(sha256_hex(&sha256(&bin_payload)).as_str())
    );

    let (code, j) = run(&[
        "get",
        "--ctrl",
        &ctrl_arg,
        "--window",
        "4",
        out_path.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "get --window 4 failed: {j}");
    assert_eq!(j.get("verified").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(fs::read(&out_path).unwrap(), bin_payload);

    // 3. Storm simulation over real PTYs
    let (code, j) = run(&["send", "--ctrl", &ctrl_arg, "storm on"]);
    assert_eq!(code, 0, "storm on failed: {j}");
    let (code, j) = run(&[
        "put",
        "--ctrl",
        &ctrl_arg,
        "--window",
        "4",
        "--verify",
        "--timeout-ms",
        "300",
        "--retries",
        "12",
        in_path.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "storm put failed: {j}");
    assert!(j.get("noise_bytes").and_then(|v| v.as_i64()).unwrap_or(0) > 0);
    assert!(j.get("retries").and_then(|v| v.as_i64()).unwrap_or(0) > 0);
    let (code, _) = run(&["send", "--ctrl", &ctrl_arg, "storm off"]);
    assert_eq!(code, 0);

    // 4. --enable-exec: sh command + timeout kill + stage-last
    let (code, j) = run(&[
        "send",
        "--ctrl",
        &ctrl_arg,
        "--timeout-ms",
        "5000",
        "sh uname -s",
    ]);
    assert_eq!(code, 0, "sh uname failed: {j}");
    let sh_resp = j.get("response").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        sh_resp.starts_with("rc=0 bytes=") && sh_resp.contains("Linux"),
        "unexpected sh resp: {sh_resp:?}"
    );

    // Timeout enforcement (responder configured with --exec-timeout-s 1)
    let (code, j) = run(&[
        "send",
        "--ctrl",
        &ctrl_arg,
        "--timeout-ms",
        "5000",
        "sh sleep 5",
    ]);
    assert_eq!(code, 0, "sh timeout cmd failed: {j}");
    let to_resp = j.get("response").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        to_resp.starts_with("rc=124 ") && to_resp.contains("timeout"),
        "expected timeout summary, got: {to_resp:?}"
    );

    // Multi-slice stage-get over a 90 KiB file (> 64 KiB hosted xfer buffer cap)
    let mut big_data = Vec::with_capacity(90 * 1024);
    let mut rng = XorShift64(0x1234_5678_9ABC_DEF0u64);
    for _ in 0..(90 * 1024) {
        big_data.push(rng.next_u8());
    }
    let big_src = tmp.join("big_90k.bin");
    fs::write(&big_src, &big_data).unwrap();

    let stage1_cmd = format!("stage-get {} 0 65536", big_src.display());
    let (code, j) = run(&["send", "--ctrl", &ctrl_arg, &stage1_cmd]);
    assert_eq!(code, 0, "stage-get slice 1 failed: {j}");
    let s1 = j.get("response").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        s1.contains("ok file_size=92160 offset=0 len=65536 eof=0 sha256="),
        "unexpected stage1: {s1}"
    );
    let slice1_out = tmp.join("slice1.bin");
    let (code, j) = run(&[
        "get",
        "--ctrl",
        &ctrl_arg,
        "--window",
        "4",
        slice1_out.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "get slice 1 failed: {j}");
    assert_eq!(j.get("verified").and_then(|v| v.as_bool()), Some(true));

    let stage2_cmd = format!("stage-get {} 65536 65536", big_src.display());
    let (code, j) = run(&["send", "--ctrl", &ctrl_arg, &stage2_cmd]);
    assert_eq!(code, 0, "stage-get slice 2 failed: {j}");
    let s2 = j.get("response").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        s2.contains("ok file_size=92160 offset=65536 len=26624 eof=1 sha256="),
        "unexpected stage2: {s2}"
    );
    let slice2_out = tmp.join("slice2.bin");
    let (code, j) = run(&[
        "get",
        "--ctrl",
        &ctrl_arg,
        "--window",
        "4",
        slice2_out.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "get slice 2 failed: {j}");
    assert_eq!(j.get("verified").and_then(|v| v.as_bool()), Some(true));

    let mut reassembled = fs::read(&slice1_out).unwrap();
    reassembled.extend_from_slice(&fs::read(&slice2_out).unwrap());
    assert_eq!(reassembled.len(), big_data.len());
    assert_eq!(sha256(&reassembled), sha256(&big_data));

    // stage-last after truncated sh output
    let (code, j) = run(&[
        "send",
        "--ctrl",
        &ctrl_arg,
        "--timeout-ms",
        "5000",
        "sh seq 1 120",
    ]);
    assert_eq!(code, 0);
    let seq_resp = j.get("response").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        seq_resp.contains("truncated"),
        "expected truncated summary: {seq_resp:?}"
    );
    let (code, j) = run(&["send", "--ctrl", &ctrl_arg, "stage-last"]);
    assert_eq!(code, 0);
    let sl_resp = j.get("response").and_then(|v| v.as_str()).unwrap_or("");
    assert!(sl_resp.starts_with("ok file_size="), "stage-last={sl_resp}");
    let last_out = tmp.join("last_pulled.txt");
    let (code, _) = run(&[
        "get",
        "--ctrl",
        &ctrl_arg,
        "--window",
        "4",
        last_out.to_str().unwrap(),
    ]);
    assert_eq!(code, 0);
    let last_text = fs::read_to_string(&last_out).unwrap();
    assert!(last_text.starts_with("1\n2\n") && last_text.ends_with("119\n120\n"));

    // 5. save-put + append-put round-trip
    let part1_path = tmp.join("p1.bin");
    let part2_path = tmp.join("p2.bin");
    let saved_dst = tmp.join("saved_on_target.bin");
    let p1 = b"HEADER-PART-1\x00\x11\x13";
    let p2 = b"BODY-PART-2\x0a\x0d\xff";
    fs::write(&part1_path, p1).unwrap();
    fs::write(&part2_path, p2).unwrap();

    let (code, _) = run(&[
        "put",
        "--ctrl",
        &ctrl_arg,
        "--verify",
        part1_path.to_str().unwrap(),
    ]);
    assert_eq!(code, 0);
    let save_cmd = format!("save-put {}", saved_dst.display());
    let (code, j) = run(&["send", "--ctrl", &ctrl_arg, &save_cmd]);
    assert_eq!(code, 0, "save-put failed: {j}");
    assert_eq!(
        j.get("response").and_then(|v| v.as_str()),
        Some("ok bytes=16 total=16")
    );

    let (code, _) = run(&[
        "put",
        "--ctrl",
        &ctrl_arg,
        "--verify",
        part2_path.to_str().unwrap(),
    ]);
    assert_eq!(code, 0);
    let append_cmd = format!("append-put {}", saved_dst.display());
    let (code, j) = run(&["send", "--ctrl", &ctrl_arg, &append_cmd]);
    assert_eq!(code, 0, "append-put failed: {j}");
    assert_eq!(
        j.get("response").and_then(|v| v.as_str()),
        Some("ok bytes=14 total=30")
    );

    let mut expected_saved = Vec::new();
    expected_saved.extend_from_slice(p1);
    expected_saved.extend_from_slice(p2);
    assert_eq!(fs::read(&saved_dst).unwrap(), expected_saved);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn inject_bin_and_src_modes_over_real_pty_shell() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let c99_dir = manifest_dir.join("target-c99");
    let status = Command::new("make")
        .arg("sbmc_target_tty")
        .current_dir(&c99_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("failed to build target-c99/sbmc_target_tty");
    assert!(status.success(), "make sbmc_target_tty failed");

    let tmp = unique_tmp_dir("inject");
    let console_sock = tmp.join("console.sock");

    // Harness creates:
    // 1. A Unix socket server (`console.sock`) simulating QEMU's COM1 serial console:
    //    first connection sees a mock `sbmc-virgin login:` / `Password:` prompt, then drops
    //    into a real `/bin/sh` attached to a PTY; subsequent connections attach to the live shell.
    // 2. A raw PTY pair (`host_ctrl_tty` <-> `target_ctrl_tty`) simulating COM2 (`/dev/ttyS1`).
    let harness_script = r#"
import os, pty, select, socket, subprocess, sys, termios

sock_path = sys.argv[1]
if os.path.exists(sock_path):
    os.unlink(sock_path)

# Raw PTY pair for ctrl channel (COM2)
cm1, cs1 = pty.openpty()
cm2, cs2 = pty.openpty()
for fd in (cm1, cs1, cm2, cs2):
    t = termios.tcgetattr(fd)
    t[0] = 0
    t[1] = 0
    t[2] = (t[2] & ~(termios.CSIZE | termios.PARENB | termios.CSTOPB | termios.HUPCL)) | termios.CS8 | termios.CLOCAL | termios.CREAD
    t[3] = 0
    termios.tcsetattr(fd, termios.TCSANOW, t)

# PTY-backed interactive shell with initial mock login prompt
sh_master, sh_slave = pty.openpty()
sh_proc = subprocess.Popen(
    ["/bin/sh", "-c",
     "printf 'Ubuntu 26.04 LTS\\n'; "
     "while true; do "
     "  printf 'sbmc-virgin login: '; read u || exit 1; "
     "  [ -z \"$u\" ] && continue; "
     "  printf 'Password: '; read p || exit 1; "
     "  if [ \"$u\" = 'testuser' ] && [ \"$p\" = 'testpass' ]; then exec /bin/sh; fi; "
     "  printf 'Login incorrect\\n'; "
     "done"],
    stdin=sh_slave, stdout=sh_slave, stderr=sh_slave,
    close_fds=True, start_new_session=True,
)
os.close(sh_slave)

srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(sock_path)
srv.listen(4)
srv.setblocking(False)

print(os.ttyname(cs1), os.ttyname(cs2), flush=True)

client = None
pending_out = bytearray()

try:
    while True:
        rlist = [srv, sh_master, cm1, cm2]
        if client is not None:
            rlist.append(client)
        r, _, _ = select.select(rlist, [], [], 0.1)

        if srv in r:
            try:
                c, _ = srv.accept()
                c.setblocking(False)
                if client is not None:
                    try:
                        client.close()
                    except OSError:
                        pass
                client = c
                if pending_out:
                    try:
                        client.sendall(pending_out)
                        pending_out.clear()
                    except OSError:
                        pass
            except OSError:
                pass

        if sh_master in r:
            try:
                data = os.read(sh_master, 4096)
                if data:
                    if client is not None:
                        try:
                            client.sendall(data)
                        except OSError:
                            client.close()
                            client = None
                            pending_out.extend(data)
                    else:
                        pending_out.extend(data)
            except OSError:
                pass

        if client is not None and client in r:
            try:
                data = client.recv(4096)
                if not data:
                    client.close()
                    client = None
                else:
                    os.write(sh_master, data)
            except OSError:
                try:
                    client.close()
                except OSError:
                    pass
                client = None

        if cm1 in r:
            try:
                data = os.read(cm1, 4096)
                if data:
                    os.write(cm2, data)
            except OSError:
                pass
        if cm2 in r:
            try:
                data = os.read(cm2, 4096)
                if data:
                    os.write(cm1, data)
            except OSError:
                pass
except KeyboardInterrupt:
    pass
finally:
    try:
        sh_proc.terminate()
    except OSError:
        pass
"#;

    let mut harness = Command::new("python3")
        .args(["-u", "-c", harness_script, console_sock.to_str().unwrap()])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn inject test harness");
    let mut out_reader = BufReader::new(harness.stdout.take().unwrap());
    let mut line = String::new();
    out_reader.read_line(&mut line).expect("read harness PTYs");
    let _harness_guard = ChildGuard(harness);

    let parts: Vec<&str> = line.split_whitespace().collect();
    assert_eq!(parts.len(), 2, "unexpected harness output: {line:?}");
    let host_ctrl_tty = parts[0].to_string();
    let target_ctrl_tty = parts[1].to_string();
    let console_arg = format!("unix:{}", console_sock.display());
    let ctrl_arg = format!("serial:{host_ctrl_tty}@115200");

    let run = |args: &[&str]| {
        let vec: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let out = cli::run(&vec);
        let json = parse_json(&out.stdout)
            .unwrap_or_else(|e| panic!("invalid JSON '{}': {e}", out.stdout));
        (out.exit_code, json)
    };

    // 1. `--mode bin` with auto-login (`--user`/`--password`) + `--enable-exec`
    let bin_remote = tmp.join("injected-bin");
    let payload_bin = c99_dir.join("sbmc_target_tty");
    let expected_bin_sha = sha256_hex(&sha256(&fs::read(&payload_bin).unwrap()));

    let (code, j) = run(&[
        "inject",
        "--console",
        &console_arg,
        "--mode",
        "bin",
        "--payload",
        payload_bin.to_str().unwrap(),
        "--remote-bin",
        bin_remote.to_str().unwrap(),
        "--target-serial",
        &target_ctrl_tty,
        "--baud",
        "115200",
        "--enable-exec",
        "--user",
        "testuser",
        "--password",
        "testpass",
        "--line-delay-ms",
        "1",
        "--timeout-ms",
        "20000",
    ]);
    assert_eq!(code, 0, "inject --mode bin failed: {j}");
    assert_eq!(j.get("ok").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(j.get("mode").and_then(|v| v.as_str()), Some("bin"));
    assert_eq!(
        j.get("sha256").and_then(|v| v.as_str()),
        Some(expected_bin_sha.as_str())
    );
    let pid_bin = j.get("pid").and_then(|v| v.as_i64()).unwrap_or(0);
    assert!(pid_bin > 0, "expected positive pid: {j}");

    // Immediately talk to the injected responder over ctrl TTY!
    let (code, j) = run(&["health", "--ctrl", &ctrl_arg]);
    assert_eq!(code, 0, "health against injected bin failed: {j}");
    assert_eq!(j.get("state").and_then(|v| v.as_str()), Some("healthy"));

    let (code, j) = run(&[
        "send",
        "--ctrl",
        &ctrl_arg,
        "--timeout-ms",
        "5000",
        "sh uname -s",
    ]);
    assert_eq!(code, 0, "sh uname against injected bin failed: {j}");
    let sh_out = j.get("response").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        sh_out.starts_with("rc=0 bytes=") && sh_out.contains("Linux"),
        "unexpected sh_out={sh_out:?}"
    );

    // Stop first injected responder before testing `--mode src`
    let _ = Command::new("kill").arg(pid_bin.to_string()).status();
    thread::sleep(Duration::from_millis(150));

    // 2. `--mode src` attaching to already-logged-in shell, compiling C99 remotely!
    let src_remote = tmp.join("injected-src");
    let (code, j) = run(&[
        "inject",
        "--console",
        &console_arg,
        "--mode",
        "src",
        "--src-dir",
        c99_dir.to_str().unwrap(),
        "--remote-bin",
        src_remote.to_str().unwrap(),
        "--target-serial",
        &target_ctrl_tty,
        "--baud",
        "115200",
        "--line-delay-ms",
        "1",
        "--timeout-ms",
        "25000",
    ]);
    assert_eq!(code, 0, "inject --mode src failed: {j}");
    assert_eq!(j.get("mode").and_then(|v| v.as_str()), Some("src"));
    let pid_src = j.get("pid").and_then(|v| v.as_i64()).unwrap_or(0);
    assert!(pid_src > 0, "expected positive src pid: {j}");

    let (code, j) = run(&["send", "--ctrl", &ctrl_arg, "info"]);
    assert_eq!(code, 0, "info against injected src responder failed: {j}");
    let info = j.get("response").and_then(|v| v.as_str()).unwrap_or("");
    assert!(info.contains("sbmc-injected v1"), "info={info}");

    let _ = Command::new("kill").arg(pid_src.to_string()).status();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn mid_transfer_usb_disconnect_and_symlink_reenumeration() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let c99_dir = manifest_dir.join("target-c99");
    let status = Command::new("make")
        .arg("sbmc_target_tty")
        .current_dir(&c99_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("failed to build target-c99/sbmc_target_tty");
    assert!(status.success(), "make sbmc_target_tty failed");

    let tmp = unique_tmp_dir("usb_reenum");
    let usb_symlink = tmp.join("usb-esp32-by-id");

    // Python bridge that simulates a real physical USB disconnect + re-enumeration mid-transfer:
    // - Initially creates host PTY-A and points `usb_symlink -> PTY-A`.
    // - After forwarding >= 2000 bytes from host -> target, forcibly closes PTY-A and unlinks
    //   `usb_symlink` for 600ms.
    // - Then creates a brand-new PTY-B at a different `/dev/pts/N`, repoints `usb_symlink -> PTY-B`,
    //   and resumes forwarding bytes between PTY-B and target PTY.
    let reenum_bridge_script = r#"
import os, pty, select, sys, termios, time

symlink_path = sys.argv[1]

def make_raw_pty():
    m, s = pty.openpty()
    for fd in (m, s):
        t = termios.tcgetattr(fd)
        t[0] = 0
        t[1] = 0
        t[2] = (t[2] & ~(termios.CSIZE | termios.PARENB | termios.CSTOPB | termios.HUPCL)) | termios.CS8 | termios.CLOCAL | termios.CREAD
        t[3] = 0
        termios.tcsetattr(fd, termios.TCSANOW, t)
    return m, s, os.ttyname(s)

tm, ts, tname = make_raw_pty()
hm, hs, hname = make_raw_pty()
if os.path.lexists(symlink_path):
    os.unlink(symlink_path)
os.symlink(hname, symlink_path)

print(tname, flush=True)

forwarded = 0
swapped = False

try:
    while True:
        r, _, _ = select.select([hm, tm], [], [], 0.05)
        if hm in r:
            try:
                data = os.read(hm, 1024)
                if data:
                    os.write(tm, data)
                    forwarded += len(data)
            except OSError:
                pass
        if tm in r:
            try:
                data = os.read(tm, 1024)
                if data:
                    os.write(hm, data)
            except OSError:
                pass

        if not swapped and forwarded >= 2000:
            swapped = True
            # Simulate abrupt physical USB unplug for 600ms
            try:
                os.unlink(symlink_path)
            except OSError:
                pass
            os.close(hm)
            os.close(hs)
            time.sleep(0.6)
            # Re-enumerate at a brand-new PTY device path
            hm, hs, new_hname = make_raw_pty()
            os.symlink(new_hname, symlink_path)
except KeyboardInterrupt:
    pass
"#;

    let mut bridge = Command::new("python3")
        .args([
            "-u",
            "-c",
            reenum_bridge_script,
            usb_symlink.to_str().unwrap(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn re-enumeration bridge");
    let mut br_out = BufReader::new(bridge.stdout.take().unwrap());
    let mut target_tty = String::new();
    br_out.read_line(&mut target_tty).expect("read target tty");
    let target_tty = target_tty.trim().to_string();
    let _bridge_guard = ChildGuard(bridge);

    let target = Command::new(c99_dir.join("sbmc_target_tty"))
        .args(["--serial", &target_tty, "--baud", "115200"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn sbmc_target_tty");
    let _target_guard = ChildGuard(target);

    thread::sleep(Duration::from_millis(120));

    let mut payload = Vec::with_capacity(8192);
    let mut rng = XorShift64(0xCAFE_F00D_1337_4242u64);
    for i in 0..8192usize {
        if i < 256 {
            payload.push(i as u8);
        } else {
            payload.push(rng.next_u8());
        }
    }
    let expected_sha = sha256_hex(&sha256(&payload));
    let in_file = tmp.join("disconnect_8k.bin");
    fs::write(&in_file, &payload).unwrap();

    let ctrl_arg = format!("serial:{}@115200", usb_symlink.display());
    let out = cli::run(&[
        "put".into(),
        "--json".into(),
        "--ctrl".into(),
        ctrl_arg,
        "--chunk-size".into(),
        "200".into(),
        "--window".into(),
        "4".into(),
        "--verify".into(),
        "--timeout-ms".into(),
        "400".into(),
        "--retries".into(),
        "12".into(),
        "--reconnect-ms".into(),
        "5000".into(),
        in_file.to_str().unwrap().into(),
    ]);
    let j =
        parse_json(&out.stdout).unwrap_or_else(|e| panic!("invalid JSON '{}': {e}", out.stdout));
    assert_eq!(out.exit_code, 0, "mid-transfer reconnect put failed: {j}");
    assert_eq!(j.get("ok").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(j.get("verified").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(
        j.get("sha256").and_then(|v| v.as_str()),
        Some(expected_sha.as_str())
    );
    assert!(
        j.get("reconnects").and_then(|v| v.as_i64()).unwrap_or(0) >= 1,
        "expected reconnects >= 1 after USB symlink swap: {j}"
    );

    let _ = fs::remove_dir_all(&tmp);
}
