# Windows device broker

Status (2026-12-07): main repository implemented and pushed. PR
[#8](https://github.com/Thiapalm/iocc/pull/8) is open, references #7 and has green
CI on Linux, macOS and Windows (including the template job). The remaining work
is merging/tagging and moving the two external plugin repositories; the full
checklist is at the end of this document.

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

- `templates/iocc-plugin` is done: it uses `iocc_bus::supports_broker()` for the
  manifest `device` field, has no Unix gate around `IOCC_SOCKET`, and depends on
  `iocc-bus` 0.2.0.
- `iocc-bench` and `iocc-powmon` are separate repositories and are **not done
  yet**. They still depend on the `v1.3.0` tag (or have no `iocc-bus`
  dependency) and still use `cfg!(unix)` / a private Unix client.
- They pick up the new behavior through the `v1.4.0` tag, so their update is
  blocked on the merge and tag.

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

## Remaining work (handoff)

Resume from here in the next session. Branch: `feat/windows-broker`
(`fdfd264` + `4489fcb`). Do not delete the branch until the PR is merged and
`v1.4.0` is tagged.

### 1. Merge and tag

- [ ] Review and merge PR [#8](https://github.com/Thiapalm/iocc/pull/8) into
      `master`. It closes #7.
- [ ] Confirm the `release` workflow created the `v1.4.0` GitHub release/tag
      after the merge (the workflow reads the version from `Cargo.toml`).
- [ ] Publish `iocc-bus` 0.2.0 and `iocc` 1.4.0 to crates.io if the release
      process requires it; the workflow only creates the tag, it does not run
      `cargo publish`.

### 2. `iocc-bench` (separate repository)

- [ ] Change `iocc-bus` to `tag = "v1.4.0"` in `Cargo.toml`.
- [ ] Replace `cfg!(unix)` with `iocc_bus::supports_broker()` in
      `src/manifest.rs` (the `device` value and the test expectation).
- [ ] Remove the `#[cfg(unix)]` gates in `src/bus.rs`: the `PathBuf` import,
      `Bus::Broker`, the `IOCC_SOCKET` branch, the broker arms in
      `read`/`write` and the test module.
- [ ] Run fmt/clippy/tests; add or confirm Windows CI coverage.

### 3. `iocc-powmon` (separate repository)

- [ ] Add `iocc-bus = { git = "https://github.com/Thiapalm/iocc", tag = "v1.4.0" }`
      to `Cargo.toml` (it currently has no `iocc-bus` dependency).
- [ ] Delete the private client in `src/bus.rs` (the `Client` built on
      `std::os::unix::net::UnixStream`, around lines 79-132) and use
      `iocc_bus::Bus` for broker mode.
- [ ] Replace the hardcoded `"device": "shared"` entries in `src/manifest.rs`
      (6 occurrences) and the test at line ~91 with
      `iocc_bus::supports_broker()`.
- [ ] Run fmt/clippy/tests; add or confirm Windows CI coverage.

### 4. Manual Windows validation

- [ ] `iocc tui` creates `\\.\pipe\iocc-<user>-<hash>` and a `shared` view
      updates.
- [ ] In another terminal, `iocc scan`, `iocc read`/`write` and a plugin command
      reach the broker without "resource busy".
- [ ] A shared stream keeps running while another plugin runs a shared action;
      an exclusive action pauses and restarts it.
- [ ] A second TUI detects the live pipe, keeps the first broker and falls back
      to exclusive instead of splitting clients.
- [ ] A stale `IOCC_SOCKET` falls back to direct access; `--broker` fails with a
      clear message.
- [ ] GPIO read/write works through the broker.
- [ ] Direct USB access works after installing the MCP2221 WinUSB/libusbK driver
      with Zadig.

### 5. Optional security hardening

- [ ] Set an explicit DACL with
      `ListenerOptionsExt::security_descriptor` instead of inheriting the
      process default DACL.

