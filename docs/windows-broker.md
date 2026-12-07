# Windows device broker

Status: implemented for the 1.4.0 release; local Windows cross-check covers
`iocc-bus` and the broker transport. The full Windows build and runtime are
exercised by CI (`windows-latest`) and the manual checklist below.

## Goal

Make the TUI device broker work on Windows, not just compile: `iocc tui` owns
the MCP2221 and exposes it to plugins and command-line runs through
`IOCC_SOCKET`, exactly like on Unix. The JSON protocol (`protocol: 1`) and the
public `iocc-bus` API stay the same; only the local IPC transport changes.

## Decision

Use Windows named pipes through the `interprocess` crate. Keep the Unix
implementation on `std` (`UnixListener`/`UnixStream`) so Linux and macOS builds
do not gain a dependency and keep their current behavior.

`interprocess` is a Windows-only target dependency:

```toml
[target.'cfg(windows)'.dependencies]
interprocess = { version = "2.4", default-features = false }
```

Alternatives considered:

- `uds_windows` (AF_UNIX on Windows): smaller diff, but requires Windows 10
  1803+/Server 2019, has no per-socket ACL, and is less idiomatic.
- TCP loopback: portable, but needs an auth token, port management and may
  trigger firewall prompts.
- Raw `windows-sys` named pipes: no extra dependency, but a lot of unsafe code
  for instance management and overlapped I/O.

## Endpoint naming

`iocc-bus::socket_path()` is the single source of truth:

1. a non-empty `IOCC_SOCKET` wins;
2. Unix: `$XDG_RUNTIME_DIR/iocc.sock`;
3. Windows: `\\.\pipe\iocc-<user>-<hash>`, one pipe per user, with a stable hash
   to keep sanitized user names from colliding.

The broker keeps its Unix fallback to `temp_dir()/iocc-<pid>.sock` when
`XDG_RUNTIME_DIR` is missing, so macOS behavior does not change.

`iocc-bus::supports_broker()` tells plugins whether to declare a view/action as
`shared` or `exclusive` without duplicating `cfg!(unix)`.

## Implementation

### `iocc-bus`

- `Bus` keeps the request/response logic; a platform `Conn` only does
  `open`, `write_line` and `read_line`.
- Unix: `UnixStream` + `try_clone` + `BufReader`.
- Windows: `interprocess::local_socket::Stream` in a `BufReader`; writes go
  through `BufReader::get_mut()`.
- Round-trip tests run on both platforms with a real listener.

### `iocc`

- `src/tui/broker.rs` gets a small `transport` module:
  - Unix: remove stale file, bind, `chmod 0600`, `try_clone`.
  - Windows: `ListenerOptions::new().name(name).create_sync()`, handle clone.
- `start_at` is shared: `claim` the name, `bind`, accept in a thread, serve each
  client in its own thread.
- On Windows, `claim` probes with a short timeout first: named pipes allow
  several server instances, so blindly binding would split clients between two
  TUIs. A live broker keeps the name; the new TUI stays in exclusive mode.
- `src/comm.rs`: `gpio_read`/`gpio_write` are no longer Unix-only.
- `src/tui/mod.rs` and `src/tui/backend.rs`: enable the broker on
  `any(unix, windows)`; keep the stub for other platforms.
- `App::drop` removes the endpoint only on Unix (a named pipe dies with the
  process).
- Tests: broker `start_at` -> `iocc_bus::Bus` -> `ping` on both platforms.

### Plugins and template

- `iocc-bench`, `iocc-powmon` and `templates/iocc-plugin` use
  `iocc_bus::supports_broker()` for the manifest `device` field.
- `IOCC_SOCKET` handling is no longer behind `#[cfg(unix)]`.
- `iocc-powmon` drops its private broker client and uses `iocc_bus::Bus`.
- Plugin repositories pick up the new behavior through the `v1.4.0` tag.

## Security

Unix keeps mode `0600`. Windows inherits the process default DACL, which
normally grants the current user, SYSTEM and Administrators. An optional
follow-up can set an explicit SDDL DACL through
`ListenerOptionsExt::security_descriptor`.

## Validation

- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and
  `cargo test` pass on Linux; CI runs the same commands on Linux, macOS and
  Windows, including the template crate.
- `cargo check`/`clippy -p iocc-bus --target x86_64-pc-windows-gnu --all-targets`
  pass locally, and a temporary crate cross-checked the Windows `transport`
  module (bind, claim, accept, split) against the target.
- The full `iocc` crate cannot be cross-checked locally because `rusb` needs a
  mingw C compiler (`x86_64-w64-mingw32-gcc`); `windows-latest` covers it.
- Manual on Windows: TUI starts the pipe, another terminal runs `iocc scan`,
  shared views stream while an exclusive action runs, a second TUI falls back
  to exclusive, and a stale `IOCC_SOCKET` falls back to direct access.
- The MCP2221 needs a WinUSB/libusbK driver (Zadig) for direct access.

## Follow-up

- `iocc-bench` and `iocc-powmon` are separate repositories that depend on
  `iocc-bus` by git tag. After `v1.4.0` is tagged, switch them to
  `tag = "v1.4.0"`, replace `cfg!(unix)` with `iocc_bus::supports_broker()` and
  drop the private broker client in `iocc-powmon` in favor of `iocc_bus::Bus`.
  They could not be updated before the tag without pointing at an unpublished
  revision.

