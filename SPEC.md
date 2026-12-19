# Serial-BMC (`SBMC/1`) Specification

**"2026 Kermit": Noisy-UART Anti-`printk` Framed Multiplexer & Out-of-Band Agent BMC.**

This specification defines:
1. The `SBMC/1` wire protocol (resyncable COBS + magic + IEEE CRC32 framing, channels, message types, stop-and-wait & selective-repeat sliding-window ARQ, and CRC32 + SHA-256 verified chunked transfer).
2. Dual-serial + QEMU QMP transport bindings.
3. The `sbmc` host CLI (`--json` / `--text`), machine-readable JSON output contract, and zero-dependency stdio JSON-RPC 2.0 MCP server (`sbmc mcp`).
4. The freestanding C99 target core API (`target-c99/sbmc_proto.h` and `target-c99/sbmc_responder.h`) suitable for bare-metal x86/32-bit Multiboot guests (`-m32 -ffreestanding -nostdlib`, `< 15KB` footprint) and hosted POSIX responders.

---

## 1. Wire Framing (`SBMC/1`)

### 1.1 Anti-`printk` Wire Envelope

Every frame on the wire is wrapped in leading and trailing `0x00` (`NUL`) delimiters around a COBS-encoded body:

```text
+------+-----------------------------+------+
| 0x00 |  COBS(header || payload ||  | 0x00 |
| SOF  |       crc32_le)             | EOF  |
+------+-----------------------------+------+
```

Design properties:
- **Zero `0x00` inside COBS body**: Standard Consistent Overhead Byte Stuffing (COBS) guarantees that `0x00` never appears inside the encoded body.
- **Leading `0x00` flushes preceding `printk` text**: Kernel `printk` logs are almost exclusively printable ASCII (`0x09`, `0x0A`, `0x0D`, `0x20..0x7E`) without `0x00`. Always emitting a leading `0x00` forces the receiver to flush any accumulated `printk` text before starting a fresh frame.
- **Instant resync after mid-frame corruption**: If arbitrary ASCII or binary garbage (with or without `0x00`) is injected inside a frame, COBS decode, header validation, length matching, or CRC32 fails; the receiver discards the corrupt segment, counts it, and resynchronizes on the very next `0x00`.
- **Bounded memory**: Maximum decoded frame size is `272` bytes; maximum COBS body is `275` bytes (`SBMC_MAX_WIRE_BODY = 280`, `SBMC_MAX_WIRE_FRAME = 288`). Runs of non-`0x00` noise exceeding `SBMC_MAX_WIRE_BODY` enter an `overflow` state and are skipped/forwarded to the noise sink until the next `0x00` cleanly resets the decoder.
- **Empty segments ignored**: Consecutive `0x00` bytes (such as trailing EOF followed by leading SOF) produce a 0-length segment, which is silently ignored (not counted as an error).

### 1.2 Decoded Frame Layout (Little-Endian)

```text
Offset  Size  Field     Description
------  ----  --------  --------------------------------------------------
0       2     magic     Fixed bytes 0x53, 0x42 ("SB")
2       1     version   Protocol version: 0x01
3       1     channel   Channel ID (Section 2)
4       1     msg_type  Message type (Section 3)
5       1     flags     Bitmask (Section 3.1)
6       2     seq       u16 LE sequence number (1..65535; 0 = unsequenced)
8       2     ack       u16 LE acknowledged sequence number (0 if unused)
10      2     len       u16 LE payload length (0..=256)
12      len   payload   Raw payload bytes
12+len  4     crc32     u32 LE IEEE 802.3 CRC32 over bytes [0 .. 12+len)
```

Constants:
- `SBMC_MAGIC_0 = 0x53` (`'S'`)
- `SBMC_MAGIC_1 = 0x42` (`'B'`)
- `SBMC_VERSION = 0x01`
- `SBMC_HEADER_LEN = 12`
- `SBMC_CRC_LEN = 4`
- `SBMC_SHA256_LEN = 32`
- `SBMC_MIN_DECODED_LEN = 16`
- `SBMC_MAX_PAYLOAD = 256`
- `SBMC_MAX_DECODED_LEN = 272`
- `SBMC_MAX_WIRE_BODY = 280`
- `SBMC_MAX_WIRE_FRAME = 288`

### 1.3 Validation Rules

A decoded segment is accepted as a valid `SBMC/1` frame **if and only if**:
1. COBS decoding succeeds with no embedded `0x00` and exact block boundary match.
2. `16 <= decoded_len <= 272`.
3. `decoded[0] == 0x53 && decoded[1] == 0x42 && decoded[2] == 0x01`.
4. `len <= 256` and `12 + len + 4 == decoded_len`.
5. `crc32_ieee(decoded[0 .. 12+len]) == le32(decoded[12+len .. 16+len])`.

CRC32 specification:
- Standard IEEE 802.3 CRC-32 (reflected polynomial `0xEDB88320`, init `0xFFFFFFFF`, final XOR `0xFFFFFFFF`).
- Test vector: `crc32("123456789") == 0xCBF43926`.

### 1.4 COBS Edge Case Rule

Both Rust and C99 implementations MUST use identical standard COBS:
- Each block starts with a 1-byte `code` in `0x01..=0xFF`, followed by `code - 1` non-zero data bytes.
- When encoding 254 consecutive non-zero bytes, `code = 0xFF` is emitted (representing 254 data bytes with **no** implicit trailing `0x00`), and encoding continues in a new block. If input ends immediately after a 254-byte non-zero block, a final `code = 0x01` (0 data bytes) is emitted and decoded without appending `0x00`.
- When decoding a block with `code < 0xFF` that is **not** the final block in the encoded buffer, an implicit `0x00` byte is appended.

---

## 2. Multiplexed Channels

| ID | Name | Purpose |
|---:|---|---|
| `0` | `SBMC_CH_CONSOLE` | Raw noisy console (`UART0`/COM1) or in-band framed console stream. |
| `1` | `SBMC_CH_CTRL` | Framed control channel: heartbeat (`PING`/`PONG`), control commands (`CMD`/`RESP`). |
| `2` | `SBMC_CH_XFER` | Reliable chunked file/payload transfer (`XFER_*`). |
| `3` | `SBMC_CH_EVENT` | Asynchronous target-to-host events (boot notice, panic/watchdog alerts). |

Both deployment topologies are supported:
- **Dual-UART (recommended for QEMU/BMC)**: `UART0` (COM1) emits raw `printk` console logs; `UART1` (COM2) carries `SBMC/1` framed traffic (even if noisy `printk` leaks onto `UART1`!).
- **Single-UART in-band**: Raw `printk` and `SBMC/1` frames share one UART; `sbmc` separates valid frames from raw noise bytes automatically.

---

## 3. Message Types, Flags, and Errors

### 3.1 Flags (`u8`)
- `0x01` `SBMC_FLAG_ACK_REQ`: Request expects a reply with `ack == req.seq`.
- `0x02` `SBMC_FLAG_MORE`: Additional frames follow.
- `0x04` `SBMC_FLAG_ERR`: Response carries an error status/message.
- `0x08` `SBMC_FLAG_FINAL`: Marks final chunk in a `XFER_READ_RESP` stream.

### 3.2 Message Types (`u8`)

| Type | Name | Channel | Payload |
|---:|---|---|---|
| `0x01` | `SBMC_MSG_PING` | `CTRL` | Arbitrary nonce/tag bytes (`0..=256`). |
| `0x02` | `SBMC_MSG_PONG` | `CTRL` | Echoes `PING` payload verbatim; `ack = ping.seq`. |
| `0x03` | `SBMC_MSG_ACK` | `CTRL`/`XFER` | Optional status bytes; `ack = req.seq`. |
| `0x04` | `SBMC_MSG_NACK` | `CTRL`/`XFER` | `err_code: u8` + optional ASCII reason; `ack = req.seq`, `FLAG_ERR` set. |
| `0x10` | `SBMC_MSG_CMD` | `CTRL` | UTF-8 command line (`0..=256` bytes, no trailing NUL). |
| `0x11` | `SBMC_MSG_RESP` | `CTRL` | UTF-8 response (`0..=256` bytes); `ack = cmd.seq`; `FLAG_ERR` if failed. |
| `0x20` | `SBMC_MSG_XFER_BEGIN` | `XFER` | `total_len: u32 LE` + `total_crc32: u32 LE` + `name_len: u8` + `name[name_len]` + optional `expected_sha256: [u8; 32]`. Target replies `ACK` or `NACK`. Duplicate `seq` with matching metadata is idempotent without wiping the buffer. |
| `0x21` | `SBMC_MSG_XFER_DATA` | `XFER` | `offset: u32 LE` + `data[1..=252]`. Target writes at `offset` (idempotent & order-independent) and replies `ACK` with `offset: u32 LE`. |
| `0x22` | `SBMC_MSG_XFER_END` | `XFER` | Empty, `total_crc32: u32 LE` (4B), or `total_crc32: u32 LE + total_sha256: [u8; 32]` (36B). Target validates length, CRC32, and SHA-256, replying `ACK` (`total_len: u32 LE` + `computed_crc32: u32 LE` + `computed_sha256: [u8; 32]`, 40B) or `NACK`. |
| `0x23` | `SBMC_MSG_XFER_READ_REQ` | `XFER` | `offset: u32 LE` + `max_len: u16 LE` (clamped `<= 252`). |
| `0x24` | `SBMC_MSG_XFER_READ_RESP` | `XFER` | `offset: u32 LE` + `data[0..=252]`; `FLAG_FINAL` set when `offset + data.len >= stored_len`. |
| `0x25` | `SBMC_MSG_XFER_STAT` | `XFER` | Empty request. Target replies `ACK` with `total_len: u32 LE` + `total_crc32: u32 LE` + `total_sha256: [u8; 32]` + `name_len: u8` + `name[name_len]`, or `NACK(SBMC_ERR_NO_XFER)` if empty. |
| `0x30` | `SBMC_MSG_CONSOLE_DATA` | `CONSOLE` | Raw console bytes when framed in-band. |
| `0x31` | `SBMC_MSG_EVENT` | `EVENT` | UTF-8 async event string (e.g. `boot:ready`, `panic:manual`). |

### 3.3 NACK Error Codes (`u8`)
- `0x01` `SBMC_ERR_UNKNOWN_CMD`
- `0x02` `SBMC_ERR_BAD_ARGS`
- `0x03` `SBMC_ERR_TOO_LARGE`
- `0x04` `SBMC_ERR_OUT_OF_RANGE`
- `0x05` `SBMC_ERR_CRC_MISMATCH`
- `0x06` `SBMC_ERR_NO_XFER`
- `0x07` `SBMC_ERR_BUSY`
- `0x08` `SBMC_ERR_SHA256_MISMATCH`

### 3.4 Standard Target Commands (`SBMC_MSG_CMD`)

Responders implementing `sbmc_responder` support these built-in commands (plus optional board hooks):
- `info`: Returns concise target banner, version, rx/tx/bad frame counts, and max transfer capacity.
- `uptime`: Returns uptime ticks/ms reported by target clock hook.
- `echo <text>`: Echoes `<text>` verbatim.
- `xfer-info`: Returns stored transfer name, byte length, CRC32, and SHA-256 (`name=<name> len=<len> crc=0x<hex8> sha256=<hex64>`, or `none` if empty).
- `noise <n>`: Triggers the target's optional `on_noise(n)` hook to inject `<n>` bytes of simulated `printk` noise on the UART(s), replying `ok:noise=<n>`.
- `hang`: Replies `ok:hanging` (flushed first) and invokes the target's `on_hang()` hook (infinite loop / halted CPU until OOB QMP reset).
- `panic`: Replies `ok:panicking` (flushed first) and invokes the target's `on_panic()` hook (prints panic banner on console and halts until OOB QMP reset).

### 3.5 ARQ Reliability, Sliding Window & Idempotency
- Host assigns monotonically increasing `seq` (`1..=65535`) to every request frame.
- Control commands (`probe`, `send`, `XFER_BEGIN`, `XFER_END`, `XFER_STAT`) use stop-and-wait ARQ.
- File transfers (`put`, `get`, `transfer`) support configurable selective-repeat sliding-window ARQ via `--window <1..=8>` (default `1` = strict stop-and-wait): up to `window` unacknowledged `XFER_DATA` or `XFER_READ_REQ` chunks may remain in flight simultaneously, and only expired slots are selectively retransmitted up to `--retries` times per chunk.
- Interleaved `printk` noise, corrupted frames, or unrelated async events do **not** abort waiting for matching replies.
- Target responder caches the last `CMD` `(seq, crc, resp)`, handles duplicate `XFER_BEGIN`/`XFER_END` idempotently, and uses offset-addressed `XFER_DATA`/`XFER_READ_REQ` so retransmitted or out-of-order chunks are strictly idempotent.
- End-to-end integrity is verified with both IEEE CRC32 and FIPS 180-4 SHA-256 on both upload (`XFER_BEGIN` + `XFER_END` + optional `--verify` readback) and download (`XFER_STAT` digest comparison; legacy targets without `XFER_STAT` fall back gracefully to sequential reads with `"verified": false`).

---

## 4. Transports & QEMU QMP OOB Control

### 4.1 Transport Endpoint Syntax
- `unix:/path/to/socket` — Unix domain stream socket (matches QEMU `-serial unix:/path,server=on,wait=off` and `-qmp unix:/path,server=on,wait=off`). A bare filesystem path starting with `/` or `./` is treated as `unix:` if it is a socket, or `pty:` if it is a character device.
- `tcp:host:port` — TCP stream socket.
- `pty:/dev/pts/N` or `serial:/dev/ttyS0` — Character/PTY serial device (configured raw `-echo`).

Environment variable defaults (overridden by explicit CLI flags):
- `SBMC_CTRL`: Framed control channel endpoint.
- `SBMC_CONSOLE`: Raw noisy console endpoint.
- `SBMC_QMP`: QEMU QMP OOB control endpoint.

### 4.2 QEMU QMP Protocol
- On connect, `sbmc` reads the QMP greeting line (`{"QMP": {"version": ..., "capabilities": [...]}}`), immediately sends `{"execute": "qmp_capabilities"}\r\n`, and consumes the `{"return": {}}` response (ignoring asynchronous QMP `{"event": ...}` lines while waiting for command completion).
- Supported OOB commands:
  - `query-status` (`sbmc qmp status`)
  - `system_reset` (`sbmc qmp reset`)
  - `quit` (`sbmc qmp quit`)
  - `human-monitor-command` (`sbmc qmp hmc <cmd>`, `sbmc qmp registers`)
  - `screendump` (`sbmc qmp screendump <path>`)
  - Raw JSON execute (`sbmc qmp raw <json>`)

---

## 5. `sbmc` CLI, JSON Contract & MCP Server

Every subcommand supports structured JSON output via `--json` (accepted both globally as `sbmc --json <subcommand>` and per subcommand as `sbmc <subcommand> --json`). Compact single-line JSON is the default `stdout` format for agent/scripting compatibility; pass `--text` (or set `SBMC_FORMAT=text`) for concise human-readable text output.
- Exit code `0`: `"ok": true`.
- Exit code `1`: runtime/protocol/transport failure (`"ok": false, "error": "..."`).
- Exit code `2`: invalid CLI usage (`"ok": false, "error": "..."`).

Global help: `sbmc --help` and `sbmc <subcommand> --help`.

### 5.1 `sbmc probe`
```text
sbmc probe [--ctrl <addr>] [--payload <text>] [--timeout-ms <ms>] [--retries <n>] [--json | --text]
```
Defaults: `--payload "sbmc-probe"`, `--timeout-ms 300`, `--retries 8`.

Output:
```json
{
  "ok": true,
  "command": "probe",
  "seq": 1,
  "attempts": 1,
  "rtt_ms": 2,
  "payload": "sbmc-probe",
  "noise_bytes": 0,
  "bad_frames": 0
}
```

### 5.2 `sbmc send`
```text
sbmc send [--ctrl <addr>] [--timeout-ms <ms>] [--retries <n>] [--no-reply] [--json | --text] <cmd...>
```
Defaults: `--timeout-ms 400`, `--retries 8`. Multiple trailing args are joined with single spaces.

Output:
```json
{
  "ok": true,
  "command": "send",
  "cmd": "info",
  "seq": 1,
  "attempts": 1,
  "rtt_ms": 3,
  "response": "sbmc-c99 v1 ...",
  "is_error": false,
  "noise_bytes": 42,
  "bad_frames": 0
}
```

### 5.3 `sbmc console`
```text
sbmc console [--console <addr>] [--duration-ms <ms>] [--max-bytes <n>] [--until <substr>] [--send <text>] [--strip-frames] [--json | --text]
```
Defaults: `--duration-ms 1000`, `--max-bytes 65536`.

Output:
```json
{
  "ok": true,
  "command": "console",
  "bytes": 512,
  "matched": true,
  "frames_stripped": 0,
  "text": "[ 0.100] kernel printk...\n"
}
```

### 5.4 `sbmc put`, `sbmc get`, and `sbmc transfer`
```text
sbmc put [--ctrl <addr>] [--name <remote-name>] [--chunk-size <n>] [--window <n>] [--verify] [--timeout-ms <ms>] [--retries <n>] [--json | --text] <local-path>
sbmc get [--ctrl <addr>] [--chunk-size <n>] [--window <n>] [--timeout-ms <ms>] [--retries <n>] [--json | --text] <local-path>
sbmc transfer [--ctrl <addr>] (--put <local-path> | --get <local-path>) [--name <remote-name>] [--chunk-size <n>] [--window <n>] [--verify] [--timeout-ms <ms>] [--retries <n>] [--json | --text]
```
Defaults: `--chunk-size 200` (`1..=252`), `--window 1` (`1..=8`), `--timeout-ms 400`, `--retries 10`.

Output (`put` / `transfer --put`):
```json
{
  "ok": true,
  "command": "put",
  "direction": "put",
  "name": "payload.bin",
  "bytes": 2048,
  "crc32": "0x1a2b3c4d",
  "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
  "chunks": 11,
  "window": 4,
  "retries": 2,
  "verified": true,
  "noise_bytes": 1024,
  "bad_frames": 3,
  "elapsed_ms": 48
}
```
On `get` / `transfer --get`, `"command"` is `"get"` (or `"transfer"`), `"name"` is the local output path, `"remote_name"` is the target's stored filename from `XFER_STAT`, and `"verified"` is `true` after end-to-end CRC32 + SHA-256 verification against `XFER_STAT`.

### 5.5 `sbmc qmp`
```text
sbmc qmp [--qmp <addr>] [--timeout-ms <ms>] [--json | --text] <action> [args...]
```
Actions:
- `status`
- `reset`
- `quit`
- `registers`
- `hmc <command...>`
- `screendump <ppm-path>`
- `raw <json-object>`

Output:
```json
{
  "ok": true,
  "command": "qmp",
  "action": "status",
  "qmp_version": "11.1.3",
  "result": {"running": true, "singlestep": false, "status": "running"}
}
```

### 5.6 `sbmc health`
```text
sbmc health [--ctrl <addr>] [--console <addr>] [--qmp <addr>] [--recover] [--wait-boot-ms <ms>] [--console-ms <ms>] [--timeout-ms <ms>] [--retries <n>] [--json | --text]
```
Defaults: `--wait-boot-ms 5000`, `--console-ms 300`, `--timeout-ms 300`, `--retries 4`.

Behavior:
- Probes every provided endpoint (`qmp`, `console`, `ctrl`). At least one endpoint must be provided.
- Detects panic/hang keywords (`PANIC`, `Kernel panic`, `BUG:`, `HANG`) in sampled console output.
- Computes `state`:
  - `"healthy"`: All configured endpoints reachable (and QMP running if configured).
  - `"degraded"`: QMP running, but framed `ctrl` probe failed (e.g. guest hung/panicked).
  - `"stopped"`: QMP reachable and VM not running (`status != "running"`).
  - `"unreachable"`: None of the configured endpoints responded.
- When `--recover` is set and `ctrl` is unreachable while `qmp` is reachable: issues QMP `system_reset`, polls `ctrl` `PING` up to `--wait-boot-ms`, and reports `"recovered": true`, `"recovery_ms": <ms>`, and updated `"state": "healthy"` on success.

Output:
```json
{
  "ok": true,
  "command": "health",
  "state": "healthy",
  "recovered": false,
  "recovery_ms": 0,
  "qmp": {"configured": true, "reachable": true, "running": true, "status": "running"},
  "ctrl": {"configured": true, "reachable": true, "rtt_ms": 2, "attempts": 1, "noise_bytes": 16, "bad_frames": 0},
  "console": {"configured": true, "reachable": true, "bytes": 180, "panic_detected": false}
}
```

### 5.7 `sbmc mcp` (Zero-Dependency Stdio JSON-RPC 2.0 MCP Server)
```text
sbmc mcp [--ctrl <addr>] [--console <addr>] [--qmp <addr>]
```
Runs a zero-dependency, `#![forbid(unsafe_code)]` Model Context Protocol (MCP `2024-11-05`) server over `stdin`/`stdout` (supporting both newline-delimited JSON-RPC 2.0 and `Content-Length` framing).
- Supported JSON-RPC methods: `initialize`, `notifications/initialized`, `ping`, `tools/list`, `tools/call`.
- Exposed tools (inheriting server `--ctrl`/`--console`/`--qmp` or `$SBMC_*` defaults, overridable per call):
  - `sbmc_probe` (`ctrl?`, `payload?`, `timeout_ms?`, `retries?`)
  - `sbmc_send` (`cmd`, `ctrl?`, `timeout_ms?`, `retries?`, `no_reply?`)
  - `sbmc_console` (`console?`, `duration_ms?`, `max_bytes?`, `until?`, `send?`, `strip_frames?`)
  - `sbmc_put` (`path`, `ctrl?`, `name?`, `chunk_size?`, `window?`, `verify?`, `timeout_ms?`, `retries?`)
  - `sbmc_get` (`path`, `ctrl?`, `chunk_size?`, `window?`, `timeout_ms?`, `retries?`)
  - `sbmc_qmp` (`action`, `args?`, `qmp?`, `timeout_ms?`)
  - `sbmc_health` (`ctrl?`, `console?`, `qmp?`, `recover?`, `wait_boot_ms?`, `console_ms?`, `timeout_ms?`, `retries?`)
- Every `tools/call` reply includes `content` (compact JSON text), `structuredContent` (parsed CLI JSON object), and `isError` (`true` on command/protocol failure).

---

## 6. Freestanding C99 Target Core (`target-c99/`)

Split into three clean layers:
1. `target-c99/sbmc_proto.h` & `target-c99/sbmc_proto.c`:
   - Pure freestanding C99 (`<stdint.h>`, `<stddef.h>`, `<stdbool.h>` only; no libc calls, no `memcpy`/`memset` symbol imports, no heap, no 64-bit division).
   - Compiles cleanly under both native 64-bit and `-m32 -ffreestanding -nostdlib -Wall -Wextra -Werror`.
   - Exposes `sbmc_crc32{,_init,_update,_final}`, `sbmc_sha256{,_init,_update,_final}`, `sbmc_cobs_encode`, `sbmc_cobs_decode`, `sbmc_encode_frame`, `sbmc_decoder_init`, `sbmc_decoder_feed`.
2. `target-c99/sbmc_responder.h` & `target-c99/sbmc_responder.c`:
   - Pure freestanding C99 responder state machine using caller-supplied static transfer storage (`uint8_t *xfer_buf, uint32_t xfer_cap`) and a compact `sbmc_target_ops_t` callback table (`write_bytes`, `uptime_ms`, `on_noise`, `on_hang`, `on_panic`, `on_custom_cmd`).
   - Handles `PING`, `CMD` (with last-`seq` duplicate reply cache), `XFER_BEGIN`, `XFER_DATA`, `XFER_END` (CRC32 + SHA-256 verification), `XFER_READ_REQ`, `XFER_STAT`, and emits `EVENT` frames.
   - Combined freestanding `-m32` core footprint verified `< 15KB` via `size` (`~9.1KB` text, `0` data/bss, zero undefined libc symbols).
3. `target-c99/sbmc_posix_demo.c`:
   - Hosted POSIX demo responder binding `sbmc_proto.c` + `sbmc_responder.c` to Unix sockets or stdio, plus `target-c99/test_proto.c` unit tests.
