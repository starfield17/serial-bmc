//! Transport layer supporting Unix domain sockets, TCP streams, and raw PTY/serial devices.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    Unix(PathBuf),
    Tcp(String),
    Device(PathBuf),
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
            if rest.is_empty() {
                return Err("empty serial/pty device path".to_string());
            }
            return Ok(Endpoint::Device(PathBuf::from(rest)));
        }

        let path = Path::new(s);
        if let Ok(meta) = std::fs::metadata(path) {
            let ft = meta.file_type();
            if ft.is_socket() {
                return Ok(Endpoint::Unix(path.to_path_buf()));
            }
            if ft.is_char_device() {
                return Ok(Endpoint::Device(path.to_path_buf()));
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
}

pub enum SerialStream {
    Unix(UnixStream),
    Tcp(TcpStream),
    Device {
        file: File,
        read_timeout: Option<Duration>,
    },
}

impl SerialStream {
    pub fn connect(ep: &Endpoint, connect_timeout: Duration) -> io::Result<Self> {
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
            Endpoint::Device(path) => {
                // Best-effort raw TTY configuration using system `stty` (zero unsafe FFI).
                let _ = Command::new("stty")
                    .arg("-F")
                    .arg(path)
                    .args([
                        "raw", "-echo", "-echoe", "-echok", "-onlcr", "min", "0", "time", "1",
                    ])
                    .output();
                let file = OpenOptions::new().read(true).write(true).open(path)?;
                Ok(SerialStream::Device {
                    file,
                    read_timeout: Some(connect_timeout),
                })
            }
        }
    }
}

impl Read for SerialStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            SerialStream::Unix(s) => s.read(buf),
            SerialStream::Tcp(s) => s.read(buf),
            SerialStream::Device { file, read_timeout } => {
                let n = file.read(buf)?;
                if n == 0 && read_timeout.is_some() {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "tty read timeout"));
                }
                Ok(n)
            }
        }
    }
}

impl Write for SerialStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            SerialStream::Unix(s) => s.write(buf),
            SerialStream::Tcp(s) => s.write(buf),
            SerialStream::Device { file, .. } => file.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            SerialStream::Unix(s) => s.flush(),
            SerialStream::Tcp(s) => s.flush(),
            SerialStream::Device { file, .. } => file.flush(),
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
}
