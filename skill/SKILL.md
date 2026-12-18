---
name: serial-bmc
description: >-
  Operate noisy UART consoles, framed SBMC/1 control and file-transfer links,
  and QEMU QMP Out-of-Band (OOB) recovery workflows using `sbmc` and the local
  QEMU dual-serial lab. Use when debugging noisy `printk` serial ports,
  transferring payloads over unreliable UARTs, diagnosing panicked or hung
  guests/targets, or performing QMP OOB inspection and reset recovery.
---

# Serial-BMC (`SBMC/1`) Operations Skill

Manage targets over noisy UART links with strict separation between dirty
console logs, CRC32-framed control/transfer channels, and Out-of-Band (OOB)
QEMU QMP lifecycle control.

## 1. Channel Model & Environment

Always separate the three channels instead of scraping raw console prompts:

| Env Var | CLI Flag | Channel | Role |
|---|---|---|---|
| `SBMC_CONSOLE` | `--console` | UART0 / COM1 | Dirty raw `printk` console (observe logs/panics; never assume clean framing) |
| `SBMC_CTRL` | `--ctrl` | UART1 / COM2 | `SBMC/1` COBS + IEEE CRC32 framed control, telemetry, and chunked transfer |
| `SBMC_QMP` | `--qmp` | QEMU QMP | Out-of-Band VM status, register inspection (`HLT=1`), and hard `system_reset` |

Endpoint formats: `unix:/path/to/sock`, `tcp:host:port`, `pty:/dev/pts/N`, or
`serial:/dev/ttyS0`.

> **Single-client socket rule**: QEMU `-serial unix:...,server=on,wait=off`
> serves one client per Unix socket at a time. Run `sbmc` invocations
> sequentially against a given socket rather than keeping another reader open.

## 2. Local QEMU Dual-Serial Lab

From `/home/gray/work/serial-bmc` (using Conda Lab Python):

```bash
# Build bare-metal Multiboot1 guest (~8.3 KB .text embedding target-c99) and boot QEMU
eval "$(/home/gray/.conda/envs/Lab/bin/python qemu/launch_qemu.py start --run-dir /tmp/sbmc-qemu --shell)"

# Check lab status / stop lab
/home/gray/.conda/envs/Lab/bin/python qemu/launch_qemu.py status --run-dir /tmp/sbmc-qemu
/home/gray/.conda/envs/Lab/bin/python qemu/launch_qemu.py stop --run-dir /tmp/sbmc-qemu

# Run full 4-stage live verification demo (baseline, noise-storm transfer, panic recovery, hang+QMP)
/home/gray/.conda/envs/Lab/bin/python qemu/run_demo.py
```

## 3. Exact `sbmc` CLI Reference

Every `sbmc` subcommand prints a single JSON object to `stdout`:
- Exit `0`: `"ok": true`
- Exit `1`: runtime/protocol/transport error (`"ok": false, "error": "..."`)
- Exit `2`: invalid CLI arguments

```bash
# Heartbeat / RTT probe over framed control channel
sbmc probe [--ctrl <addr>] [--payload <text>] [--timeout-ms <ms>] [--retries <n>]

# Send framed control command (trailing args joined by spaces)
sbmc send [--ctrl <addr>] [--timeout-ms <ms>] [--retries <n>] [--no-reply] <cmd...>

# Sample dirty console output (optionally wait for substring or strip in-band frames)
sbmc console [--console <addr>] [--duration-ms <ms>] [--max-bytes <n>] \
             [--until <substr>] [--send <text>] [--strip-frames]

# Reliable chunked binary transfer over noisy UART (chunk-size 1..=252)
sbmc transfer [--ctrl <addr>] (--put <local-path> | --get <local-path>) \
              [--name <remote-name>] [--chunk-size <n>] [--verify] \
              [--timeout-ms <ms>] [--retries <n>]

# Out-of-Band QEMU QMP control
sbmc qmp [--qmp <addr>] [--timeout-ms <ms>] status
sbmc qmp [--qmp <addr>] [--timeout-ms <ms>] reset
sbmc qmp [--qmp <addr>] [--timeout-ms <ms>] quit
sbmc qmp [--qmp <addr>] [--timeout-ms <ms>] registers
sbmc qmp [--qmp <addr>] [--timeout-ms <ms>] hmc <command...>
sbmc qmp [--qmp <addr>] [--timeout-ms <ms>] screendump <ppm-path>
sbmc qmp [--qmp <addr>] [--timeout-ms <ms>] raw <json-object>

# Combined health check and optional OOB auto-recovery
sbmc health [--ctrl <addr>] [--console <addr>] [--qmp <addr>] \
            [--recover] [--wait-boot-ms <ms>] [--console-ms <ms>] \
            [--timeout-ms <ms>] [--retries <n>]
```

Built-in target commands (`sbmc send <cmd>`):
- Core responder: `info`, `uptime`, `echo <text>`, `xfer-info`, `noise <n>`, `hang`, `panic`
- Bare-metal QEMU guest extras: `storm on`, `storm off`, `storm status`, `console <text>`

## 4. Operational Playbooks

### Playbook A: Communicating Through Heavy `printk` Noise
1. Run `sbmc probe` or `sbmc send info` on `SBMC_CTRL`; inspect `noise_bytes`,
   `bad_frames`, and `attempts` in the JSON output.
2. Never switch to parsing raw `SBMC_CONSOLE` for structured answers. Use
   `sbmc console --strip-frames` only if a single-UART target multiplexes frames
   and `printk` on one port.
3. Under extreme noise bursts, tune `--timeout-ms` (e.g. `250`), `--retries`
   (e.g. `10`), and smaller `--chunk-size` (e.g. `128`–`200`) for transfers.

### Playbook B: Reliable Binary Transfer Over Noisy UART
1. Upload with built-in CRC32 + readback verification:
   ```bash
   sbmc transfer --put ./firmware.bin --name firmware.bin --chunk-size 200 --verify
   ```
2. Verify target metadata:
   ```bash
   sbmc send xfer-info
   ```
3. Pull back to a local file when byte-level audit is needed:
   ```bash
   sbmc transfer --get ./firmware.readback.bin
   ```

### Playbook C: Diagnosing & Recovering a Panicked or Hung Target
Always gather evidence **before** resetting the VM:

1. Assess state across all channels:
   ```bash
   sbmc health --console-ms 350
   ```
   - `state: "healthy"` — all configured channels reachable.
   - `state: "degraded"` — QMP VM is running, but `ctrl` is dead (classic kernel panic or CPU hang).
   - `state: "stopped"` — VM paused/stopped in QEMU (`qmp.running == false`).
   - `state: "unreachable"` — check QEMU process / socket paths.
2. Collect forensic evidence while dead:
   - Check dirty console for panic/watchdog traces:
     ```bash
     sbmc console --duration-ms 500 --until "Kernel panic"
     ```
   - If console is silent (e.g. `cli; hlt` hard lockup), dump vCPU registers OOB:
     ```bash
     sbmc qmp registers
     ```
     Look for `HLT=1` and `EIP`/`RIP` to confirm a halted CPU.
3. Recover Out-of-Band:
   - Automated one-shot recovery:
     ```bash
     sbmc health --recover --wait-boot-ms 5000
     ```
   - Or manual reset + poll:
     ```bash
     sbmc qmp reset
     sbmc probe --retries 10 --timeout-ms 250
     ```
4. Confirm fresh boot: verify `sbmc probe` returns `"ok": true` and
   `sbmc send uptime` reflects a reset uptime counter.
