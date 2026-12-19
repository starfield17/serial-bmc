//! Transport layer supporting Unix domain sockets, TCP streams, and raw PTY/serial devices
//! with automatic USB disconnect / re-enumeration reconnect resilience.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_DEVICE_RECONNECT_MS: u64 = 5000;

pub fn default_device_reconnect() -> Duration {
    if let Ok(raw) = env::var("SBMC_RECONNECT_MS") {
        if let Ok(ms) = raw.trim().parse::<u64>() {
            return Duration::from_millis(ms);
        }
    }
    Duration::from_millis(DEFAULT_DEVICE_RECONNECT_MS)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    Unix(PathBuf),
    Tcp(String),
    Device { path: PathBuf, baud: Option<u32> },
}

fn split_device_baud(spec: &str) -> Result<(&str, Option<u32>), String> {
    if let Some((dev, baud_str)) = spec.rsplit_once('@') {
        if !baud_str.contains('/') {
            if dev.is_empty() {
                return Err("empty serial/pty device path".to_string());
            }
            if baud_str.is_empty() {
                return Err("empty baud rate in serial/pty endpoint".to_string());
            }
            let baud = baud_str
                .parse::<u32>()
                .map_err(|_| format!("invalid baud rate '{baud_str}' in serial/pty endpoint"))?;
            if baud == 0 {
                return Err("invalid baud rate '0' in serial/pty endpoint".to_string());
            }
            return Ok((dev, Some(baud)));
        }
    }
    if spec.is_empty() {
        return Err("empty serial/pty device path".to_string());
    }
    Ok((spec, None))
}

fn build_stty_args(path: &Path, baud: Option<u32>) -> Vec<String> {
    let mut args = vec![
        "-F".to_string(),
        path.to_string_lossy().into_owned(),
        "raw".to_string(),
        "-echo".to_string(),
        "-echoe".to_string(),
        "-echok".to_string(),
        "-echonl".to_string(),
        "-onlcr".to_string(),
        "-opost".to_string(),
        "-isig".to_string(),
        "-icanon".to_string(),
        "-iexten".to_string(),
        "-ixon".to_string(),
        "-ixoff".to_string(),
        "-ixany".to_string(),
        "cs8".to_string(),
        "-parenb".to_string(),
        "-cstopb".to_string(),
        "cread".to_string(),
        "clocal".to_string(),
        "-hupcl".to_string(),
        "-crtscts".to_string(),
        "min".to_string(),
        "0".to_string(),
        "time".to_string(),
        "1".to_string(),
    ];
    if let Some(rate) = baud {
        args.push(rate.to_string());
    }
    args
}

fn is_disconnect_error(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotFound
    ) {
        return true;
    }
    // Linux raw errno values: EIO=5, ENXIO=6, EBADF=9, ENODEV=19, ESHUTDOWN=108
    matches!(err.raw_os_error(), Some(5 | 6 | 9 | 19 | 108))
}

fn configure_and_open_device(path: &Path, baud: Option<u32>) -> io::Result<File> {
    // Raw 8N1 TTY configuration using system `stty` (zero unsafe FFI).
    // `-hupcl clocal -crtscts -ixon -ixoff` prevents DTR reset on close and
    // ensures binary 0x11/0x13 bytes are never swallowed as XON/XOFF.
    let stty_args = build_stty_args(path, baud);
    let stty_res = Command::new("stty").args(&stty_args).output();
    if let Some(rate) = baud {
        match stty_res {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Err(io::Error::other(format!(
                    "stty failed for {}@{rate}: {}",
                    path.display(),
                    stderr.trim()
                )));
            }
            Err(e) => {
                return Err(io::Error::other(format!(
                    "failed to invoke stty for {}@{rate}: {e}",
                    path.display()
                )));
            }
        }
    }
    OpenOptions::new().read(true).write(true).open(path)
}

impl Endpoint {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let s = raw.trim();
        if s.is_empty() {
            return Err("empty endpoint address".to_string());
        }
        if let Some(rest) = s.strip_prefix("unix:") {
            if rest.is_empty() {
                return Err("empty unix: socket path".to_string());
            }
            return Ok(Endpoint::Unix(PathBuf::from(rest)));
        }
        if let Some(rest) = s.strip_prefix("tcp:") {
            if rest.is_empty() {
                return Err("empty tcp: address".to_string());
            }
            return Ok(Endpoint::Tcp(rest.to_string()));
        }
        if let Some(rest) = s.strip_prefix("pty:").or_else(|| s.strip_prefix("serial:")) {
            let (dev, baud) = split_device_baud(rest)?;
            return Ok(Endpoint::Device {
                path: PathBuf::from(dev),
                baud,
            });
        }

        let path = Path::new(s);
        if let Ok(meta) = fs::metadata(path) {
            let ft = meta.file_type();
            if ft.is_socket() {
                return Ok(Endpoint::Unix(path.to_path_buf()));
            }
            if ft.is_char_device() {
                return Ok(Endpoint::Device {
                    path: path.to_path_buf(),
                    baud: None,
                });
            }
        } else if let Some((dev, baud_str)) = s.rsplit_once('@') {
            if !dev.is_empty() && !baud_str.contains('/') {
                let dev_path = Path::new(dev);
                if let Ok(meta) = fs::metadata(dev_path) {
                    if meta.file_type().is_char_device() {
                        let (_, baud) = split_device_baud(s)?;
                        return Ok(Endpoint::Device {
                            path: dev_path.to_path_buf(),
                            baud,
                        });
                    }
                }
            }
        }
        if !s.starts_with('/') && !s.starts_with('.') && s.contains(':') {
            return Ok(Endpoint::Tcp(s.to_string()));
        }
        Ok(Endpoint::Unix(path.to_path_buf()))
    }
}

pub trait Transport: Read + Write {
    fn set_read_timeout(&mut self, dur: Option<Duration>) -> io::Result<()>;
    fn set_write_timeout(&mut self, dur: Option<Duration>) -> io::Result<()>;
    fn reconnect_count(&self) -> u32 {
        0
    }
}

pub enum SerialStream {
    Unix(UnixStream),
    Tcp(TcpStream),
    Device {
        file: Option<File>,
        path: PathBuf,
        baud: Option<u32>,
        resolved_target: Option<PathBuf>,
        read_timeout: Option<Duration>,
        reconnect_window: Duration,
        reconnects: u32,
    },
}

impl SerialStream {
    pub fn connect(ep: &Endpoint, connect_timeout: Duration) -> io::Result<Self> {
        Self::connect_with_reconnect(ep, connect_timeout, default_device_reconnect())
    }

    pub fn connect_with_reconnect(
        ep: &Endpoint,
        connect_timeout: Duration,
        reconnect_window: Duration,
    ) -> io::Result<Self> {
        match ep {
            Endpoint::Unix(path) => {
                let stream = UnixStream::connect(path)?;
                stream.set_read_timeout(Some(connect_timeout))?;
                stream.set_write_timeout(Some(connect_timeout))?;
                Ok(SerialStream::Unix(stream))
            }
            Endpoint::Tcp(addr) => {
                let sock_addr = addr.to_socket_addrs()?.next().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "unresolved tcp address")
                })?;
                let stream = TcpStream::connect_timeout(&sock_addr, connect_timeout)?;
                let _ = stream.set_nodelay(true);
                stream.set_read_timeout(Some(connect_timeout))?;
                stream.set_write_timeout(Some(connect_timeout))?;
                Ok(SerialStream::Tcp(stream))
            }
            Endpoint::Device { path, baud } => {
                let file = configure_and_open_device(path, *baud)?;
                let resolved_target = fs::canonicalize(path).ok();
                Ok(SerialStream::Device {
                    file: Some(file),
                    path: path.clone(),
                    baud: *baud,
                    resolved_target,
                    read_timeout: Some(connect_timeout),
                    reconnect_window,
                    reconnects: 0,
                })
            }
        }
    }

    pub fn is_device(&self) -> bool {
        matches!(self, SerialStream::Device { .. })
    }

    fn reconnect_device(&mut self) -> io::Result<()> {
        let SerialStream::Device {
            file,
            path,
            baud,
            resolved_target,
            reconnect_window,
            reconnects,
            ..
        } = self
        else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "reconnect only supported on serial/pty devices",
            ));
        };

        if reconnect_window.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                format!("serial device {} disconnected", path.display()),
            ));
        }

        // Immediately close the dead fd so Linux tty drivers (e.g. cdc_acm) can release
        // the old minor number and re-enumerate cleanly.
        *file = None;

        let deadline = Instant::now() + *reconnect_window;
        let mut last_err = io::Error::new(
            io::ErrorKind::BrokenPipe,
            format!("serial device {} disconnected", path.display()),
        );

        while Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            thread::sleep(rem.min(Duration::from_millis(100)));

            match configure_and_open_device(path, *baud) {
                Ok(new_file) => {
                    *file = Some(new_file);
                    *resolved_target = fs::canonicalize(path).ok();
                    *reconnects = reconnects.saturating_add(1);
                    return Ok(());
                }
                Err(e) => {
                    last_err = e;
                }
            }
        }

        Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            format!(
                "serial device {} did not reconnect within {}ms (last error: {last_err})",
                path.display(),
                reconnect_window.as_millis()
            ),
        ))
    }
}

impl Read for SerialStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            SerialStream::Unix(s) => s.read(buf),
            SerialStream::Tcp(s) => s.read(buf),
            SerialStream::Device { .. } => {
                let total_start = Instant::now();
                loop {
                    let (read_timeout, reconnect_window, path, resolved_target) = match self {
                        SerialStream::Device {
                            read_timeout,
                            reconnect_window,
                            path,
                            resolved_target,
                            ..
                        } => (
                            *read_timeout,
                            *reconnect_window,
                            path.clone(),
                            resolved_target.clone(),
                        ),
                        _ => unreachable!(),
                    };

                    if matches!(self, SerialStream::Device { file: None, .. }) {
                        self.reconnect_device()?;
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "tty reconnected; retry read",
                        ));
                    }

                    let iter_start = Instant::now();
                    let read_res = match self {
                        SerialStream::Device {
                            file: Some(ref mut f),
                            ..
                        } => f.read(buf),
                        _ => unreachable!(),
                    };

                    match read_res {
                        Ok(0) => {
                            let iter_elapsed = iter_start.elapsed();
                            let fast_eof = iter_elapsed < Duration::from_millis(5);
                            let path_changed = if !reconnect_window.is_zero() {
                                fs::canonicalize(&path).ok() != resolved_target
                            } else {
                                false
                            };

                            if !reconnect_window.is_zero() && (path_changed || fast_eof) {
                                self.reconnect_device()?;
                                return Err(io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    "tty reconnected after disconnect",
                                ));
                            }

                            if let Some(limit) = read_timeout {
                                let total_elapsed = total_start.elapsed();
                                if total_elapsed >= limit {
                                    return Err(io::Error::new(
                                        io::ErrorKind::TimedOut,
                                        "tty read timeout",
                                    ));
                                }
                                // Avoid tight busy-spin if device returns 0 immediately
                                // (e.g. VMIN=0 VTIME=0 or peer-closed PTY with reconnect=0).
                                if fast_eof {
                                    let rem = limit.saturating_sub(total_elapsed);
                                    thread::sleep(rem.min(Duration::from_millis(5)));
                                }
                            } else if fast_eof {
                                // Immediate 0-byte return in blocking mode indicates real EOF.
                                return Ok(0);
                            }
                            // Otherwise VTIME=1 (100ms) idle expiry; continue waiting.
                        }
                        Ok(n) => return Ok(n),
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if !reconnect_window.is_zero() && is_disconnect_error(&e) => {
                            self.reconnect_device()?;
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "tty reconnected after i/o error",
                            ));
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }
    }
}

impl Write for SerialStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            SerialStream::Unix(s) => s.write(buf),
            SerialStream::Tcp(s) => s.write(buf),
            SerialStream::Device { .. } => {
                let reconnect_window = match self {
                    SerialStream::Device {
                        reconnect_window, ..
                    } => *reconnect_window,
                    _ => unreachable!(),
                };

                if matches!(self, SerialStream::Device { file: None, .. }) {
                    self.reconnect_device()?;
                }

                let first = match self {
                    SerialStream::Device {
                        file: Some(ref mut f),
                        ..
                    } => f.write(buf),
                    _ => unreachable!(),
                };

                match first {
                    Ok(n) => Ok(n),
                    Err(e) if !reconnect_window.is_zero() && is_disconnect_error(&e) => {
                        self.reconnect_device()?;
                        match self {
                            SerialStream::Device {
                                file: Some(ref mut f),
                                ..
                            } => f.write(buf),
                            _ => Err(e),
                        }
                    }
                    Err(e) => Err(e),
                }
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            SerialStream::Unix(s) => s.flush(),
            SerialStream::Tcp(s) => s.flush(),
            SerialStream::Device { .. } => {
                let reconnect_window = match self {
                    SerialStream::Device {
                        reconnect_window, ..
                    } => *reconnect_window,
                    _ => unreachable!(),
                };
                let res = match self {
                    SerialStream::Device {
                        file: Some(ref mut f),
                        ..
                    } => f.flush(),
                    SerialStream::Device { file: None, .. } => {
                        return self.reconnect_device();
                    }
                    _ => unreachable!(),
                };
                match res {
                    Ok(()) => Ok(()),
                    Err(e) if !reconnect_window.is_zero() && is_disconnect_error(&e) => {
                        self.reconnect_device()
                    }
                    Err(e) => Err(e),
                }
            }
        }
    }
}

impl Transport for SerialStream {
    fn set_read_timeout(&mut self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            SerialStream::Unix(s) => s.set_read_timeout(dur),
            SerialStream::Tcp(s) => s.set_read_timeout(dur),
            SerialStream::Device { read_timeout, .. } => {
                *read_timeout = dur;
                Ok(())
            }
        }
    }

    fn set_write_timeout(&mut self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            SerialStream::Unix(s) => s.set_write_timeout(dur),
            SerialStream::Tcp(s) => s.set_write_timeout(dur),
            SerialStream::Device { .. } => Ok(()),
        }
    }

    fn reconnect_count(&self) -> u32 {
        match self {
            SerialStream::Device { reconnects, .. } => *reconnects,
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_serial_and_pty_endpoints_with_and_without_baud() {
        assert_eq!(
            Endpoint::parse("serial:/dev/ttyACM1@115200").unwrap(),
            Endpoint::Device {
                path: PathBuf::from("/dev/ttyACM1"),
                baud: Some(115200),
            }
        );
        assert_eq!(
            Endpoint::parse("serial:/dev/ttyACM1").unwrap(),
            Endpoint::Device {
                path: PathBuf::from("/dev/ttyACM1"),
                baud: None,
            }
        );
        assert_eq!(
            Endpoint::parse("pty:/dev/pts/7@230400").unwrap(),
            Endpoint::Device {
                path: PathBuf::from("/dev/pts/7"),
                baud: Some(230400),
            }
        );
        assert_eq!(
            Endpoint::parse("pty:/dev/pts/7").unwrap(),
            Endpoint::Device {
                path: PathBuf::from("/dev/pts/7"),
                baud: None,
            }
        );
        assert_eq!(
            Endpoint::parse("unix:/tmp/sbmc/uart1.sock").unwrap(),
            Endpoint::Unix(PathBuf::from("/tmp/sbmc/uart1.sock"))
        );
        assert_eq!(
            Endpoint::parse("tcp:127.0.0.1:5555").unwrap(),
            Endpoint::Tcp("127.0.0.1:5555".to_string())
        );
        // '@' in parent directory path without trailing baud is preserved as part of path.
        assert_eq!(
            Endpoint::parse("serial:/tmp/dir@1/tty0").unwrap(),
            Endpoint::Device {
                path: PathBuf::from("/tmp/dir@1/tty0"),
                baud: None,
            }
        );
        assert_eq!(
            Endpoint::parse("serial:/tmp/dir@1/tty0@115200").unwrap(),
            Endpoint::Device {
                path: PathBuf::from("/tmp/dir@1/tty0"),
                baud: Some(115200),
            }
        );
    }

    #[test]
    fn parse_device_rejects_invalid_baud_and_empty_path() {
        assert!(Endpoint::parse("").is_err());
        assert!(Endpoint::parse("serial:").is_err());
        assert!(Endpoint::parse("pty:").is_err());
        assert!(Endpoint::parse("serial:@115200").is_err());
        assert!(Endpoint::parse("serial:/dev/ttyACM1@").is_err());
        assert!(Endpoint::parse("serial:/dev/ttyACM1@0").is_err());
        assert!(Endpoint::parse("serial:/dev/ttyACM1@fast").is_err());
        assert!(Endpoint::parse("pty:/dev/pts/0@-115200").is_err());
    }

    #[test]
    fn stty_args_include_hardened_raw_flags_and_optional_baud() {
        let without_baud = build_stty_args(Path::new("/dev/ttyACM1"), None);
        for required in [
            "-F",
            "/dev/ttyACM1",
            "raw",
            "-echo",
            "-hupcl",
            "clocal",
            "-crtscts",
            "-ixon",
            "-ixoff",
            "cs8",
            "-parenb",
            "-cstopb",
            "min",
            "0",
            "time",
            "1",
        ] {
            assert!(
                without_baud.iter().any(|a| a == required),
                "missing stty arg '{required}' in {without_baud:?}"
            );
        }
        assert!(!without_baud.iter().any(|a| a == "115200"));

        let with_baud = build_stty_args(Path::new("/dev/ttyACM1"), Some(115200));
        assert_eq!(with_baud.last().map(String::as_str), Some("115200"));
    }

    #[test]
    fn device_read_respects_timeout_without_spinning_on_immediate_eof() {
        // /dev/null returns Ok(0) immediately on every read; with reconnect disabled,
        // verify Device::read waits for read_timeout without premature timeout or spinning.
        let file = OpenOptions::new().read(true).open("/dev/null").unwrap();
        let mut stream = SerialStream::Device {
            file: Some(file),
            path: PathBuf::from("/dev/null"),
            baud: None,
            resolved_target: Some(PathBuf::from("/dev/null")),
            read_timeout: Some(Duration::from_millis(30)),
            reconnect_window: Duration::ZERO,
            reconnects: 0,
        };
        let mut buf = [0u8; 16];
        let start = Instant::now();
        let err = stream.read(&mut buf).unwrap_err();
        let elapsed = start.elapsed();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            elapsed >= Duration::from_millis(25),
            "timed out too early: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(250),
            "timed out too late: {elapsed:?}"
        );

        // Blocking mode (None) returns immediate EOF as Ok(0).
        stream.set_read_timeout(None).unwrap();
        assert_eq!(stream.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn disconnect_error_classifier_covers_linux_usb_and_pty_errnos() {
        assert!(is_disconnect_error(&io::Error::from_raw_os_error(5))); // EIO
        assert!(is_disconnect_error(&io::Error::from_raw_os_error(6))); // ENXIO
        assert!(is_disconnect_error(&io::Error::from_raw_os_error(9))); // EBADF
        assert!(is_disconnect_error(&io::Error::from_raw_os_error(19))); // ENODEV
        assert!(is_disconnect_error(&io::Error::new(
            io::ErrorKind::BrokenPipe,
            "pipe"
        )));
        assert!(!is_disconnect_error(&io::Error::new(
            io::ErrorKind::TimedOut,
            "timeout"
        )));
    }
}
