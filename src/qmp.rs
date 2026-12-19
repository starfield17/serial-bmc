//! QEMU Machine Protocol (QMP) Out-of-Band (OOB) control client.

use std::io::ErrorKind;
use std::time::{Duration, Instant};

use crate::json::{parse_json, JsonValue};
use crate::transport::{Endpoint, SerialStream, Transport};

pub struct QmpClient<T: Transport = SerialStream> {
    transport: T,
    timeout: Duration,
    read_buf: Vec<u8>,
    pub qmp_version: String,
    pub events: Vec<JsonValue>,
}

impl QmpClient<SerialStream> {
    pub fn connect(ep: &Endpoint, timeout: Duration) -> Result<Self, String> {
        let stream =
            SerialStream::connect(ep, timeout).map_err(|e| format!("QMP connect failed: {e}"))?;
        Self::from_transport(stream, timeout)
    }
}

impl<T: Transport> QmpClient<T> {
    pub fn from_transport(transport: T, timeout: Duration) -> Result<Self, String> {
        let mut client = Self {
            transport,
            timeout,
            read_buf: Vec::new(),
            qmp_version: String::new(),
            events: Vec::new(),
        };
        client.handshake()?;
        Ok(client)
    }

    fn read_json_line(&mut self) -> Result<JsonValue, String> {
        let deadline = Instant::now() + self.timeout;
        let mut tmp = [0u8; 512];

        loop {
            if let Some(nl_pos) = self.read_buf.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = self.read_buf.drain(..=nl_pos).collect();
                let line = String::from_utf8_lossy(&line_bytes);
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                return parse_json(trimmed)
                    .map_err(|e| format!("invalid QMP JSON '{trimmed}': {e}"));
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("QMP read timeout".to_string());
            }
            let _ = self
                .transport
                .set_read_timeout(Some(remaining.min(Duration::from_millis(100))));

            match self.transport.read(&mut tmp) {
                Ok(0) => {
                    if !self.read_buf.is_empty() {
                        let line = String::from_utf8_lossy(&self.read_buf).trim().to_string();
                        self.read_buf.clear();
                        if !line.is_empty() {
                            return parse_json(&line)
                                .map_err(|e| format!("invalid QMP JSON '{line}': {e}"));
                        }
                    }
                    return Err("QMP connection closed (EOF)".to_string());
                }
                Ok(n) => {
                    self.read_buf.extend_from_slice(&tmp[..n]);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(format!("QMP read error: {e}")),
            }
        }
    }

    fn send_raw_line(&mut self, json_str: &str) -> Result<(), String> {
        let _ = self.transport.set_write_timeout(Some(self.timeout));
        self.transport
            .write_all(json_str.as_bytes())
            .map_err(|e| format!("QMP write error: {e}"))?;
        self.transport
            .write_all(b"\r\n")
            .map_err(|e| format!("QMP write CRLF error: {e}"))?;
        self.transport
            .flush()
            .map_err(|e| format!("QMP flush error: {e}"))
    }

    fn wait_reply(&mut self) -> Result<JsonValue, String> {
        let deadline = Instant::now() + self.timeout;
        while Instant::now() < deadline {
            let msg = self.read_json_line()?;
            if msg.get("event").is_some() {
                self.events.push(msg);
                continue;
            }
            if let Some(err) = msg.get("error") {
                let class = err
                    .get("class")
                    .and_then(|v| v.as_str())
                    .unwrap_or("GenericError");
                let desc = err
                    .get("desc")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown QMP error");
                return Err(format!("QMP error ({class}): {desc}"));
            }
            if let Some(ret) = msg.get("return") {
                return Ok(ret.clone());
            }
        }
        Err("QMP timed out waiting for reply".to_string())
    }

    fn handshake(&mut self) -> Result<(), String> {
        let greeting = self.read_json_line()?;
        let qmp = greeting
            .get("QMP")
            .ok_or_else(|| format!("unexpected QMP greeting: {}", greeting.to_json_string()))?;

        if let Some(ver) = qmp.get("version").and_then(|v| v.get("qemu")) {
            let major = ver.get("major").and_then(|v| v.as_i64()).unwrap_or(0);
            let minor = ver.get("minor").and_then(|v| v.as_i64()).unwrap_or(0);
            let micro = ver.get("micro").and_then(|v| v.as_i64()).unwrap_or(0);
            self.qmp_version = format!("{major}.{minor}.{micro}");
        } else {
            self.qmp_version = "unknown".to_string();
        }

        self.send_raw_line(r#"{"execute":"qmp_capabilities"}"#)?;
        let _ = self.wait_reply()?;
        Ok(())
    }

    pub fn execute(
        &mut self,
        command: &str,
        arguments: Option<JsonValue>,
    ) -> Result<JsonValue, String> {
        let mut fields = vec![("execute", JsonValue::Str(command.to_string()))];
        if let Some(args) = arguments {
            fields.push(("arguments", args));
        }
        let req = JsonValue::obj(fields).to_json_string();
        self.send_raw_line(&req)?;
        self.wait_reply()
    }

    pub fn execute_raw(&mut self, raw_json: &str) -> Result<JsonValue, String> {
        let parsed = parse_json(raw_json).map_err(|e| format!("invalid raw QMP JSON: {e}"))?;
        if !matches!(parsed, JsonValue::Object(_)) {
            return Err("raw QMP command must be a JSON object".to_string());
        }
        self.send_raw_line(&parsed.to_json_string())?;
        self.wait_reply()
    }

    pub fn query_status(&mut self) -> Result<JsonValue, String> {
        self.execute("query-status", None)
    }

    pub fn system_reset(&mut self) -> Result<JsonValue, String> {
        self.execute("system_reset", None)
    }

    pub fn quit(&mut self) -> Result<JsonValue, String> {
        let req = r#"{"execute":"quit"}"#;
        self.send_raw_line(req)?;
        match self.wait_reply() {
            Ok(v) => Ok(v),
            Err(e) if e.contains("EOF") => Ok(JsonValue::obj(vec![])),
            Err(e) => Err(e),
        }
    }

    pub fn human_monitor_command(&mut self, command_line: &str) -> Result<JsonValue, String> {
        self.execute(
            "human-monitor-command",
            Some(JsonValue::obj(vec![(
                "command-line",
                JsonValue::Str(command_line.to_string()),
            )])),
        )
    }

    pub fn screendump(&mut self, filename: &str) -> Result<JsonValue, String> {
        self.execute(
            "screendump",
            Some(JsonValue::obj(vec![(
                "filename",
                JsonValue::Str(filename.to_string()),
            )])),
        )
    }
}
