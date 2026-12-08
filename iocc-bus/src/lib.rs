//! Client for the device broker exposed by a running `iocc tui`.
//!
//! The TUI owns the MCP2221 and listens on a local endpoint — a Unix socket on
//! Unix-like systems, a named pipe on Windows — whose path is also exported to
//! plugins as `IOCC_SOCKET`. Plugins use this crate to talk to the same chip
//! while the TUI keeps it open, without reimplementing the JSON protocol.
//!
//! ```no_run
//! let mut bus = iocc_bus::Bus::connect()?;
//! let scan = bus.scan()?;
//! println!("{} {:?}", scan.info, scan.devices);
//! # Ok::<(), iocc_bus::Error>(())
//! ```

use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Protocol version answered by `ping`
pub const PROTOCOL: u32 = 1;

/// Whether this build has a broker transport
pub const fn supports_broker() -> bool {
    cfg!(any(unix, windows))
}

/// Broker endpoint: `IOCC_SOCKET`, then the platform default
///
/// Unix uses `$XDG_RUNTIME_DIR/iocc.sock`. Windows uses a per-user named pipe
/// named `\\.\pipe\iocc-<user>-<hash>`.
pub fn socket_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("IOCC_SOCKET").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    default_socket_path()
}

#[cfg(unix)]
fn default_socket_path() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|p| !p.is_empty())
        .map(|dir| PathBuf::from(dir).join("iocc.sock"))
}

#[cfg(windows)]
fn default_socket_path() -> Option<PathBuf> {
    Some(PathBuf::from(format!(
        r"\\.\pipe\iocc-{}-{:08x}",
        user_slug(),
        user_hash()
    )))
}

#[cfg(not(any(unix, windows)))]
fn default_socket_path() -> Option<PathBuf> {
    None
}

/// Lowercase, pipe-safe part of the Windows user name
#[cfg(windows)]
fn user_slug() -> String {
    let user = std::env::var("USERNAME").unwrap_or_default();
    let slug: String = user
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if slug.is_empty() {
        "default".into()
    } else {
        slug
    }
}

/// Stable FNV-1a hash of the domain and user, so sanitized names cannot collide
#[cfg(windows)]
fn user_hash() -> u32 {
    let mut hash = 0x811c_9dc5u32;
    for part in [
        std::env::var("USERDOMAIN").ok(),
        std::env::var("USERNAME").ok(),
    ]
    .into_iter()
    .flatten()
    {
        for byte in part.into_bytes() {
            hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
        }
    }
    hash
}

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Json(serde_json::Error),
    /// The broker rejected the request (bus or device error)
    Device(String),
    /// No `IOCC_SOCKET` and no platform default
    NoSocket,
    /// This platform has no broker transport
    Unsupported,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "broker I/O: {e}"),
            Error::Json(e) => write!(f, "invalid broker response: {e}"),
            Error::Device(e) => f.write_str(e),
            Error::NoSocket => f.write_str("no broker path: start `iocc tui` or set IOCC_SOCKET"),
            Error::Unsupported => {
                f.write_str("the device broker is not supported on this platform")
            }
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Json(e)
    }
}

/// Answer of the `ping` operation
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ping {
    pub protocol: u32,
    pub version: String,
}

/// Answer of the `scan` operation
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scan {
    pub info: String,
    pub devices: Vec<u8>,
}

/// One JSON object per line, matching the broker protocol
#[derive(Debug, Deserialize)]
pub struct Response {
    #[serde(default)]
    pub ok: bool,
    pub id: Option<u64>,
    pub error: Option<String>,
    pub info: Option<String>,
    #[serde(default)]
    pub data: Vec<u8>,
    #[serde(default)]
    pub devices: Vec<u8>,
    pub value: Option<bool>,
    pub protocol: Option<u32>,
    pub version: Option<String>,
}

#[cfg(any(unix, windows))]
mod imp {
    use super::*;
    use conn::Conn;
    use serde_json::{Value, json};
    use std::io::{BufRead, ErrorKind};

    /// Connection to a running TUI broker. Requests are serialized: send one
    /// line and read one line back before the next request.
    pub struct Bus {
        conn: Conn,
        next_id: u64,
    }

    impl Bus {
        /// Connects to the broker found through [`socket_path`]
        pub fn connect() -> Result<Bus, Error> {
            let path = socket_path().ok_or(Error::NoSocket)?;
            Bus::connect_path(path)
        }

        /// Connects to an explicit endpoint
        pub fn connect_path(path: impl AsRef<Path>) -> Result<Bus, Error> {
            let path = path.as_ref();
            Ok(Bus {
                conn: Conn::open(path)?,
                next_id: 0,
            })
        }

        fn call(&mut self, op: &str, fields: Value) -> Result<Response, Error> {
            self.next_id += 1;
            let mut object = serde_json::Map::new();
            object.insert("id".into(), self.next_id.into());
            object.insert("op".into(), op.into());
            if let Value::Object(extra) = fields {
                object.extend(extra);
            }
            let mut line = serde_json::to_string(&Value::Object(object))?;
            line.push('\n');
            self.conn.write_line(&line)?;

            let reply = self.conn.read_line()?.ok_or_else(|| {
                Error::Io(std::io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "broker closed the connection",
                ))
            })?;
            let response: Response = serde_json::from_str(reply.trim())?;
            if !response.ok {
                return Err(Error::Device(
                    response
                        .error
                        .unwrap_or_else(|| "broker rejected the request".into()),
                ));
            }
            Ok(response)
        }

        /// Checks that the peer speaks this protocol
        pub fn ping(&mut self) -> Result<Ping, Error> {
            let r = self.call("ping", json!({}))?;
            Ok(Ping {
                protocol: r.protocol.unwrap_or(0),
                version: r.version.unwrap_or_default(),
            })
        }

        /// Checks the bus and returns the MCP2221 information
        pub fn status(&mut self) -> Result<String, Error> {
            let r = self.call("status", json!({}))?;
            r.info
                .ok_or_else(|| Error::Device("broker did not return the device info".into()))
        }

        /// Probes the bus; also returns the device info
        pub fn scan(&mut self) -> Result<Scan, Error> {
            let r = self.call("scan", json!({}))?;
            Ok(Scan {
                info: r.info.unwrap_or_default(),
                devices: r.devices,
            })
        }

        /// Information about one I2C device (the broker runs a bus check)
        pub fn info(&mut self, address: u8) -> Result<String, Error> {
            let r = self.call("info", json!({"address": address}))?;
            r.info
                .ok_or_else(|| Error::Device("broker did not return the device info".into()))
        }

        /// Reads `count` bytes after writing `register`
        pub fn read(&mut self, address: u8, register: u8, count: usize) -> Result<Vec<u8>, Error> {
            if !(1..=256).contains(&count) {
                return Err(Error::Device(format!(
                    "count must be between 1 and 256, got {count}"
                )));
            }
            let r = self.call(
                "read",
                json!({"address": address, "register": register, "count": count}),
            )?;
            Ok(r.data)
        }

        /// Writes `data` after `register`
        pub fn write(&mut self, address: u8, register: u8, data: &[u8]) -> Result<(), Error> {
            self.call(
                "write",
                json!({"address": address, "register": register, "data": data}),
            )?;
            Ok(())
        }

        /// Reads one of the four GPIO pins (0-3)
        pub fn gpio_read(&mut self, pin: u8) -> Result<bool, Error> {
            let r = self.call("gpio_read", json!({"pin": pin}))?;
            r.value
                .ok_or_else(|| Error::Device("broker did not return the pin value".into()))
        }

        /// Drives one of the four GPIO pins (0-3) as an output
        pub fn gpio_write(&mut self, pin: u8, value: bool) -> Result<(), Error> {
            self.call("gpio_write", json!({"pin": pin, "value": value}))?;
            Ok(())
        }
    }

    fn read_line(reader: &mut impl BufRead) -> std::io::Result<Option<String>> {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        Ok(Some(line))
    }

    #[cfg(unix)]
    mod conn {
        use super::*;
        use std::io::{BufReader, Write};
        use std::os::unix::net::UnixStream;

        pub struct Conn {
            writer: UnixStream,
            reader: BufReader<UnixStream>,
        }

        impl Conn {
            pub fn open(path: &Path) -> Result<Conn, Error> {
                let writer = UnixStream::connect(path).map_err(|e| {
                    Error::Io(std::io::Error::new(
                        e.kind(),
                        format!("cannot connect to {}: {e}", path.display()),
                    ))
                })?;
                let reader = BufReader::new(writer.try_clone()?);
                Ok(Conn { writer, reader })
            }

            pub fn write_line(&mut self, line: &str) -> std::io::Result<()> {
                self.writer.write_all(line.as_bytes())?;
                self.writer.flush()
            }

            pub fn read_line(&mut self) -> std::io::Result<Option<String>> {
                read_line(&mut self.reader)
            }
        }
    }

    #[cfg(windows)]
    mod conn {
        use super::*;
        use interprocess::local_socket::prelude::*;
        use interprocess::local_socket::{GenericFilePath, Stream};
        use std::io::{BufReader, Write};

        pub struct Conn {
            stream: BufReader<Stream>,
        }

        impl Conn {
            pub fn open(path: &Path) -> Result<Conn, Error> {
                let name = path.to_fs_name::<GenericFilePath>().map_err(|e| {
                    Error::Io(std::io::Error::new(
                        e.kind(),
                        format!("{} is not a named pipe path: {e}", path.display()),
                    ))
                })?;
                let stream = Stream::connect(name).map_err(|e| {
                    Error::Io(std::io::Error::new(
                        e.kind(),
                        format!("cannot connect to {}: {e}", path.display()),
                    ))
                })?;
                Ok(Conn {
                    stream: BufReader::new(stream),
                })
            }

            pub fn write_line(&mut self, line: &str) -> std::io::Result<()> {
                self.stream.get_mut().write_all(line.as_bytes())?;
                self.stream.get_mut().flush()
            }

            pub fn read_line(&mut self) -> std::io::Result<Option<String>> {
                read_line(&mut self.stream)
            }
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use super::*;

    /// Stub kept for API compatibility: this platform has no broker transport
    pub struct Bus {
        _private: (),
    }

    impl Bus {
        pub fn connect() -> Result<Bus, Error> {
            Err(Error::Unsupported)
        }

        pub fn connect_path(_path: impl AsRef<Path>) -> Result<Bus, Error> {
            Err(Error::Unsupported)
        }

        pub fn ping(&mut self) -> Result<Ping, Error> {
            Err(Error::Unsupported)
        }

        pub fn status(&mut self) -> Result<String, Error> {
            Err(Error::Unsupported)
        }

        pub fn scan(&mut self) -> Result<Scan, Error> {
            Err(Error::Unsupported)
        }

        pub fn info(&mut self, _address: u8) -> Result<String, Error> {
            Err(Error::Unsupported)
        }

        pub fn read(
            &mut self,
            _address: u8,
            _register: u8,
            _count: usize,
        ) -> Result<Vec<u8>, Error> {
            Err(Error::Unsupported)
        }

        pub fn write(&mut self, _address: u8, _register: u8, _data: &[u8]) -> Result<(), Error> {
            Err(Error::Unsupported)
        }

        pub fn gpio_read(&mut self, _pin: u8) -> Result<bool, Error> {
            Err(Error::Unsupported)
        }

        pub fn gpio_write(&mut self, _pin: u8, _value: bool) -> Result<(), Error> {
            Err(Error::Unsupported)
        }
    }
}

pub use imp::Bus;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_path_can_be_overridden() {
        // SAFETY: this is the only test that changes these variables
        unsafe { std::env::set_var("IOCC_SOCKET", "/tmp/iocc-bus-test.sock") };
        assert_eq!(
            socket_path().unwrap(),
            PathBuf::from("/tmp/iocc-bus-test.sock")
        );
        unsafe { std::env::remove_var("IOCC_SOCKET") };
    }

    #[test]
    fn the_default_endpoint_matches_the_platform() {
        #[cfg(windows)]
        {
            let path = default_socket_path().unwrap();
            assert!(
                path.to_string_lossy().starts_with(r"\\.\pipe\iocc-"),
                "{}",
                path.display()
            );
        }
        #[cfg(not(windows))]
        let _ = default_socket_path();
    }

    #[cfg(any(unix, windows))]
    fn test_path(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        #[cfg(unix)]
        {
            let _ = tag;
            std::env::temp_dir().join(format!("iocc-bus-{}-{n}.sock", std::process::id()))
        }
        #[cfg(windows)]
        {
            PathBuf::from(format!(
                r"\\.\pipe\iocc-bus-{tag}-{}-{n}",
                std::process::id()
            ))
        }
    }

    #[cfg(any(unix, windows))]
    fn serve_test_client<R, W>(reader: R, mut writer: W)
    where
        R: std::io::Read,
        W: std::io::Write,
    {
        use std::io::{BufRead, BufReader};
        let mut reader = BufReader::new(reader);
        for _ in 0..5 {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let request: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            let id = request["id"].clone();
            let reply = match request["op"].as_str().unwrap() {
                "ping" => serde_json::json!({
                    "id": id, "ok": true, "protocol": PROTOCOL, "version": "test"
                }),
                "read" => serde_json::json!({"id": id, "ok": true, "data": [1, 2]}),
                "write" | "gpio_write" => serde_json::json!({"id": id, "ok": true}),
                "gpio_read" => serde_json::json!({"id": id, "ok": true, "value": true}),
                _ => serde_json::json!({"id": id, "ok": false, "error": "nope"}),
            };
            writeln!(writer, "{reply}").unwrap();
        }
    }

    #[cfg(any(unix, windows))]
    fn exercise_client(path: &Path) {
        let mut bus = Bus::connect_path(path).unwrap();
        let ping = bus.ping().unwrap();
        assert_eq!(
            ping,
            Ping {
                protocol: PROTOCOL,
                version: "test".into()
            }
        );
        assert_eq!(bus.read(0x4A, 2, 2).unwrap(), [1, 2]);
        bus.write(0x4A, 2, &[3]).unwrap();
        assert!(bus.gpio_read(0).unwrap());
        bus.gpio_write(0, true).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn round_trips_requests() {
        use std::os::unix::net::UnixListener;

        let path = test_path("round-trip");
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            serve_test_client(stream.try_clone().unwrap(), stream);
        });

        exercise_client(&path);
        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(windows)]
    #[test]
    fn round_trips_requests() {
        use interprocess::TryClone;
        use interprocess::local_socket::prelude::*;
        use interprocess::local_socket::{GenericFilePath, ListenerOptions};

        let path = test_path("round-trip");
        let name = path.as_path().to_fs_name::<GenericFilePath>().unwrap();
        let listener = ListenerOptions::new().name(name).create_sync().unwrap();
        let server = std::thread::spawn(move || {
            let stream = listener.accept().unwrap();
            serve_test_client(stream.try_clone().unwrap(), stream);
        });

        exercise_client(&path);
        server.join().unwrap();
    }
}
