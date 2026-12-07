use super::backend::SharedDevice;
use crate::comm::{check_device, gpio_read, gpio_write, read_device, scan_addresses, write_device};
use serde::Deserialize;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[derive(Deserialize)]
struct Request {
    id: Option<u64>,
    op: String,
    address: Option<u8>,
    register: Option<u8>,
    count: Option<usize>,
    data: Option<Vec<u8>>,
    pin: Option<u8>,
    value: Option<bool>,
}

/**
 * Endpoint the TUI listens on for plugins that share the device. Plugins
 * receive it through IOCC_SOCKET. An explicit IOCC_SOCKET wins, which also lets
 * a client be pointed at a running TUI.
 */
pub fn socket_path() -> Option<PathBuf> {
    if let Some(path) = iocc_bus::socket_path() {
        return Some(path);
    }
    #[cfg(unix)]
    {
        // No runtime dir: a per process file in the temp dir, reachable only through IOCC_SOCKET
        Some(std::env::temp_dir().join(format!("iocc-{}.sock", std::process::id())))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/**
 * Starts accepting broker clients. Returns the endpoint path on success.
 */
pub fn start(shared: &Arc<SharedDevice>) -> Option<PathBuf> {
    start_at(shared, socket_path()?)
}

/**
 * Same as [`start`], listening on an explicit path. Tests use this to give every
 * `App` its own broker instead of fighting over the default endpoint.
 */
pub fn start_at(shared: &Arc<SharedDevice>, path: PathBuf) -> Option<PathBuf> {
    if !transport::claim(&path) {
        return None;
    }
    let listener = transport::bind(&path).ok()?;

    let shared = Arc::clone(shared);
    thread::spawn(move || {
        loop {
            match transport::accept(&listener) {
                Ok(stream) => {
                    let shared = Arc::clone(&shared);
                    thread::spawn(move || serve(stream, &shared));
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => thread::sleep(Duration::from_millis(50)),
            }
        }
    });
    Some(path)
}

/**
 * Removes the endpoint this TUI created. A named pipe disappears with the
 * process, so only Unix has a file to delete.
 */
pub fn cleanup(path: &Path) {
    #[cfg(unix)]
    {
        let _ = std::fs::remove_file(path);
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/**
 * Unique endpoint for tests, so parallel tests never rebind or remove each
 * other's broker.
 */
#[cfg(test)]
pub(crate) fn test_path(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    #[cfg(unix)]
    {
        let _ = tag;
        std::env::temp_dir().join(format!("iocc-test-{}-{n}.sock", std::process::id()))
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(
            r"\\.\pipe\iocc-test-{tag}-{}-{n}",
            std::process::id()
        ))
    }
}

fn serve(stream: transport::Stream, shared: &SharedDevice) {
    let Ok((reader, writer)) = transport::split(stream) else {
        return;
    };
    serve_lines(reader, writer, shared);
}

fn serve_lines<R: BufRead, W: Write>(reader: R, mut writer: W, shared: &SharedDevice) {
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let response = handle(shared, &line);
        if writeln!(writer, "{response}").is_err() {
            break;
        }
    }
}

fn handle(shared: &SharedDevice, line: &str) -> String {
    let request: Request = match serde_json::from_str(line) {
        Ok(r) => r,
        Err(e) => return serde_json::json!({"ok": false, "error": e.to_string()}).to_string(),
    };
    let id = request.id;
    let add = |mut value: serde_json::Value| {
        if let Some(id) = id {
            value["id"] = id.into();
        }
        value.to_string()
    };

    let result: Result<serde_json::Value, String> = match request.op.as_str() {
        "ping" => Ok(serde_json::json!({
            "ok": true,
            "protocol": 1,
            "version": env!("CARGO_PKG_VERSION"),
        })),
        "status" => shared
            .with(|dev| check_device(dev).map_err(|e| e.to_string()))
            .map(|info| serde_json::json!({"ok": true, "info": info})),
        "scan" => shared
            .with(|dev| {
                let info = check_device(dev).map_err(|e| e.to_string())?;
                Ok((info, scan_addresses(dev)))
            })
            .map(
                |(info, devices)| serde_json::json!({"ok": true, "info": info, "devices": devices}),
            ),
        "info" => address(&request).and_then(|address| {
            shared
                .with(|dev| check_device(dev).map_err(|e| e.to_string()))
                .map(|info| serde_json::json!({"ok": true, "info": info, "address": address}))
        }),
        "read" => address(&request).and_then(|address| {
            let reg = request.register.unwrap_or(0);
            let count = request.count.unwrap_or(1).clamp(1, 256);
            shared
                .with(|dev| read_device(dev, address, reg, count).map_err(|e| e.to_string()))
                .map(|data| serde_json::json!({"ok": true, "data": data}))
        }),
        "write" => address(&request).and_then(|address| {
            let reg = request.register.unwrap_or(0);
            let data = request.data.unwrap_or_default();
            shared
                .with(|dev| write_device(dev, address, reg, &data).map_err(|e| e.to_string()))
                .map(|()| serde_json::json!({"ok": true}))
        }),
        "gpio_read" => gpio_pin(&request).and_then(|pin| {
            shared
                .with(|dev| gpio_read(dev, pin as usize))
                .map(|value| serde_json::json!({"ok": true, "pin": pin, "value": value}))
        }),
        "gpio_write" => gpio_pin(&request).and_then(|pin| {
            let value = request
                .value
                .ok_or_else(|| "missing 'value' (true or false)".to_string())?;
            shared
                .with(|dev| gpio_write(dev, pin as usize, value))
                .map(|()| serde_json::json!({"ok": true, "pin": pin, "value": value}))
        }),
        other => Err(format!(
            "unknown op '{other}', use ping, status, scan, info, read, write, gpio_read or gpio_write"
        )),
    };

    match result {
        Ok(mut value) => {
            if let Some(id) = id {
                value["id"] = id.into();
            }
            value.to_string()
        }
        Err(e) => add(serde_json::json!({"ok": false, "error": e})),
    }
}

fn address(request: &Request) -> Result<u8, String> {
    match request.address {
        Some(a) if a <= 0x7F => Ok(a),
        _ => Err("missing or invalid address".into()),
    }
}

fn gpio_pin(request: &Request) -> Result<u8, String> {
    match request.pin {
        Some(pin @ 0..=3) => Ok(pin),
        Some(pin) => Err(format!("GPIO pin must be between 0 and 3, got {pin}")),
        None => Err("missing 'pin' (0-3)".into()),
    }
}

#[cfg(unix)]
mod transport {
    use std::io::{self, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;

    pub type Stream = UnixStream;

    pub struct Listener(UnixListener);

    pub fn claim(path: &Path) -> bool {
        let _ = std::fs::remove_file(path);
        true
    }

    pub fn bind(path: &Path) -> io::Result<Listener> {
        let listener = UnixListener::bind(path)?;
        // Only the current user may drive the bus through this socket
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        Ok(Listener(listener))
    }

    pub fn accept(listener: &Listener) -> io::Result<Stream> {
        listener.0.accept().map(|(stream, _)| stream)
    }

    pub fn split(stream: Stream) -> io::Result<(BufReader<Stream>, Stream)> {
        Ok((BufReader::new(stream.try_clone()?), stream))
    }
}

#[cfg(windows)]
mod transport {
    use interprocess::TryClone;
    use interprocess::local_socket::prelude::*;
    use interprocess::local_socket::{
        GenericFilePath, Listener as RawListener, ListenerOptions, Stream as LocalStream,
    };
    use std::io::{self, BufReader};
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::Duration;

    pub type Stream = LocalStream;

    pub struct Listener(RawListener);

    /**
     * Named pipes accept several server instances, so binding blindly would
     * split clients between two TUIs. Only take the name when no live broker
     * answers on it.
     */
    pub fn claim(path: &Path) -> bool {
        match probe(path) {
            Probe::Free => true,
            Probe::Busy | Probe::Unknown => false,
        }
    }

    enum Probe {
        Free,
        Busy,
        Unknown,
    }

    fn probe(path: &Path) -> Probe {
        let path = path.to_path_buf();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let probe = match iocc_bus::Bus::connect_path(&path) {
                Ok(mut bus) => match bus.ping() {
                    Ok(_) => Probe::Busy,
                    Err(_) => Probe::Unknown,
                },
                Err(iocc_bus::Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => Probe::Free,
                Err(_) => Probe::Unknown,
            };
            let _ = tx.send(probe);
        });
        rx.recv_timeout(Duration::from_millis(500))
            .unwrap_or(Probe::Unknown)
    }

    pub fn bind(path: &Path) -> io::Result<Listener> {
        let name = path.to_fs_name::<GenericFilePath>()?;
        ListenerOptions::new()
            .name(name)
            .create_sync()
            .map(Listener)
    }

    pub fn accept(listener: &Listener) -> io::Result<Stream> {
        listener.0.accept()
    }

    pub fn split(stream: Stream) -> io::Result<(BufReader<Stream>, Stream)> {
        let writer = stream.try_clone()?;
        Ok((BufReader::new(stream), writer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn invalid_requests_are_rejected_without_touching_the_device() {
        let (tx, _rx) = channel();
        let shared = Arc::new(SharedDevice::new_for_tests(tx));
        let out = handle(&shared, "not json");
        assert!(out.contains("error"));
        let out: serde_json::Value =
            serde_json::from_str(&handle(&shared, r#"{"id":7,"op":"nope","address":32}"#)).unwrap();
        assert_eq!(out["ok"], false);
        assert_eq!(out["id"], 7);
        let out: serde_json::Value =
            serde_json::from_str(&handle(&shared, r#"{"id":8,"op":"read"}"#)).unwrap();
        assert_eq!(out["ok"], false);
        assert!(out["error"].as_str().unwrap().contains("address"));
        let out: serde_json::Value =
            serde_json::from_str(&handle(&shared, r#"{"id":9,"op":"gpio_read","pin":9}"#)).unwrap();
        assert_eq!(out["ok"], false);
        assert!(out["error"].as_str().unwrap().contains("pin"));
    }

    #[test]
    fn ping_answers_without_the_device() {
        let (tx, _rx) = channel();
        let shared = Arc::new(SharedDevice::new_for_tests(tx));
        let out: serde_json::Value =
            serde_json::from_str(&handle(&shared, r#"{"id":3,"op":"ping"}"#)).unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(out["id"], 3);
        assert_eq!(out["protocol"], 1);
        assert_eq!(out["version"], env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn socket_path_can_be_overridden() {
        // SAFETY: no other test reads IOCC_SOCKET
        unsafe { std::env::set_var("IOCC_SOCKET", "/tmp/x.sock") };
        assert_eq!(socket_path().unwrap(), PathBuf::from("/tmp/x.sock"));
        unsafe { std::env::remove_var("IOCC_SOCKET") };
    }

    #[test]
    fn round_trips_between_the_broker_and_the_client() {
        let (tx, _rx) = channel();
        let shared = Arc::new(SharedDevice::new_for_tests(tx));
        let path = test_path("round-trip");
        let started = start_at(&shared, path).expect("broker should start");

        let mut bus = iocc_bus::Bus::connect_path(&started).expect("client should connect");
        let ping = bus.ping().expect("ping should succeed");
        assert_eq!(ping.protocol, iocc_bus::PROTOCOL);
        assert_eq!(ping.version, env!("CARGO_PKG_VERSION"));

        drop(bus);
        cleanup(&started);
    }

    #[cfg(windows)]
    #[test]
    fn a_live_broker_keeps_its_pipe() {
        let (tx, _rx) = channel();
        let shared = Arc::new(SharedDevice::new_for_tests(tx));
        let path = test_path("busy");
        let started = start_at(&shared, path.clone()).expect("first broker should start");
        assert!(start_at(&shared, path).is_none());
        cleanup(&started);
    }
}
