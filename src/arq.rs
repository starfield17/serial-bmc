//! ARQ stop-and-wait client, multiplexed channel operations, chunked file transfer,
//! and noisy console capture.

use std::io::ErrorKind;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::proto::{
    crc32, encode_frame, nack_error_name, DecoderEvent, Frame, StreamDecoder, CH_CONSOLE, CH_CTRL,
    CH_EVENT, CH_XFER, FLAG_ACK_REQ, MAX_PAYLOAD, MSG_ACK, MSG_CMD, MSG_NACK, MSG_PING, MSG_PONG,
    MSG_RESP, MSG_XFER_BEGIN, MSG_XFER_DATA, MSG_XFER_END, MSG_XFER_READ_REQ, MSG_XFER_READ_RESP,
};
use crate::transport::Transport;

#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub seq: u16,
    pub attempts: u32,
    pub rtt_ms: u64,
    pub payload: String,
    pub noise_bytes: u64,
    pub bad_frames: u64,
}

#[derive(Debug, Clone)]
pub struct CmdResult {
    pub cmd: String,
    pub seq: u16,
    pub attempts: u32,
    pub rtt_ms: u64,
    pub response: String,
    pub is_error: bool,
    pub noise_bytes: u64,
    pub bad_frames: u64,
}

#[derive(Debug, Clone)]
pub struct TransferResult {
    pub direction: String,
    pub name: String,
    pub bytes: usize,
    pub crc32: u32,
    pub chunks: u32,
    pub retries: u32,
    pub verified: bool,
    pub noise_bytes: u64,
    pub bad_frames: u64,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone)]
pub struct ConsoleResult {
    pub bytes: usize,
    pub matched: bool,
    pub frames_stripped: u64,
    pub text: String,
}

pub struct SbmcClient<T: Transport> {
    transport: T,
    decoder: StreamDecoder,
    next_seq: u16,
    pub events: Vec<String>,
}

static CLIENT_SEQ_SALT: AtomicU16 = AtomicU16::new(0);

fn initial_seq() -> u16 {
    let salt = CLIENT_SEQ_SALT.fetch_add(137, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(1);
    let pid = std::process::id();
    let mixed = ((nanos ^ (nanos >> 16) ^ (pid.wrapping_mul(2654435761))) as u16)
        .wrapping_add(salt);
    if mixed == 0 { 1 } else { mixed }
}

impl<T: Transport> SbmcClient<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            decoder: StreamDecoder::new(),
            next_seq: initial_seq(),
            events: Vec::new(),
        }
    }

    pub fn into_inner(self) -> T {
        self.transport
    }

    pub fn decoder(&self) -> &StreamDecoder {
        &self.decoder
    }

    fn alloc_seq(&mut self) -> u16 {
        let s = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        if self.next_seq == 0 {
            self.next_seq = 1;
        }
        s
    }

    /// Send a framed request and wait for a matching reply (`ack == req.seq`) with stop-and-wait ARQ.
    pub fn request(
        &mut self,
        channel: u8,
        msg_type: u8,
        payload: Vec<u8>,
        expected_types: &[u8],
        retry_timeout: Duration,
        max_retries: u32,
    ) -> Result<(Frame, u32, u64), String> {
        let seq = self.alloc_seq();
        let req = Frame::new(channel, msg_type, FLAG_ACK_REQ, seq, 0, payload);
        let wire = encode_frame(&req)?;

        let total_start = Instant::now();
        let max_attempts = max_retries.saturating_add(1);
        let mut buf = [0u8; 512];

        for attempt in 1..=max_attempts {
            self.transport
                .set_write_timeout(Some(retry_timeout))
                .map_err(|e| format!("set_write_timeout failed: {e}"))?;
            self.transport
                .write_all(&wire)
                .map_err(|e| format!("write failed on attempt {attempt}: {e}"))?;
            self.transport
                .flush()
                .map_err(|e| format!("flush failed on attempt {attempt}: {e}"))?;

            let attempt_deadline = Instant::now() + retry_timeout;
            while Instant::now() < attempt_deadline {
                let remaining = attempt_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let slice_timeout = remaining.min(Duration::from_millis(50));
                let _ = self.transport.set_read_timeout(Some(slice_timeout));

                match self.transport.read(&mut buf) {
                    Ok(0) => {
                        return Err("transport EOF while waiting for reply".to_string());
                    }
                    Ok(n) => {
                        let events = self.decoder.feed(&buf[..n], false);
                        for ev in events {
                            if let DecoderEvent::Frame(f) = ev {
                                if f.channel == CH_EVENT {
                                    self.events
                                        .push(String::from_utf8_lossy(&f.payload).into_owned());
                                    continue;
                                }
                                if f.channel == CH_CONSOLE {
                                    continue;
                                }
                                if f.ack == seq {
                                    if f.msg_type == MSG_NACK {
                                        let code = f.payload.first().copied().unwrap_or(0);
                                        let detail = if f.payload.len() > 1 {
                                            String::from_utf8_lossy(&f.payload[1..]).into_owned()
                                        } else {
                                            String::new()
                                        };
                                        return Err(format!(
                                            "target NACK ({} / 0x{:02x}): {}",
                                            nack_error_name(code),
                                            code,
                                            detail
                                        ));
                                    }
                                    if expected_types.contains(&f.msg_type) {
                                        let rtt_ms = total_start.elapsed().as_millis() as u64;
                                        return Ok((f, attempt, rtt_ms));
                                    }
                                }
                            }
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    Err(e) => {
                        return Err(format!("read failed: {e}"));
                    }
                }
            }
        }

        Err(format!(
            "timeout waiting for reply to seq={seq} after {max_attempts} attempts (noise_bytes={}, bad_frames={})",
            self.decoder.rx_noise_bytes, self.decoder.rx_bad_frames
        ))
    }

    pub fn probe(
        &mut self,
        payload: &str,
        retry_timeout: Duration,
        max_retries: u32,
    ) -> Result<ProbeResult, String> {
        let base_noise = self.decoder.rx_noise_bytes;
        let base_bad = self.decoder.rx_bad_frames;
        let (reply, attempts, rtt_ms) = self.request(
            CH_CTRL,
            MSG_PING,
            payload.as_bytes().to_vec(),
            &[MSG_PONG],
            retry_timeout,
            max_retries,
        )?;
        Ok(ProbeResult {
            seq: reply.ack,
            attempts,
            rtt_ms,
            payload: String::from_utf8_lossy(&reply.payload).into_owned(),
            noise_bytes: self.decoder.rx_noise_bytes - base_noise,
            bad_frames: self.decoder.rx_bad_frames - base_bad,
        })
    }

    pub fn send_cmd(
        &mut self,
        cmd: &str,
        retry_timeout: Duration,
        max_retries: u32,
        no_reply: bool,
    ) -> Result<CmdResult, String> {
        if cmd.len() > MAX_PAYLOAD {
            return Err(format!("command length {} exceeds max {MAX_PAYLOAD}", cmd.len()));
        }
        if no_reply {
            let seq = self.alloc_seq();
            let req = Frame::new(CH_CTRL, MSG_CMD, 0, seq, 0, cmd.as_bytes().to_vec());
            let wire = encode_frame(&req)?;
            self.transport
                .set_write_timeout(Some(retry_timeout))
                .map_err(|e| format!("set_write_timeout failed: {e}"))?;
            self.transport
                .write_all(&wire)
                .map_err(|e| format!("write failed: {e}"))?;
            self.transport
                .flush()
                .map_err(|e| format!("flush failed: {e}"))?;
            return Ok(CmdResult {
                cmd: cmd.to_string(),
                seq,
                attempts: 1,
                rtt_ms: 0,
                response: String::new(),
                is_error: false,
                noise_bytes: 0,
                bad_frames: 0,
            });
        }

        let base_noise = self.decoder.rx_noise_bytes;
        let base_bad = self.decoder.rx_bad_frames;
        let (reply, attempts, rtt_ms) = self.request(
            CH_CTRL,
            MSG_CMD,
            cmd.as_bytes().to_vec(),
            &[MSG_RESP],
            retry_timeout,
            max_retries,
        )?;
        Ok(CmdResult {
            cmd: cmd.to_string(),
            seq: reply.ack,
            attempts,
            rtt_ms,
            response: String::from_utf8_lossy(&reply.payload).into_owned(),
            is_error: reply.is_err(),
            noise_bytes: self.decoder.rx_noise_bytes - base_noise,
            bad_frames: self.decoder.rx_bad_frames - base_bad,
        })
    }

    pub fn transfer_put(
        &mut self,
        name: &str,
        data: &[u8],
        chunk_size: usize,
        verify: bool,
        retry_timeout: Duration,
        max_retries: u32,
    ) -> Result<TransferResult, String> {
        if chunk_size == 0 || chunk_size > MAX_PAYLOAD - 4 {
            return Err(format!("chunk_size must be in 1..={}", MAX_PAYLOAD - 4));
        }
        let name_bytes = name.as_bytes();
        if name_bytes.len() > 64 {
            return Err("remote name length exceeds 64 bytes".to_string());
        }

        let start = Instant::now();
        let base_noise = self.decoder.rx_noise_bytes;
        let base_bad = self.decoder.rx_bad_frames;
        let total_crc = crc32(data);
        let mut total_retries = 0u32;

        // XFER_BEGIN: total_len (u32 LE) + total_crc (u32 LE) + name_len (u8) + name
        let mut begin_payload = Vec::with_capacity(9 + name_bytes.len());
        begin_payload.extend_from_slice(&(data.len() as u32).to_le_bytes());
        begin_payload.extend_from_slice(&total_crc.to_le_bytes());
        begin_payload.push(name_bytes.len() as u8);
        begin_payload.extend_from_slice(name_bytes);

        let (_, attempts, _) = self.request(
            CH_XFER,
            MSG_XFER_BEGIN,
            begin_payload,
            &[MSG_ACK],
            retry_timeout,
            max_retries,
        )?;
        total_retries += attempts.saturating_sub(1);

        // XFER_DATA chunks
        let mut chunks = 0u32;
        let mut offset = 0usize;
        while offset < data.len() {
            let end = (offset + chunk_size).min(data.len());
            let mut chunk_payload = Vec::with_capacity(4 + (end - offset));
            chunk_payload.extend_from_slice(&(offset as u32).to_le_bytes());
            chunk_payload.extend_from_slice(&data[offset..end]);

            let (_, attempts, _) = self.request(
                CH_XFER,
                MSG_XFER_DATA,
                chunk_payload,
                &[MSG_ACK],
                retry_timeout,
                max_retries,
            )?;
            total_retries += attempts.saturating_sub(1);
            chunks += 1;
            offset = end;
        }

        // XFER_END
        let (end_ack, attempts, _) = self.request(
            CH_XFER,
            MSG_XFER_END,
            total_crc.to_le_bytes().to_vec(),
            &[MSG_ACK],
            retry_timeout,
            max_retries,
        )?;
        total_retries += attempts.saturating_sub(1);

        if end_ack.payload.len() >= 8 {
            let remote_len = u32::from_le_bytes([
                end_ack.payload[0],
                end_ack.payload[1],
                end_ack.payload[2],
                end_ack.payload[3],
            ]) as usize;
            let remote_crc = u32::from_le_bytes([
                end_ack.payload[4],
                end_ack.payload[5],
                end_ack.payload[6],
                end_ack.payload[7],
            ]);
            if remote_len != data.len() || remote_crc != total_crc {
                return Err(format!(
                    "target XFER_END mismatch: len={remote_len} (expected {}), crc=0x{remote_crc:08x} (expected 0x{total_crc:08x})",
                    data.len()
                ));
            }
        }

        let mut verified = false;
        if verify {
            let (readback, read_res) = self.transfer_get(chunk_size, retry_timeout, max_retries)?;
            total_retries += read_res.retries;
            if readback != data {
                return Err(format!(
                    "verify readback mismatch: got {} bytes (crc 0x{:08x}), expected {} bytes (crc 0x{:08x})",
                    readback.len(),
                    crc32(&readback),
                    data.len(),
                    total_crc
                ));
            }
            verified = true;
        }

        Ok(TransferResult {
            direction: "put".to_string(),
            name: name.to_string(),
            bytes: data.len(),
            crc32: total_crc,
            chunks,
            retries: total_retries,
            verified,
            noise_bytes: self.decoder.rx_noise_bytes - base_noise,
            bad_frames: self.decoder.rx_bad_frames - base_bad,
            elapsed_ms: start.elapsed().as_millis() as u64,
        })
    }

    pub fn transfer_get(
        &mut self,
        chunk_size: usize,
        retry_timeout: Duration,
        max_retries: u32,
    ) -> Result<(Vec<u8>, TransferResult), String> {
        if chunk_size == 0 || chunk_size > MAX_PAYLOAD - 4 {
            return Err(format!("chunk_size must be in 1..={}", MAX_PAYLOAD - 4));
        }

        let start = Instant::now();
        let base_noise = self.decoder.rx_noise_bytes;
        let base_bad = self.decoder.rx_bad_frames;
        let mut out = Vec::new();
        let mut offset: u32 = 0;
        let mut chunks = 0u32;
        let mut total_retries = 0u32;

        loop {
            let mut req_payload = Vec::with_capacity(6);
            req_payload.extend_from_slice(&offset.to_le_bytes());
            req_payload.extend_from_slice(&(chunk_size as u16).to_le_bytes());

            let (resp, attempts, _) = self.request(
                CH_XFER,
                MSG_XFER_READ_REQ,
                req_payload,
                &[MSG_XFER_READ_RESP],
                retry_timeout,
                max_retries,
            )?;
            total_retries += attempts.saturating_sub(1);

            if resp.payload.len() < 4 {
                return Err("malformed XFER_READ_RESP (too short)".to_string());
            }
            let resp_off = u32::from_le_bytes([
                resp.payload[0],
                resp.payload[1],
                resp.payload[2],
                resp.payload[3],
            ]);
            if resp_off != offset {
                return Err(format!(
                    "XFER_READ_RESP offset mismatch: got {resp_off}, expected {offset}"
                ));
            }
            let chunk = &resp.payload[4..];
            out.extend_from_slice(chunk);
            offset = offset.saturating_add(chunk.len() as u32);
            chunks += 1;

            if resp.is_final() || chunk.is_empty() {
                break;
            }
        }

        let checksum = crc32(&out);
        let res = TransferResult {
            direction: "get".to_string(),
            name: String::new(),
            bytes: out.len(),
            crc32: checksum,
            chunks,
            retries: total_retries,
            verified: true,
            noise_bytes: self.decoder.rx_noise_bytes - base_noise,
            bad_frames: self.decoder.rx_bad_frames - base_bad,
            elapsed_ms: start.elapsed().as_millis() as u64,
        };
        Ok((out, res))
    }
}

/// Capture raw noisy console output (optionally stripping valid in-band `SBMC/1` frames).
pub fn capture_console<T: Transport>(
    transport: &mut T,
    duration: Duration,
    max_bytes: usize,
    until: Option<&str>,
    send_text: Option<&str>,
    strip_frames: bool,
) -> Result<ConsoleResult, String> {
    if let Some(txt) = send_text {
        let _ = transport.set_write_timeout(Some(duration.min(Duration::from_secs(2))));
        transport
            .write_all(txt.as_bytes())
            .map_err(|e| format!("console write failed: {e}"))?;
        let _ = transport.flush();
    }

    let deadline = Instant::now() + duration;
    let mut raw_buf = Vec::new();
    let mut dec = StreamDecoder::new();
    let mut frames_stripped = 0u64;
    let mut read_buf = [0u8; 512];
    let mut matched = false;

    while Instant::now() < deadline && raw_buf.len() < max_bytes {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let slice_timeout = remaining.min(Duration::from_millis(50));
        let _ = transport.set_read_timeout(Some(slice_timeout));

        match transport.read(&mut read_buf) {
            Ok(0) => break,
            Ok(n) => {
                if strip_frames {
                    for ev in dec.feed(&read_buf[..n], true) {
                        match ev {
                            DecoderEvent::Frame(f) => {
                                frames_stripped += 1;
                                if f.channel == CH_CONSOLE {
                                    raw_buf.extend_from_slice(&f.payload);
                                }
                            }
                            DecoderEvent::Noise(bytes) => {
                                raw_buf.extend_from_slice(&bytes);
                            }
                        }
                    }
                } else {
                    raw_buf.extend_from_slice(&read_buf[..n]);
                }

                if raw_buf.len() > max_bytes {
                    raw_buf.truncate(max_bytes);
                }

                if let Some(needle) = until {
                    let text = String::from_utf8_lossy(&raw_buf);
                    if text.contains(needle) {
                        matched = true;
                        break;
                    }
                }
            }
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

    if strip_frames {
        let tail = dec.flush_tail();
        if !tail.is_empty() && raw_buf.len() < max_bytes {
            let take = (max_bytes - raw_buf.len()).min(tail.len());
            raw_buf.extend_from_slice(&tail[..take]);
        }
    }

    let text = String::from_utf8_lossy(&raw_buf).into_owned();
    if let Some(needle) = until {
        if text.contains(needle) {
            matched = true;
        }
    }

    Ok(ConsoleResult {
        bytes: raw_buf.len(),
        matched,
        frames_stripped,
        text,
    })
}
