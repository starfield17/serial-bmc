//! ARQ stop-and-wait & selective-repeat sliding-window client, multiplexed channel
//! operations, CRC32 + SHA-256 verified file transfer, and noisy console capture.

use std::io::ErrorKind;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::proto::{
    crc32, encode_frame, nack_error_name, DecoderEvent, Frame, StreamDecoder, CH_CONSOLE, CH_CTRL,
    CH_EVENT, CH_XFER, ERR_UNKNOWN_CMD, FLAG_ACK_REQ, MAX_PAYLOAD, MSG_ACK, MSG_CMD, MSG_NACK,
    MSG_PING, MSG_PONG, MSG_RESP, MSG_XFER_BEGIN, MSG_XFER_DATA, MSG_XFER_END, MSG_XFER_READ_REQ,
    MSG_XFER_READ_RESP, MSG_XFER_STAT, SHA256_LEN,
};
use crate::sha256::{sha256, sha256_hex};
use crate::transport::Transport;

pub const MAX_XFER_WINDOW: usize = 8;

#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub seq: u16,
    pub attempts: u32,
    pub rtt_ms: u64,
    pub payload: String,
    pub noise_bytes: u64,
    pub bad_frames: u64,
    pub reconnects: u32,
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
    pub reconnects: u32,
}

#[derive(Debug, Clone)]
pub struct XferStat {
    pub name: String,
    pub bytes: usize,
    pub crc32: u32,
    pub sha256: [u8; SHA256_LEN],
}

#[derive(Debug, Clone)]
pub struct TransferResult {
    pub direction: String,
    pub name: String,
    pub bytes: usize,
    pub crc32: u32,
    pub sha256: String,
    pub chunks: u32,
    pub window: u32,
    pub retries: u32,
    pub verified: bool,
    pub noise_bytes: u64,
    pub bad_frames: u64,
    pub reconnects: u32,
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
    let mixed =
        ((nanos ^ (nanos >> 16) ^ (pid.wrapping_mul(2654435761))) as u16).wrapping_add(salt);
    if mixed == 0 {
        1
    } else {
        mixed
    }
}

struct InFlightPut {
    seq: u16,
    offset: usize,
    wire: Vec<u8>,
    sent_at: Instant,
    attempts: u32,
}

struct InFlightGet {
    seq: u16,
    offset: usize,
    expected_len: usize,
    wire: Vec<u8>,
    sent_at: Instant,
    attempts: u32,
}

enum RequestOutcome {
    Frame(Frame, u32, u64),
    Nack(u8, String),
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

    fn request_raw(
        &mut self,
        channel: u8,
        msg_type: u8,
        payload: Vec<u8>,
        expected_types: &[u8],
        retry_timeout: Duration,
        max_retries: u32,
    ) -> Result<RequestOutcome, String> {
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
            let seen_reconnects = self.transport.reconnect_count();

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
                                        return Ok(RequestOutcome::Nack(code, detail));
                                    }
                                    if expected_types.contains(&f.msg_type) {
                                        let rtt_ms = total_start.elapsed().as_millis() as u64;
                                        return Ok(RequestOutcome::Frame(f, attempt, rtt_ms));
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
                        if self.transport.reconnect_count() > seen_reconnects {
                            // Reconnected on a fresh serial device: retransmit immediately.
                            break;
                        }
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
        match self.request_raw(
            channel,
            msg_type,
            payload,
            expected_types,
            retry_timeout,
            max_retries,
        )? {
            RequestOutcome::Frame(f, attempts, rtt) => Ok((f, attempts, rtt)),
            RequestOutcome::Nack(code, detail) => Err(format!(
                "target NACK ({} / 0x{:02x}): {}",
                nack_error_name(code),
                code,
                detail
            )),
        }
    }

    pub fn probe(
        &mut self,
        payload: &str,
        retry_timeout: Duration,
        max_retries: u32,
    ) -> Result<ProbeResult, String> {
        let base_noise = self.decoder.rx_noise_bytes;
        let base_bad = self.decoder.rx_bad_frames;
        let base_rec = self.transport.reconnect_count();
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
            reconnects: self.transport.reconnect_count().saturating_sub(base_rec),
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
            return Err(format!(
                "command length {} exceeds max {MAX_PAYLOAD}",
                cmd.len()
            ));
        }
        let base_rec = self.transport.reconnect_count();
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
                reconnects: self.transport.reconnect_count().saturating_sub(base_rec),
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
            reconnects: self.transport.reconnect_count().saturating_sub(base_rec),
        })
    }

    /// Query stored transfer metadata (`XFER_STAT`).
    /// Returns `Ok(None)` if a legacy target does not support `XFER_STAT` (`ERR_UNKNOWN_CMD`).
    pub fn xfer_stat(
        &mut self,
        retry_timeout: Duration,
        max_retries: u32,
    ) -> Result<(Option<XferStat>, u32), String> {
        match self.request_raw(
            CH_XFER,
            MSG_XFER_STAT,
            Vec::new(),
            &[MSG_ACK],
            retry_timeout,
            max_retries,
        )? {
            RequestOutcome::Frame(ack, attempts, _) => {
                if ack.payload.len() < 9 + SHA256_LEN {
                    return Err("malformed XFER_STAT ACK (too short)".to_string());
                }
                let bytes = u32::from_le_bytes(ack.payload[0..4].try_into().unwrap()) as usize;
                let crc = u32::from_le_bytes(ack.payload[4..8].try_into().unwrap());
                let mut digest = [0u8; SHA256_LEN];
                digest.copy_from_slice(&ack.payload[8..8 + SHA256_LEN]);
                let name_len = ack.payload[8 + SHA256_LEN] as usize;
                let name_start = 9 + SHA256_LEN;
                if name_start + name_len > ack.payload.len() {
                    return Err("malformed XFER_STAT ACK (name truncated)".to_string());
                }
                let name = String::from_utf8_lossy(&ack.payload[name_start..name_start + name_len])
                    .into_owned();
                Ok((
                    Some(XferStat {
                        name,
                        bytes,
                        crc32: crc,
                        sha256: digest,
                    }),
                    attempts.saturating_sub(1),
                ))
            }
            RequestOutcome::Nack(ERR_UNKNOWN_CMD, _) => Ok((None, 0)),
            RequestOutcome::Nack(code, detail) => Err(format!(
                "target NACK ({} / 0x{:02x}): {}",
                nack_error_name(code),
                code,
                detail
            )),
        }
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
        self.transfer_put_windowed(
            name,
            data,
            chunk_size,
            1,
            verify,
            retry_timeout,
            max_retries,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn transfer_put_windowed(
        &mut self,
        name: &str,
        data: &[u8],
        chunk_size: usize,
        window: usize,
        verify: bool,
        retry_timeout: Duration,
        max_retries: u32,
    ) -> Result<TransferResult, String> {
        if chunk_size == 0 || chunk_size > MAX_PAYLOAD - 4 {
            return Err(format!("chunk_size must be in 1..={}", MAX_PAYLOAD - 4));
        }
        if window == 0 || window > MAX_XFER_WINDOW {
            return Err(format!("window must be in 1..={MAX_XFER_WINDOW}"));
        }
        let name_bytes = name.as_bytes();
        if name_bytes.len() > 64 {
            return Err("remote name length exceeds 64 bytes".to_string());
        }

        let start = Instant::now();
        let base_noise = self.decoder.rx_noise_bytes;
        let base_bad = self.decoder.rx_bad_frames;
        let base_rec = self.transport.reconnect_count();
        let total_crc = crc32(data);
        let total_sha = sha256(data);
        let total_sha_hex = sha256_hex(&total_sha);
        let mut total_retries = 0u32;

        // XFER_BEGIN: total_len (4) + total_crc (4) + name_len (1) + name + total_sha256 (32)
        let mut begin_payload = Vec::with_capacity(9 + name_bytes.len() + SHA256_LEN);
        begin_payload.extend_from_slice(&(data.len() as u32).to_le_bytes());
        begin_payload.extend_from_slice(&total_crc.to_le_bytes());
        begin_payload.push(name_bytes.len() as u8);
        begin_payload.extend_from_slice(name_bytes);
        begin_payload.extend_from_slice(&total_sha);

        let (_, attempts, _) = self.request(
            CH_XFER,
            MSG_XFER_BEGIN,
            begin_payload,
            &[MSG_ACK],
            retry_timeout,
            max_retries,
        )?;
        total_retries += attempts.saturating_sub(1);

        // Build chunk offsets
        let mut chunk_ranges: Vec<(usize, usize)> = Vec::new();
        let mut off = 0usize;
        while off < data.len() {
            let end = (off + chunk_size).min(data.len());
            chunk_ranges.push((off, end));
            off = end;
        }
        let chunks = chunk_ranges.len() as u32;

        // Selective-repeat sliding window (window == 1 is stop-and-wait)
        let max_attempts = max_retries.saturating_add(1);
        let mut next_idx = 0usize;
        let mut in_flight: Vec<InFlightPut> = Vec::with_capacity(window);
        let mut read_buf = [0u8; 512];
        let mut seen_reconnects = self.transport.reconnect_count();

        while next_idx < chunk_ranges.len() || !in_flight.is_empty() {
            // Fill window up to `window` unacknowledged chunks
            while in_flight.len() < window && next_idx < chunk_ranges.len() {
                let (c_start, c_end) = chunk_ranges[next_idx];
                next_idx += 1;
                let seq = self.alloc_seq();
                let mut payload = Vec::with_capacity(4 + (c_end - c_start));
                payload.extend_from_slice(&(c_start as u32).to_le_bytes());
                payload.extend_from_slice(&data[c_start..c_end]);
                let frame = Frame::new(CH_XFER, MSG_XFER_DATA, FLAG_ACK_REQ, seq, 0, payload);
                let wire = encode_frame(&frame)?;
                self.transport
                    .set_write_timeout(Some(retry_timeout))
                    .map_err(|e| format!("set_write_timeout failed: {e}"))?;
                self.transport
                    .write_all(&wire)
                    .map_err(|e| format!("write failed for chunk offset={c_start}: {e}"))?;
                self.transport
                    .flush()
                    .map_err(|e| format!("flush failed for chunk offset={c_start}: {e}"))?;
                in_flight.push(InFlightPut {
                    seq,
                    offset: c_start,
                    wire,
                    sent_at: Instant::now(),
                    attempts: 1,
                });
            }

            // Retransmit any expired slots
            let now = Instant::now();
            for slot in &mut in_flight {
                if now.duration_since(slot.sent_at) >= retry_timeout {
                    if slot.attempts >= max_attempts {
                        return Err(format!(
                            "timeout waiting for XFER_DATA ACK seq={} offset={} after {} attempts (noise_bytes={}, bad_frames={})",
                            slot.seq,
                            slot.offset,
                            slot.attempts,
                            self.decoder.rx_noise_bytes,
                            self.decoder.rx_bad_frames
                        ));
                    }
                    self.transport
                        .set_write_timeout(Some(retry_timeout))
                        .map_err(|e| format!("set_write_timeout failed: {e}"))?;
                    self.transport.write_all(&slot.wire).map_err(|e| {
                        format!("retransmit write failed offset={}: {e}", slot.offset)
                    })?;
                    self.transport.flush().map_err(|e| {
                        format!("retransmit flush failed offset={}: {e}", slot.offset)
                    })?;
                    slot.attempts += 1;
                    slot.sent_at = Instant::now();
                    total_retries += 1;
                }
            }

            // Compute tight read slice bounded by earliest in-flight timeout
            let now = Instant::now();
            let mut min_rem = retry_timeout;
            for slot in &in_flight {
                let elapsed = now.duration_since(slot.sent_at);
                let rem = retry_timeout.saturating_sub(elapsed);
                if rem < min_rem {
                    min_rem = rem;
                }
            }
            let slice_timeout = min_rem.clamp(Duration::from_millis(2), Duration::from_millis(25));
            let _ = self.transport.set_read_timeout(Some(slice_timeout));

            match self.transport.read(&mut read_buf) {
                Ok(0) => {
                    return Err("transport EOF during XFER_DATA".to_string());
                }
                Ok(n) => {
                    for ev in self.decoder.feed(&read_buf[..n], false) {
                        if let DecoderEvent::Frame(f) = ev {
                            if f.channel == CH_EVENT {
                                self.events
                                    .push(String::from_utf8_lossy(&f.payload).into_owned());
                                continue;
                            }
                            if f.channel == CH_CONSOLE {
                                continue;
                            }
                            if let Some(pos) = in_flight.iter().position(|s| s.seq == f.ack) {
                                if f.msg_type == MSG_NACK {
                                    let code = f.payload.first().copied().unwrap_or(0);
                                    let detail = if f.payload.len() > 1 {
                                        String::from_utf8_lossy(&f.payload[1..]).into_owned()
                                    } else {
                                        String::new()
                                    };
                                    return Err(format!(
                                        "target NACK on XFER_DATA ({} / 0x{:02x}): {}",
                                        nack_error_name(code),
                                        code,
                                        detail
                                    ));
                                }
                                if f.msg_type == MSG_ACK {
                                    if f.payload.len() >= 4 {
                                        let ack_off =
                                            u32::from_le_bytes(f.payload[0..4].try_into().unwrap())
                                                as usize;
                                        if ack_off != in_flight[pos].offset {
                                            return Err(format!(
                                                "XFER_DATA ACK offset mismatch: got {ack_off}, expected {}",
                                                in_flight[pos].offset
                                            ));
                                        }
                                    }
                                    in_flight.remove(pos);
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
                    let cur_rec = self.transport.reconnect_count();
                    if cur_rec > seen_reconnects {
                        seen_reconnects = cur_rec;
                        // Force immediate retransmission of all unacked slots after device reconnect.
                        let expired = Instant::now() - retry_timeout;
                        for slot in &mut in_flight {
                            slot.sent_at = expired;
                        }
                    }
                    continue;
                }
                Err(e) => return Err(format!("read failed during XFER_DATA: {e}")),
            }
        }

        // XFER_END: total_crc (4) + total_sha256 (32)
        let mut end_payload = Vec::with_capacity(4 + SHA256_LEN);
        end_payload.extend_from_slice(&total_crc.to_le_bytes());
        end_payload.extend_from_slice(&total_sha);

        let (end_ack, attempts, _) = self.request(
            CH_XFER,
            MSG_XFER_END,
            end_payload,
            &[MSG_ACK],
            retry_timeout,
            max_retries,
        )?;
        total_retries += attempts.saturating_sub(1);

        if end_ack.payload.len() >= 8 {
            let remote_len = u32::from_le_bytes(end_ack.payload[0..4].try_into().unwrap()) as usize;
            let remote_crc = u32::from_le_bytes(end_ack.payload[4..8].try_into().unwrap());
            if remote_len != data.len() || remote_crc != total_crc {
                return Err(format!(
                    "target XFER_END mismatch: len={remote_len} (expected {}), crc=0x{remote_crc:08x} (expected 0x{total_crc:08x})",
                    data.len()
                ));
            }
        }
        if end_ack.payload.len() >= 8 + SHA256_LEN {
            let remote_sha = &end_ack.payload[8..8 + SHA256_LEN];
            if remote_sha != total_sha {
                let mut arr = [0u8; SHA256_LEN];
                arr.copy_from_slice(remote_sha);
                return Err(format!(
                    "target XFER_END sha256 mismatch: got {}, expected {}",
                    sha256_hex(&arr),
                    total_sha_hex
                ));
            }
        }

        let mut verified = false;
        if verify {
            let (readback, read_res) =
                self.transfer_get_windowed(chunk_size, window, retry_timeout, max_retries)?;
            total_retries += read_res.retries;
            if readback != data {
                return Err(format!(
                    "verify readback mismatch: got {} bytes (crc 0x{:08x}, sha256 {}), expected {} bytes (crc 0x{:08x}, sha256 {})",
                    readback.len(),
                    crc32(&readback),
                    sha256_hex(&sha256(&readback)),
                    data.len(),
                    total_crc,
                    total_sha_hex
                ));
            }
            verified = true;
        }

        Ok(TransferResult {
            direction: "put".to_string(),
            name: name.to_string(),
            bytes: data.len(),
            crc32: total_crc,
            sha256: total_sha_hex,
            chunks,
            window: window as u32,
            retries: total_retries,
            verified,
            noise_bytes: self.decoder.rx_noise_bytes - base_noise,
            bad_frames: self.decoder.rx_bad_frames - base_bad,
            reconnects: self.transport.reconnect_count().saturating_sub(base_rec),
            elapsed_ms: start.elapsed().as_millis() as u64,
        })
    }

    pub fn transfer_get(
        &mut self,
        chunk_size: usize,
        retry_timeout: Duration,
        max_retries: u32,
    ) -> Result<(Vec<u8>, TransferResult), String> {
        self.transfer_get_windowed(chunk_size, 1, retry_timeout, max_retries)
    }

    pub fn transfer_get_windowed(
        &mut self,
        chunk_size: usize,
        window: usize,
        retry_timeout: Duration,
        max_retries: u32,
    ) -> Result<(Vec<u8>, TransferResult), String> {
        if chunk_size == 0 || chunk_size > MAX_PAYLOAD - 4 {
            return Err(format!("chunk_size must be in 1..={}", MAX_PAYLOAD - 4));
        }
        if window == 0 || window > MAX_XFER_WINDOW {
            return Err(format!("window must be in 1..={MAX_XFER_WINDOW}"));
        }

        let start = Instant::now();
        let base_noise = self.decoder.rx_noise_bytes;
        let base_bad = self.decoder.rx_bad_frames;
        let base_rec = self.transport.reconnect_count();
        let mut total_retries = 0u32;

        // Query target metadata for end-to-end CRC32 + SHA-256 verification and windowed reads
        let (stat_opt, stat_retries) = self.xfer_stat(retry_timeout, max_retries)?;
        total_retries += stat_retries;

        let (out, chunks, remote_name, verified) = if let Some(stat) = stat_opt {
            let mut out = vec![0u8; stat.bytes];
            let mut chunk_ranges: Vec<(usize, usize)> = Vec::new();
            let mut off = 0usize;
            while off < stat.bytes {
                let len = chunk_size.min(stat.bytes - off);
                chunk_ranges.push((off, len));
                off += len;
            }
            let chunks = chunk_ranges.len() as u32;

            let max_attempts = max_retries.saturating_add(1);
            let mut next_idx = 0usize;
            let mut in_flight: Vec<InFlightGet> = Vec::with_capacity(window);
            let mut read_buf = [0u8; 512];
            let mut seen_reconnects = self.transport.reconnect_count();

            while next_idx < chunk_ranges.len() || !in_flight.is_empty() {
                while in_flight.len() < window && next_idx < chunk_ranges.len() {
                    let (c_off, c_len) = chunk_ranges[next_idx];
                    next_idx += 1;
                    let seq = self.alloc_seq();
                    let mut req_payload = Vec::with_capacity(6);
                    req_payload.extend_from_slice(&(c_off as u32).to_le_bytes());
                    req_payload.extend_from_slice(&(c_len as u16).to_le_bytes());
                    let frame = Frame::new(
                        CH_XFER,
                        MSG_XFER_READ_REQ,
                        FLAG_ACK_REQ,
                        seq,
                        0,
                        req_payload,
                    );
                    let wire = encode_frame(&frame)?;
                    self.transport
                        .set_write_timeout(Some(retry_timeout))
                        .map_err(|e| format!("set_write_timeout failed: {e}"))?;
                    self.transport
                        .write_all(&wire)
                        .map_err(|e| format!("write failed for read offset={c_off}: {e}"))?;
                    self.transport
                        .flush()
                        .map_err(|e| format!("flush failed for read offset={c_off}: {e}"))?;
                    in_flight.push(InFlightGet {
                        seq,
                        offset: c_off,
                        expected_len: c_len,
                        wire,
                        sent_at: Instant::now(),
                        attempts: 1,
                    });
                }

                let now = Instant::now();
                for slot in &mut in_flight {
                    if now.duration_since(slot.sent_at) >= retry_timeout {
                        if slot.attempts >= max_attempts {
                            return Err(format!(
                                "timeout waiting for XFER_READ_RESP seq={} offset={} after {} attempts (noise_bytes={}, bad_frames={})",
                                slot.seq,
                                slot.offset,
                                slot.attempts,
                                self.decoder.rx_noise_bytes,
                                self.decoder.rx_bad_frames
                            ));
                        }
                        self.transport
                            .set_write_timeout(Some(retry_timeout))
                            .map_err(|e| format!("set_write_timeout failed: {e}"))?;
                        self.transport.write_all(&slot.wire).map_err(|e| {
                            format!("retransmit read failed offset={}: {e}", slot.offset)
                        })?;
                        self.transport.flush().map_err(|e| {
                            format!("retransmit flush failed offset={}: {e}", slot.offset)
                        })?;
                        slot.attempts += 1;
                        slot.sent_at = Instant::now();
                        total_retries += 1;
                    }
                }

                let now = Instant::now();
                let mut min_rem = retry_timeout;
                for slot in &in_flight {
                    let elapsed = now.duration_since(slot.sent_at);
                    let rem = retry_timeout.saturating_sub(elapsed);
                    if rem < min_rem {
                        min_rem = rem;
                    }
                }
                let slice_timeout =
                    min_rem.clamp(Duration::from_millis(2), Duration::from_millis(25));
                let _ = self.transport.set_read_timeout(Some(slice_timeout));

                match self.transport.read(&mut read_buf) {
                    Ok(0) => return Err("transport EOF during XFER_READ".to_string()),
                    Ok(n) => {
                        for ev in self.decoder.feed(&read_buf[..n], false) {
                            if let DecoderEvent::Frame(f) = ev {
                                if f.channel == CH_EVENT {
                                    self.events
                                        .push(String::from_utf8_lossy(&f.payload).into_owned());
                                    continue;
                                }
                                if f.channel == CH_CONSOLE {
                                    continue;
                                }
                                if let Some(pos) = in_flight.iter().position(|s| s.seq == f.ack) {
                                    if f.msg_type == MSG_NACK {
                                        let code = f.payload.first().copied().unwrap_or(0);
                                        let detail = if f.payload.len() > 1 {
                                            String::from_utf8_lossy(&f.payload[1..]).into_owned()
                                        } else {
                                            String::new()
                                        };
                                        return Err(format!(
                                            "target NACK on XFER_READ ({} / 0x{:02x}): {}",
                                            nack_error_name(code),
                                            code,
                                            detail
                                        ));
                                    }
                                    if f.msg_type == MSG_XFER_READ_RESP {
                                        if f.payload.len() < 4 {
                                            return Err(
                                                "malformed XFER_READ_RESP (too short)".to_string()
                                            );
                                        }
                                        let resp_off =
                                            u32::from_le_bytes(f.payload[0..4].try_into().unwrap())
                                                as usize;
                                        let chunk = &f.payload[4..];
                                        let slot = &in_flight[pos];
                                        if resp_off != slot.offset
                                            || chunk.len() != slot.expected_len
                                        {
                                            return Err(format!(
                                                "XFER_READ_RESP mismatch: got off={resp_off} len={}, expected off={} len={}",
                                                chunk.len(),
                                                slot.offset,
                                                slot.expected_len
                                            ));
                                        }
                                        out[slot.offset..slot.offset + chunk.len()]
                                            .copy_from_slice(chunk);
                                        in_flight.remove(pos);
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
                        let cur_rec = self.transport.reconnect_count();
                        if cur_rec > seen_reconnects {
                            seen_reconnects = cur_rec;
                            let expired = Instant::now() - retry_timeout;
                            for slot in &mut in_flight {
                                slot.sent_at = expired;
                            }
                        }
                        continue;
                    }
                    Err(e) => return Err(format!("read failed during XFER_READ: {e}")),
                }
            }

            let actual_crc = crc32(&out);
            let actual_sha = sha256(&out);
            if actual_crc != stat.crc32 || actual_sha != stat.sha256 {
                return Err(format!(
                    "transfer_get integrity mismatch: got crc=0x{actual_crc:08x} sha256={}, expected crc=0x{:08x} sha256={}",
                    sha256_hex(&actual_sha),
                    stat.crc32,
                    sha256_hex(&stat.sha256)
                ));
            }
            (out, chunks, stat.name, true)
        } else {
            // Legacy target fallback (no XFER_STAT support): sequential stop-and-wait
            let mut out = Vec::new();
            let mut offset: u32 = 0;
            let mut chunks = 0u32;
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
                let resp_off = u32::from_le_bytes(resp.payload[0..4].try_into().unwrap());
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
            (out, chunks, String::new(), false)
        };

        let checksum = crc32(&out);
        let digest_hex = sha256_hex(&sha256(&out));
        let res = TransferResult {
            direction: "get".to_string(),
            name: remote_name,
            bytes: out.len(),
            crc32: checksum,
            sha256: digest_hex,
            chunks,
            window: window as u32,
            retries: total_retries,
            verified,
            noise_bytes: self.decoder.rx_noise_bytes - base_noise,
            bad_frames: self.decoder.rx_bad_frames - base_bad,
            reconnects: self.transport.reconnect_count().saturating_sub(base_rec),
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
