//! Wire protocol implementation for Serial-BMC (`SBMC/1`).
//!
//! Bit-for-bit compatible with `target-c99/sbmc_proto.{h,c}`:
//! Wire envelope: `[0x00] [COBS(header[12] || payload[0..=256] || crc32_le[4])] [0x00]`.

pub const MAGIC_0: u8 = 0x53; // 'S'
pub const MAGIC_1: u8 = 0x42; // 'B'
pub const VERSION: u8 = 0x01;

pub const HEADER_LEN: usize = 12;
pub const CRC_LEN: usize = 4;
pub const SHA256_LEN: usize = 32;
pub const MIN_DECODED_LEN: usize = HEADER_LEN + CRC_LEN;
pub const MAX_PAYLOAD: usize = 256;
pub const MAX_DECODED_LEN: usize = HEADER_LEN + MAX_PAYLOAD + CRC_LEN; // 272
pub const MAX_WIRE_BODY: usize = 280;
pub const MAX_WIRE_FRAME: usize = 288;

pub const CH_CONSOLE: u8 = 0;
pub const CH_CTRL: u8 = 1;
pub const CH_XFER: u8 = 2;
pub const CH_EVENT: u8 = 3;

pub const MSG_PING: u8 = 0x01;
pub const MSG_PONG: u8 = 0x02;
pub const MSG_ACK: u8 = 0x03;
pub const MSG_NACK: u8 = 0x04;
pub const MSG_CMD: u8 = 0x10;
pub const MSG_RESP: u8 = 0x11;
pub const MSG_XFER_BEGIN: u8 = 0x20;
pub const MSG_XFER_DATA: u8 = 0x21;
pub const MSG_XFER_END: u8 = 0x22;
pub const MSG_XFER_READ_REQ: u8 = 0x23;
pub const MSG_XFER_READ_RESP: u8 = 0x24;
pub const MSG_XFER_STAT: u8 = 0x25;
pub const MSG_CONSOLE_DATA: u8 = 0x30;
pub const MSG_EVENT: u8 = 0x31;

pub const FLAG_ACK_REQ: u8 = 0x01;
pub const FLAG_MORE: u8 = 0x02;
pub const FLAG_ERR: u8 = 0x04;
pub const FLAG_FINAL: u8 = 0x08;

pub const ERR_UNKNOWN_CMD: u8 = 0x01;
pub const ERR_BAD_ARGS: u8 = 0x02;
pub const ERR_TOO_LARGE: u8 = 0x03;
pub const ERR_OUT_OF_RANGE: u8 = 0x04;
pub const ERR_CRC_MISMATCH: u8 = 0x05;
pub const ERR_NO_XFER: u8 = 0x06;
pub const ERR_BUSY: u8 = 0x07;
pub const ERR_SHA256_MISMATCH: u8 = 0x08;

/// Decoded `SBMC/1` frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub channel: u8,
    pub msg_type: u8,
    pub flags: u8,
    pub seq: u16,
    pub ack: u16,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn new(channel: u8, msg_type: u8, flags: u8, seq: u16, ack: u16, payload: Vec<u8>) -> Self {
        Self {
            channel,
            msg_type,
            flags,
            seq,
            ack,
            payload,
        }
    }

    pub fn is_err(&self) -> bool {
        (self.flags & FLAG_ERR) != 0
    }

    pub fn is_final(&self) -> bool {
        (self.flags & FLAG_FINAL) != 0
    }
}

/// 16-entry nibble table matching `target-c99/sbmc_proto.c` (IEEE 802.3 poly 0xEDB88320).
const CRC32_NIBBLE: [u32; 16] = [
    0x0000_0000,
    0x1DB7_1064,
    0x3B6E_20C8,
    0x26D9_30AC,
    0x76DC_4190,
    0x6B6B_51F4,
    0x4DB2_6158,
    0x5005_713C,
    0xEDB8_8320,
    0xF00F_9344,
    0xD6D6_A3E8,
    0xCB61_B38C,
    0x9B64_C2B0,
    0x86D3_D2D4,
    0xA00A_E278,
    0xBDBD_F21C,
];

/// Compute IEEE 802.3 CRC-32 (`crc32(b"123456789") == 0xCBF43926`).
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= b as u32;
        crc = (crc >> 4) ^ CRC32_NIBBLE[(crc & 0x0F) as usize];
        crc = (crc >> 4) ^ CRC32_NIBBLE[(crc & 0x0F) as usize];
    }
    crc ^ 0xFFFF_FFFF
}

/// Standard COBS encode. Output contains no `0x00` bytes.
pub fn cobs_encode(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() + (input.len() / 254) + 2);
    out.push(0); // placeholder for first code byte
    let mut code_idx = 0usize;
    let mut code: u8 = 1;

    for &b in input {
        if b == 0 {
            out[code_idx] = code;
            code_idx = out.len();
            out.push(0);
            code = 1;
        } else {
            out.push(b);
            code += 1;
            if code == 0xFF {
                out[code_idx] = code;
                code_idx = out.len();
                out.push(0);
                code = 1;
            }
        }
    }
    out[code_idx] = code;
    out
}

/// Standard COBS decode. Returns `None` on invalid framing or embedded `0x00`.
pub fn cobs_decode(input: &[u8]) -> Option<Vec<u8>> {
    if input.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(input.len());
    let mut read_idx = 0usize;

    while read_idx < input.len() {
        let code = input[read_idx];
        if code == 0 {
            return None;
        }
        let step = code as usize;
        if step > input.len() - read_idx {
            return None;
        }
        read_idx += 1;

        for _ in 1..step {
            let b = input[read_idx];
            if b == 0 {
                return None;
            }
            out.push(b);
            read_idx += 1;
        }

        if code < 0xFF && read_idx < input.len() {
            out.push(0);
        }
    }
    Some(out)
}

/// Encode a `Frame` into `[0x00][COBS(header || payload || crc32)][0x00]`.
pub fn encode_frame(frame: &Frame) -> Result<Vec<u8>, String> {
    if frame.payload.len() > MAX_PAYLOAD {
        return Err(format!(
            "payload length {} exceeds max {}",
            frame.payload.len(),
            MAX_PAYLOAD
        ));
    }

    let mut raw = Vec::with_capacity(HEADER_LEN + frame.payload.len() + CRC_LEN);
    raw.push(MAGIC_0);
    raw.push(MAGIC_1);
    raw.push(VERSION);
    raw.push(frame.channel);
    raw.push(frame.msg_type);
    raw.push(frame.flags);
    raw.extend_from_slice(&frame.seq.to_le_bytes());
    raw.extend_from_slice(&frame.ack.to_le_bytes());
    raw.extend_from_slice(&(frame.payload.len() as u16).to_le_bytes());
    raw.extend_from_slice(&frame.payload);

    let crc = crc32(&raw);
    raw.extend_from_slice(&crc.to_le_bytes());

    let cobs = cobs_encode(&raw);
    let mut wire = Vec::with_capacity(cobs.len() + 2);
    wire.push(0x00);
    wire.extend_from_slice(&cobs);
    wire.push(0x00);
    Ok(wire)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    BadCobs,
    BadLength,
    BadMagicOrVersion,
    BadCrc,
}

/// Decode a COBS-encoded frame body (between `0x00` delimiters).
pub fn decode_body(cobs_body: &[u8]) -> Result<Frame, DecodeError> {
    if cobs_body.is_empty() || cobs_body.len() > MAX_WIRE_BODY {
        return Err(DecodeError::BadLength);
    }
    let raw = cobs_decode(cobs_body).ok_or(DecodeError::BadCobs)?;
    if raw.len() < MIN_DECODED_LEN || raw.len() > MAX_DECODED_LEN {
        return Err(DecodeError::BadLength);
    }
    if raw[0] != MAGIC_0 || raw[1] != MAGIC_1 || raw[2] != VERSION {
        return Err(DecodeError::BadMagicOrVersion);
    }
    let payload_len = u16::from_le_bytes([raw[10], raw[11]]) as usize;
    if payload_len > MAX_PAYLOAD || HEADER_LEN + payload_len + CRC_LEN != raw.len() {
        return Err(DecodeError::BadLength);
    }
    let crc_offset = HEADER_LEN + payload_len;
    let expected_crc = u32::from_le_bytes([
        raw[crc_offset],
        raw[crc_offset + 1],
        raw[crc_offset + 2],
        raw[crc_offset + 3],
    ]);
    let actual_crc = crc32(&raw[..crc_offset]);
    if actual_crc != expected_crc {
        return Err(DecodeError::BadCrc);
    }

    Ok(Frame {
        channel: raw[3],
        msg_type: raw[4],
        flags: raw[5],
        seq: u16::from_le_bytes([raw[6], raw[7]]),
        ack: u16::from_le_bytes([raw[8], raw[9]]),
        payload: raw[HEADER_LEN..crc_offset].to_vec(),
    })
}

/// Event yielded by `StreamDecoder::feed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecoderEvent {
    Frame(Frame),
    Noise(Vec<u8>),
}

/// Streaming anti-`printk` frame decoder that separates valid `SBMC/1` frames
/// from arbitrary interleaved ASCII/binary garbage.
#[derive(Debug, Default)]
pub struct StreamDecoder {
    buf: Vec<u8>,
    overflow: bool,
    pub rx_frames: u64,
    pub rx_bad_frames: u64,
    pub rx_crc_errors: u64,
    pub rx_noise_bytes: u64,
}

impl StreamDecoder {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(MAX_WIRE_BODY),
            ..Self::default()
        }
    }

    /// Feed a slice of raw wire bytes, emitting decoded frames and (optionally) noise chunks.
    pub fn feed(&mut self, bytes: &[u8], capture_noise: bool) -> Vec<DecoderEvent> {
        let mut events = Vec::new();
        let mut overflow_noise = Vec::new();

        for &b in bytes {
            if b == 0x00 {
                if !overflow_noise.is_empty() {
                    events.push(DecoderEvent::Noise(std::mem::take(&mut overflow_noise)));
                }
                if self.overflow {
                    self.overflow = false;
                    self.buf.clear();
                    self.rx_bad_frames += 1;
                    continue;
                }
                if self.buf.is_empty() {
                    continue;
                }
                match decode_body(&self.buf) {
                    Ok(frame) => {
                        self.buf.clear();
                        self.rx_frames += 1;
                        events.push(DecoderEvent::Frame(frame));
                    }
                    Err(err) => {
                        let seg_len = self.buf.len() as u64;
                        self.rx_bad_frames += 1;
                        if err == DecodeError::BadCrc {
                            self.rx_crc_errors += 1;
                        }
                        self.rx_noise_bytes += seg_len;
                        if capture_noise {
                            events.push(DecoderEvent::Noise(std::mem::take(&mut self.buf)));
                        } else {
                            self.buf.clear();
                        }
                    }
                }
            } else if self.overflow {
                self.rx_noise_bytes += 1;
                if capture_noise {
                    overflow_noise.push(b);
                }
            } else if self.buf.len() < MAX_WIRE_BODY {
                self.buf.push(b);
            } else {
                // Overflowed without seeing 0x00: flush accumulated noise and enter overflow state.
                self.rx_noise_bytes += (self.buf.len() + 1) as u64;
                if capture_noise {
                    overflow_noise.extend_from_slice(&self.buf);
                    overflow_noise.push(b);
                }
                self.buf.clear();
                self.overflow = true;
            }
        }

        if !overflow_noise.is_empty() {
            events.push(DecoderEvent::Noise(overflow_noise));
        }

        events
    }

    /// Flush any trailing unframed bytes (useful at end of `console --strip-frames` capture).
    pub fn flush_tail(&mut self) -> Vec<u8> {
        self.overflow = false;
        std::mem::take(&mut self.buf)
    }
}

pub fn nack_error_name(code: u8) -> &'static str {
    match code {
        ERR_UNKNOWN_CMD => "UNKNOWN_CMD",
        ERR_BAD_ARGS => "BAD_ARGS",
        ERR_TOO_LARGE => "TOO_LARGE",
        ERR_OUT_OF_RANGE => "OUT_OF_RANGE",
        ERR_CRC_MISMATCH => "CRC_MISMATCH",
        ERR_NO_XFER => "NO_XFER",
        ERR_BUSY => "BUSY",
        ERR_SHA256_MISMATCH => "SHA256_MISMATCH",
        _ => "UNKNOWN_ERR",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_standard_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0x0000_0000);
    }

    #[test]
    fn cobs_edge_cases() {
        let cases: Vec<Vec<u8>> = vec![
            vec![0; 16],
            (1u8..=254u8).collect(),
            {
                let mut v: Vec<u8> = (1u8..=254u8).collect();
                v.push(0);
                v
            },
            (0..272).map(|i| ((i % 250) + 1) as u8).collect(),
            (0..272).map(|i| (i % 7) as u8).collect(),
        ];
        for c in cases {
            let enc = cobs_encode(&c);
            assert!(!enc.contains(&0), "COBS output must never contain 0x00");
            let dec = cobs_decode(&enc).expect("COBS decode failed");
            assert_eq!(dec, c);
        }
    }

    #[test]
    fn decoder_survives_overflow_and_interleaved_printk() {
        let f1 = Frame::new(CH_CTRL, MSG_PING, FLAG_ACK_REQ, 1, 0, b"abc".to_vec());
        let f2 = Frame::new(CH_CTRL, MSG_CMD, FLAG_ACK_REQ, 2, 0, b"info".to_vec());
        let w1 = encode_frame(&f1).unwrap();
        let w2 = encode_frame(&f2).unwrap();

        let mut stream = Vec::new();
        stream.extend_from_slice(&vec![b'X'; 3000]); // triggers overflow
        stream.extend_from_slice(&w1);
        stream.extend_from_slice(b"[  12.345] printk: irq storm\n");
        let mut corrupt = w1.clone();
        corrupt[4] ^= 0xFF;
        stream.extend_from_slice(&corrupt);
        stream.extend_from_slice(&w2);

        let mut dec = StreamDecoder::new();
        let mut frames = Vec::new();
        for chunk in stream.chunks(13) {
            for ev in dec.feed(chunk, false) {
                if let DecoderEvent::Frame(f) = ev {
                    frames.push(f);
                }
            }
        }
        assert_eq!(frames, vec![f1, f2]);
        assert!(dec.rx_bad_frames >= 2);
        assert!(dec.rx_noise_bytes >= 3000);
    }
}
