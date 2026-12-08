mod backend;
#[cfg(any(unix, windows))]
mod broker;
mod manifest;
mod record;
mod terminal;
mod ui;

use crate::config::Iocc;
use backend::{DeviceParams, Event as Ev, PluginEntry, Req};
use manifest::{Action, DeviceAccess, Metric, TableData, View, ViewKind};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use record::Recorder;
use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};
use terminal::TerminalSession;

pub const TABS: [&str; 5] = ["Scan", "Registers", "Plugins", "Log", "Terminal"];
/// Index of the Terminal tab (last one), used by the focus shortcut
const TERMINAL_TAB: usize = TABS.len() - 1;
const HISTORY: usize = 120;
const PENDING_EXPIRE: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Height reserved for each pinned panel when there are more watches than fit
const WATCH_PANEL_H: u16 = 8;

pub struct LogEntry {
    pub at: Duration,
    pub ok: bool,
    pub text: String,
}

pub enum ViewContent {
    Text(String),
    Table(TableData),
    Metrics(Vec<Metric>),
    Error(String),
}

pub struct ViewData {
    pub content: ViewContent,
    pub updated: Instant,
}

pub enum PromptKind {
    RegAddr,
    RegStart,
    RegCount,
    RegWrite,
    PluginArg {
        plugin: usize,
        action: usize,
        values: Vec<String>,
    },
    Confirm {
        plugin: usize,
        action: usize,
        values: Vec<String>,
    },
}

pub struct Pinned {
    pub plugin: String,
    pub view: View,
}

pub struct Prompt {
    pub title: String,
    pub hint: String,
    pub input: String,
    pub kind: PromptKind,
}

pub struct App {
    pub tab: usize,
    tx: Sender<Req>,
    rx: Receiver<Ev>,
    pub started: Instant,
    pub quit: bool,
    pub connected: Option<bool>,
    pub device_info: Option<String>,
    pub params: DeviceParams,

    pub found: BTreeSet<u8>,
    pub cursor: u8,
    pub scanning: bool,
    pub scanned: bool,

    pub reg_addr: u8,
    pub reg_start: u8,
    pub reg_count: u16,
    pub reg_data: Vec<u8>,
    pub reg_prev: Vec<u8>,
    pub reg_sel: usize,
    pub reg_poll: bool,
    reg_pending: bool,
    reg_last: Instant,
    pub read_only: bool,

    pub plugins: Vec<PluginEntry>,
    pub plugins_loaded: bool,
    pub plugin_sel: usize,
    /// Panel of the selected plugin targeted by `p`, `x`, `,`, `.`, `z` and scroll keys
    pub view_sel: usize,
    pub action_focus: bool,
    pub action_sel: usize,
    pub views: HashMap<String, ViewData>,
    pending: HashMap<String, Instant>,
    pub history: HashMap<String, VecDeque<f64>>,
    /// Metric drawn by each chart panel (keyed by view tag); `m` cycles it
    pub chart_metric: HashMap<String, String>,
    /// Vertical offset of each panel (keyed by view tag)
    pub scroll: HashMap<String, u16>,
    pub action_out: Option<(bool, String)>,
    running_actions: HashSet<String>,

    pub log: Vec<LogEntry>,
    pub log_scroll: usize,
    pub status: String,
    pub prompt: Option<Prompt>,

    /// Broker socket plugins use to share the device (None off Unix)
    pub socket: Option<PathBuf>,
    /// Streaming views currently running
    pub streams: HashSet<String>,
    /// Streaming views that ended by themselves; not restarted until the selection changes
    stream_done: HashSet<String>,
    /// True while an exclusive action owns the device (monitoring paused)
    pub exclusive_running: bool,
    /// Panels kept visible while other plugins are used
    pub pinned: Vec<Pinned>,
    /// First pinned panel shown in the Watches column
    pub watch_scroll: usize,
    /// Draw only the selected plugin panel (toggled with `z`)
    pub zoom: bool,
    /// CSV recording of the pinned metrics panels
    recorder: Option<Recorder>,

    /// Interactive shell shown in the Terminal tab (starts when the tab opens)
    pub terminal: Option<TerminalSession>,
    /// True while the keys are sent to the shell instead of the TUI
    pub terminal_focus: bool,
    /// Why the shell could not be started, shown in the placeholder
    pub terminal_error: Option<String>,
    /// Size of the terminal area seen by the last draw, applied to the pty
    pub terminal_size: Cell<(u16, u16)>,
    /// Spawn the shell automatically; tests keep it false so drawing never forks
    terminal_enabled: bool,
}

pub fn view_tag(plugin: &str, view: &str) -> String {
    format!("view:{plugin}:{view}")
}

fn device_params(config: &Iocc) -> DeviceParams {
    DeviceParams {
        speed: config.get_speed(),
        reset: config.is_reset_on_open(),
        timeout: config.get_timeout(),
    }
}

impl App {
    fn new(config: &Iocc) -> App {
        let mut app = App::with_backend(config, backend::spawn(device_params(config)));
        app.terminal_enabled = true;
        app
    }

    #[cfg(test)]
    fn new_for_tests(config: &Iocc) -> App {
        App::with_backend(config, backend::spawn_for_tests(device_params(config)))
    }

    fn with_backend(config: &Iocc, backend: backend::Backend) -> App {
        let params = device_params(config);
        let (tx, rx, socket) = (backend.tx, backend.rx, backend.socket);
        App {
            tab: 0,
            tx,
            rx,
            started: Instant::now(),
            quit: false,
            connected: None,
            device_info: None,
            params,
            found: BTreeSet::new(),
            cursor: config.get_address().min(0x77),
            scanning: false,
            scanned: false,
            reg_addr: config.get_address(),
            reg_start: 0,
            reg_count: 16,
            reg_data: Vec::new(),
            reg_prev: Vec::new(),
            reg_sel: 0,
            reg_poll: false,
            reg_pending: false,
            reg_last: Instant::now(),
            read_only: false,
            plugins: Vec::new(),
            plugins_loaded: false,
            plugin_sel: 0,
            view_sel: 0,
            action_focus: false,
            action_sel: 0,
            views: HashMap::new(),
            pending: HashMap::new(),
            history: HashMap::new(),
            chart_metric: HashMap::new(),
            scroll: HashMap::new(),
            action_out: None,
            running_actions: HashSet::new(),
            log: Vec::new(),
            log_scroll: 0,
            status: "Ready".into(),
            prompt: None,
            socket,
            streams: HashSet::new(),
            stream_done: HashSet::new(),
            exclusive_running: false,
            pinned: Vec::new(),
            watch_scroll: 0,
            zoom: false,
            recorder: None,
            terminal: None,
            terminal_focus: false,
            terminal_error: None,
            terminal_size: Cell::new((24, 80)),
            terminal_enabled: false,
        }
    }

    fn send(&self, req: Req) {
        let _ = self.tx.send(req);
    }

    pub fn push_log(&mut self, ok: bool, text: impl Into<String>) {
        let text = text.into();
        self.status = text.clone();
        self.log.push(LogEntry {
            at: self.started.elapsed(),
            ok,
            text,
        });
    }

    pub fn selected_plugin(&self) -> Option<&PluginEntry> {
        self.plugins.get(self.plugin_sel)
    }

    pub fn actions(&self) -> &[Action] {
        self.selected_plugin()
            .map(|p| p.manifest.actions.as_slice())
            .unwrap_or(&[])
    }

    /**
     * Panel currently selected inside the plugin (target of pin/scroll/zoom)
     */
    pub fn selected_view(&self) -> Option<&View> {
        self.selected_plugin()?.manifest.views.get(self.view_sel)
    }

    /**
     * Tag of the selected panel, if the plugin has any view
     */
    pub fn selected_tag(&self) -> Option<String> {
        let plugin = self.selected_plugin()?;
        let view = self.selected_view()?;
        Some(view_tag(&plugin.name, &view.id))
    }

    /**
     * Switches a chart panel between the metrics of the last sample (`m`),
     * starting from the one the manifest selects
     */
    fn cycle_chart_metric(&mut self) {
        let Some(plugin) = self.selected_plugin() else {
            return;
        };
        let Some(view) = plugin.manifest.views.get(self.view_sel) else {
            return;
        };
        if view.kind != ViewKind::Chart {
            return;
        }
        let tag = view_tag(&plugin.name, &view.id);
        let initial = view.metric.clone();
        let names: Vec<String> = match self.views.get(&tag).map(|d| &d.content) {
            Some(ViewContent::Metrics(metrics)) => metrics.iter().map(|m| m.name.clone()).collect(),
            _ => return,
        };
        if names.is_empty() {
            return;
        }
        let current = self
            .chart_metric
            .get(&tag)
            .cloned()
            .or(initial)
            .and_then(|name| names.iter().position(|n| *n == name))
            .unwrap_or(0);
        let next = (current + 1) % names.len();
        self.chart_metric.insert(tag, names[next].clone());
        self.status = format!("graph: {} ({}/{})", names[next], next + 1, names.len());
    }

    // ---- requests -------------------------------------------------------

    fn request_scan(&mut self) {
        if !self.scanning {
            self.scanning = true;
            self.send(Req::Scan);
        }
    }

    pub fn reg_count_clamped(&self) -> usize {
        (self.reg_count as usize).clamp(1, 256 - self.reg_start as usize)
    }

    fn request_read(&mut self) {
        if !self.reg_pending {
            self.reg_pending = true;
            self.reg_last = Instant::now();
            self.send(Req::Read {
                addr: self.reg_addr,
                reg: self.reg_start,
                count: self.reg_count_clamped(),
            });
        }
    }

    fn request_view(&mut self, plugin: &str, view: &View) {
        let tag = view_tag(plugin, &view.id);
        if view.device == DeviceAccess::Shared && self.socket.is_none() {
            self.views.insert(
                tag,
                ViewData {
                    content: ViewContent::Error(
                        "this panel needs the device broker (shared device), unavailable here"
                            .into(),
                    ),
                    updated: Instant::now(),
                },
            );
            return;
        }
        self.pending.insert(tag.clone(), Instant::now());
        self.send(Req::Plugin {
            tag,
            name: plugin.to_string(),
            args: view.command.clone(),
            shared: view.device == DeviceAccess::Shared,
        });
    }

    // ---- backend events ---------------------------------------------------

    fn drain_events(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            self.on_event(ev);
        }
    }

    fn on_event(&mut self, ev: Ev) {
        match ev {
            Ev::Connection(up) => self.connected = Some(up),
            Ev::Status(Ok(info)) => self.device_info = Some(info),
            Ev::Status(Err(e)) => self.push_log(false, format!("status: {e}")),
            Ev::Scan(result) => {
                self.scanning = false;
                self.scanned = true;
                match result {
                    Ok(found) => {
                        self.push_log(true, format!("scan: {} device(s) found", found.len()));
                        self.found = found.into_iter().collect();
                    }
                    Err(e) => self.push_log(false, format!("scan: {e}")),
                }
            }
            Ev::Read { addr, reg, result } => {
                self.reg_pending = false;
                match result {
                    Ok(data) => {
                        self.reg_prev = if self.reg_data.len() == data.len() {
                            std::mem::take(&mut self.reg_data)
                        } else {
                            data.clone()
                        };
                        self.reg_data = data;
                        self.reg_sel = self.reg_sel.min(self.reg_data.len().saturating_sub(1));
                        if !self.reg_poll {
                            self.push_log(
                                true,
                                format!("read {addr:#04X} @{reg:#04X} x{}", self.reg_data.len()),
                            );
                        }
                    }
                    Err(e) => {
                        self.reg_poll = false;
                        self.push_log(false, format!("read {addr:#04X} @{reg:#04X}: {e}"));
                    }
                }
            }
            Ev::Written {
                addr,
                reg,
                data,
                result,
            } => match result {
                Ok(()) => {
                    let bytes: Vec<String> = data.iter().map(|b| format!("{b:#04X}")).collect();
                    self.push_log(
                        true,
                        format!("write {addr:#04X} @{reg:#04X} <- {}", bytes.join(" ")),
                    );
                    self.request_read();
                }
                Err(e) => self.push_log(false, format!("write {addr:#04X} @{reg:#04X}: {e}")),
            },
            Ev::Plugins(entries) => {
                self.plugins_loaded = true;
                self.plugins = entries;
                self.plugin_sel = 0;
                self.view_sel = 0;
                self.zoom = false;
                self.clamp_watch_scroll();
                let described = self.plugins.iter().filter(|p| p.described).count();
                self.push_log(
                    true,
                    format!(
                        "plugins: {} found, {described} with TUI manifest",
                        self.plugins.len()
                    ),
                );
            }
            Ev::Plugin {
                tag,
                name,
                args,
                result,
            } => self.on_plugin_result(tag, name, args, result),
            Ev::StreamLine { tag, line } => self.on_stream_line(&tag, &line),
            Ev::StreamEnd {
                tag,
                code,
                stderr,
                stopped,
            } => self.on_stream_end(&tag, code, &stderr, stopped),
        }
    }

    fn on_plugin_result(
        &mut self,
        tag: String,
        name: String,
        args: Vec<String>,
        result: Result<backend::PluginOutput, String>,
    ) {
        let command = format!("iocc {name} {}", args.join(" "));
        if let Some(plugin) = tag.strip_prefix("describe:") {
            // A plugin answered a fresh manifest request: keep the new action
            // defaults without touching the panels or the running streams
            if let Ok(out) = result
                && let Some(manifest) = manifest::Manifest::parse(&out.stdout)
                && let Some(entry) = self.plugins.iter_mut().find(|p| p.name == plugin)
            {
                entry.manifest = manifest;
                entry.described = true;
            }
            return;
        }
        if let Some(rest) = tag.strip_prefix("view:") {
            self.pending.remove(&tag);
            let view_kind = rest
                .split_once(':')
                .and_then(|(plugin, id)| {
                    self.plugins
                        .iter()
                        .find(|p| p.name == plugin)?
                        .manifest
                        .views
                        .iter()
                        .find(|v| v.id == id)
                        .map(|v| v.kind)
                })
                .unwrap_or_default();
            let content = match result {
                Ok(out) if out.code == 0 => self.parse_view(&tag, view_kind, out.stdout),
                Ok(out) => ViewContent::Error(format!(
                    "exit code {}\n{}{}",
                    out.code, out.stdout, out.stderr
                )),
                Err(e) => ViewContent::Error(e),
            };
            if let ViewContent::Error(e) = &content {
                let first = e.lines().next().unwrap_or("").to_string();
                self.push_log(false, format!("{command}: {first}"));
            }
            self.views.insert(
                tag,
                ViewData {
                    content,
                    updated: Instant::now(),
                },
            );
        } else {
            self.running_actions.remove(&tag);
            self.exclusive_running = false;
            match result {
                Ok(out) => {
                    let ok = out.code == 0;
                    let mut text = out.stdout;
                    if !out.stderr.trim().is_empty() {
                        text.push_str(&out.stderr);
                    }
                    self.push_log(ok, format!("{command} -> exit {}", out.code));
                    self.action_out = Some((ok, text));
                    if ok {
                        // An action may have saved configuration (powmon does):
                        // reload its manifest so the next prompt shows the new value
                        self.refresh_manifest(&name);
                    }
                }
                Err(e) => {
                    self.push_log(false, format!("{command}: {e}"));
                    self.action_out = Some((false, e));
                }
            }
        }
    }

    fn parse_view(&mut self, tag: &str, kind: ViewKind, stdout: String) -> ViewContent {
        match kind {
            ViewKind::Text => ViewContent::Text(stdout),
            ViewKind::Table => manifest::parse_table(&stdout)
                .map(ViewContent::Table)
                .unwrap_or_else(ViewContent::Error),
            ViewKind::Metrics => self.metrics_content(tag, &stdout, true),
            ViewKind::Chart => self.metrics_content(tag, &stdout, false),
        }
    }

    /**
     * Asks one plugin for its manifest again, without reloading the others or
     * restarting any stream
     */
    fn refresh_manifest(&self, name: &str) {
        self.send(Req::Plugin {
            tag: format!("describe:{name}"),
            name: name.to_string(),
            args: vec![manifest::MANIFEST_FLAG.to_string()],
            shared: true,
        });
    }
    /**
     * Parses a metrics sample, appends it to the history and (for `metrics`
     * views) feeds the CSV recorder
     */
    fn metrics_content(&mut self, tag: &str, stdout: &str, record: bool) -> ViewContent {
        match manifest::parse_metrics(stdout) {
            Ok(metrics) => {
                for m in &metrics {
                    let h = self.history.entry(format!("{tag}:{}", m.name)).or_default();
                    if h.len() == HISTORY {
                        h.pop_front();
                    }
                    h.push_back(m.value);
                }
                if record {
                    self.record_metrics(tag, &metrics);
                }
                ViewContent::Metrics(metrics)
            }
            Err(e) => ViewContent::Error(e),
        }
    }

    // ---- periodic work ----------------------------------------------------

    fn tick(&mut self) {
        self.pending.retain(|_, at| at.elapsed() < PENDING_EXPIRE);

        // Keep the terminal drained even on other tabs, so a long command does
        // not accumulate bytes in the channel while the TUI shows something else.
        let ended = self.terminal.as_mut().and_then(|session| session.pump());
        if let Some(message) = ended {
            self.terminal_focus = false;
            self.push_log(false, format!("terminal: {message} (Enter restarts)"));
        }
        if self.tab == TERMINAL_TAB {
            if self.terminal.is_none() && self.terminal_error.is_none() {
                self.ensure_terminal();
            }
            if let Some(session) = &mut self.terminal {
                let (rows, cols) = self.terminal_size.get();
                session.resize(rows, cols);
            }
        }

        if self.tab == 1
            && self.reg_poll
            && !self.reg_pending
            && self.reg_last.elapsed() > POLL_INTERVAL
        {
            self.request_read();
        }

        if self.tab == 2 && !self.plugins_loaded && !self.pending.contains_key("load") {
            self.pending.insert("load".into(), Instant::now());
            self.send(Req::LoadPlugins);
        }
        if self.plugins_loaded && (self.tab == 2 || !self.pinned.is_empty()) {
            self.tick_views();
        }
    }

    /**
     * Views that must be alive right now: the pinned ones plus the selected plugin
     */
    fn wanted_views(&self) -> Vec<(String, View)> {
        let mut wanted: Vec<(String, View)> = self
            .pinned
            .iter()
            .map(|p| (p.plugin.clone(), p.view.clone()))
            .collect();
        if let Some(plugin) = self.selected_plugin() {
            for view in &plugin.manifest.views {
                let tag = view_tag(&plugin.name, &view.id);
                if !wanted.iter().any(|(p, v)| view_tag(p, &v.id) == tag) {
                    wanted.push((plugin.name.clone(), view.clone()));
                }
            }
        }
        wanted
    }

    fn tick_views(&mut self) {
        let wanted = self.wanted_views();
        let tags: HashSet<String> = wanted
            .iter()
            .map(|(plugin, view)| view_tag(plugin, &view.id))
            .collect();

        // Streams that are no longer wanted (selection or tab change)
        for tag in self.streams.iter().cloned().collect::<Vec<_>>() {
            if !tags.contains(&tag) {
                self.send(Req::StreamStop { tag: tag.clone() });
                self.streams.remove(&tag);
                self.views.remove(&tag);
            }
        }
        self.stream_done.retain(|tag| tags.contains(tag));

        if self.exclusive_running {
            return;
        }
        for (name, view) in wanted {
            let tag = view_tag(&name, &view.id);
            if view.stream {
                if self.streams.contains(&tag) || self.stream_done.contains(&tag) {
                    continue;
                }
                if view.device == DeviceAccess::Shared && self.socket.is_none() {
                    continue;
                }
                self.streams.insert(tag.clone());
                self.send(Req::StreamStart {
                    tag,
                    name: name.clone(),
                    args: view.command.clone(),
                });
            } else {
                if self.pending.contains_key(&tag) {
                    continue;
                }
                let due = match (self.views.get(&tag), view.refresh_ms) {
                    (None, _) => true,
                    (Some(d), Some(ms)) => d.updated.elapsed() >= Duration::from_millis(ms),
                    (Some(_), None) => false,
                };
                if due {
                    self.request_view(&name, &view);
                }
            }
        }
    }

    /**
     * Keeps a panel visible while other plugins are used (press again to unpin)
     */
    fn toggle_pin(&mut self) {
        let Some(plugin) = self.selected_plugin() else {
            return;
        };
        let name = plugin.name.clone();
        let Some(view) = plugin.manifest.views.get(self.view_sel).cloned() else {
            self.push_log(false, format!("{name} has no panel to pin"));
            return;
        };
        let tag = view_tag(&name, &view.id);
        if let Some(pos) = self
            .pinned
            .iter()
            .position(|p| view_tag(&p.plugin, &p.view.id) == tag)
        {
            self.pinned.remove(pos);
            self.clamp_watch_scroll();
            self.push_log(true, format!("unpinned {name}: {}", view.title()));
        } else {
            let title = view.title().to_string();
            self.pinned.push(Pinned {
                plugin: name.clone(),
                view,
            });
            self.push_log(
                true,
                format!("pinned {name}: {title} (stays visible on every tab)"),
            );
        }
    }

    /**
     * Removes the selected panel from the Watches column without toggling
     */
    fn unpin_selected(&mut self) {
        let Some(tag) = self.selected_tag() else {
            return;
        };
        let Some(pos) = self
            .pinned
            .iter()
            .position(|p| view_tag(&p.plugin, &p.view.id) == tag)
        else {
            self.push_log(false, "this panel is not pinned (press p to pin it)");
            return;
        };
        let pinned = self.pinned.remove(pos);
        self.clamp_watch_scroll();
        self.push_log(
            true,
            format!("unpinned {}: {}", pinned.plugin, pinned.view.title()),
        );
    }

    /**
     * Moves the selected pinned panel up or down in the Watches column
     */
    fn move_pin(&mut self, delta: isize) {
        let Some(tag) = self.selected_tag() else {
            return;
        };
        let Some(pos) = self
            .pinned
            .iter()
            .position(|p| view_tag(&p.plugin, &p.view.id) == tag)
        else {
            return;
        };
        let next = pos as isize + delta;
        if next >= 0 && (next as usize) < self.pinned.len() {
            self.pinned.swap(pos, next as usize);
            self.push_log(true, format!("moved watch to position {}", next + 1));
        }
    }

    fn clamp_watch_scroll(&mut self) {
        self.watch_scroll = self.watch_scroll.min(self.pinned.len().saturating_sub(1));
    }

    /**
     * Selects another panel of the current plugin with `[` and `]`
     */
    fn select_view(&mut self, delta: isize) {
        let Some(plugin) = self.selected_plugin() else {
            return;
        };
        let count = plugin.manifest.views.len();
        if count == 0 {
            return;
        }
        self.view_sel = (self.view_sel as isize + delta).rem_euclid(count as isize) as usize;
    }

    fn scroll_selected_view(&mut self, delta: i32) {
        let Some(tag) = self.selected_tag() else {
            return;
        };
        let max = self.view_lines(&tag).saturating_sub(1) as i32;
        let current = self.scroll.get(&tag).copied().unwrap_or(0) as i32;
        let next = (current + delta).clamp(0, max.max(0)) as u16;
        if next == 0 {
            self.scroll.remove(&tag);
        } else {
            self.scroll.insert(tag, next);
        }
    }

    fn view_lines(&self, tag: &str) -> usize {
        match self.views.get(tag).map(|d| &d.content) {
            Some(ViewContent::Text(text)) => text.lines().count(),
            Some(ViewContent::Table(table)) => table.rows.len(),
            Some(ViewContent::Metrics(metrics)) => metrics.len(),
            _ => 0,
        }
    }

    /**
     * Scrolls the Watches column when there are more pinned panels than fit
     */
    fn scroll_watches(&mut self, delta: isize) {
        let max = self.pinned.len().saturating_sub(1) as isize;
        self.watch_scroll = (self.watch_scroll as isize + delta).clamp(0, max) as usize;
    }

    /**
     * Starts or stops writing the pinned metrics panels to a CSV file
     */
    fn toggle_recording(&mut self) {
        if let Some(recorder) = self.recorder.take() {
            match recorder.finish() {
                Ok((path, rows)) => self.push_log(
                    true,
                    format!("recording saved to {} ({rows} rows)", path.display()),
                ),
                Err(e) => self.push_log(false, format!("recording: {e}")),
            }
            return;
        }
        if !self.pinned.iter().any(|p| p.view.kind == ViewKind::Metrics) {
            self.push_log(false, "pin a metrics panel before recording (p)");
            return;
        }
        match Recorder::create_default() {
            Ok(recorder) => {
                let path = recorder.path().display().to_string();
                self.recorder = Some(recorder);
                self.push_log(
                    true,
                    format!("recording pinned metrics to {path} (g to stop)"),
                );
            }
            Err(e) => self.push_log(false, format!("recording: {e}")),
        }
    }

    /**
     * Flushes and closes the recording, returning the path and the row count
     */
    fn stop_recording(&mut self) -> Option<(PathBuf, u64)> {
        let recorder = self.recorder.take()?;
        match recorder.finish() {
            Ok(saved) => Some(saved),
            Err(e) => {
                self.push_log(false, format!("recording: {e}"));
                None
            }
        }
    }

    pub fn is_recording(&self) -> bool {
        self.recorder.is_some()
    }

    fn record_metrics(&mut self, tag: &str, metrics: &[Metric]) {
        if self.recorder.is_none()
            || !self
                .pinned
                .iter()
                .any(|p| view_tag(&p.plugin, &p.view.id) == tag)
        {
            return;
        }
        let Some((plugin, view)) = tag
            .strip_prefix("view:")
            .and_then(|rest| rest.split_once(':'))
        else {
            return;
        };
        let err = self
            .recorder
            .as_mut()
            .and_then(|recorder| recorder.write(plugin, view, metrics).err());
        if let Some(e) = err {
            self.recorder.take();
            self.push_log(false, format!("recording stopped: {e}"));
        }
    }

    // ---- streams ------------------------------------------------------------

    fn stop_streams(&mut self) {
        for tag in std::mem::take(&mut self.streams) {
            self.send(Req::StreamStop { tag: tag.clone() });
            self.views.remove(&tag);
        }
    }

    fn view_kind(&self, tag: &str) -> ViewKind {
        tag.strip_prefix("view:")
            .and_then(|rest| rest.split_once(':'))
            .and_then(|(plugin, id)| {
                self.plugins
                    .iter()
                    .find(|p| p.name == plugin)?
                    .manifest
                    .views
                    .iter()
                    .find(|v| v.id == id)
                    .map(|v| v.kind)
            })
            .unwrap_or_default()
    }

    fn on_stream_line(&mut self, tag: &str, line: &str) {
        if line.trim().is_empty() || !self.streams.contains(tag) {
            return;
        }
        let kind = self.view_kind(tag);
        let content = match kind {
            ViewKind::Metrics => self.metrics_content(tag, line, true),
            ViewKind::Chart => self.metrics_content(tag, line, false),
            ViewKind::Table => match manifest::parse_table(line) {
                Ok(table) => ViewContent::Table(table),
                Err(e) => ViewContent::Error(e),
            },
            ViewKind::Text => {
                let mut text = match self.views.get(tag).map(|d| &d.content) {
                    Some(ViewContent::Text(t)) => t.clone(),
                    _ => String::new(),
                };
                text.push_str(line);
                text.push('\n');
                if text.lines().count() > 200 {
                    text = text.lines().skip(1).collect::<Vec<_>>().join("\n") + "\n";
                }
                ViewContent::Text(text)
            }
        };
        self.views.insert(
            tag.to_string(),
            ViewData {
                content,
                updated: Instant::now(),
            },
        );
    }

    fn on_stream_end(&mut self, tag: &str, code: Option<i32>, stderr: &str, stopped: bool) {
        if stopped {
            // Paused for an exclusive plugin or a context switch: restart when possible
            self.streams.remove(tag);
            self.views.remove(tag);
            return;
        }
        if !self.streams.remove(tag) {
            return;
        }
        self.stream_done.insert(tag.to_string());
        let message = match (code, stderr.trim()) {
            (Some(0), _) => "command exited".to_string(),
            (Some(code), "") => format!("command exited with code {code}"),
            (Some(code), stderr) => format!("command exited with code {code}: {stderr}"),
            (None, "") => "command stopped".to_string(),
            (None, stderr) => format!("command stopped: {stderr}"),
        };
        self.push_log(false, message.clone());
        self.views.insert(
            tag.to_string(),
            ViewData {
                content: ViewContent::Error(message),
                updated: Instant::now(),
            },
        );
    }

    fn reload_plugins(&mut self) {
        self.stop_streams();
        self.stream_done.clear();
        self.plugins_loaded = false;
        self.views.clear();
        self.scroll.clear();
        self.chart_metric.clear();
        self.pending.remove("load");
        self.view_sel = 0;
        self.zoom = false;
    }

    // ---- keyboard -----------------------------------------------------------

    fn on_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        if self.terminal_focus {
            // F12 releases the shell; every other key (including Ctrl+C) is
            // translated and sent to it.
            if key.code == KeyCode::F(12) {
                if key.kind == KeyEventKind::Press {
                    self.toggle_terminal_focus();
                }
            } else {
                self.on_terminal_key(key);
            }
            return;
        }
        if key.kind != KeyEventKind::Press {
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if self.prompt.is_some() {
            self.on_prompt_key(key);
            return;
        }
        if key.code == KeyCode::F(12) {
            self.toggle_terminal_focus();
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && self.tab == 2 {
            match key.code {
                KeyCode::Up => {
                    self.scroll_selected_view(-1);
                    return;
                }
                KeyCode::Down => {
                    self.scroll_selected_view(1);
                    return;
                }
                KeyCode::PageUp => {
                    self.scroll_selected_view(-10);
                    return;
                }
                KeyCode::PageDown => {
                    self.scroll_selected_view(10);
                    return;
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Tab => self.set_tab((self.tab + 1) % TABS.len()),
            KeyCode::BackTab => self.set_tab((self.tab + TABS.len() - 1) % TABS.len()),
            KeyCode::Char(c @ '1'..='5') => self.set_tab(c as usize - '1' as usize),
            KeyCode::PageUp if !self.pinned.is_empty() && self.tab != TERMINAL_TAB => {
                self.scroll_watches(-3)
            }
            KeyCode::PageDown if !self.pinned.is_empty() && self.tab != TERMINAL_TAB => {
                self.scroll_watches(3)
            }
            _ => match self.tab {
                0 => self.on_scan_key(key.code),
                1 => self.on_regs_key(key.code),
                2 => self.on_plugins_key(key.code),
                3 => self.on_log_key(key.code),
                _ => self.on_terminal_tab_key(key.code),
            },
        }
    }

    fn set_tab(&mut self, tab: usize) {
        self.tab = tab.min(TABS.len() - 1);
        if self.tab != TERMINAL_TAB {
            self.terminal_focus = false;
        }
        if self.tab == 0 && !self.scanned {
            self.request_scan();
        }
        if self.tab == TERMINAL_TAB && self.terminal.is_none() {
            self.ensure_terminal();
        }
    }

    // ---- terminal -----------------------------------------------------------

    /**
     * Starts the shell on first use. The pty is created with the size of the
     * last terminal draw, and then resized in `tick` when the tab changes size.
     */
    fn ensure_terminal(&mut self) {
        if self.terminal.is_some() || !self.terminal_enabled {
            return;
        }
        let (rows, cols) = self.terminal_size.get();
        match TerminalSession::spawn(rows, cols, self.socket.as_deref()) {
            Ok(session) => {
                self.terminal = Some(session);
                self.terminal_error = None;
                if self.tab == TERMINAL_TAB && !self.terminal_focus {
                    self.status =
                        "Terminal · F12 or Enter to type, PgUp/PgDn to scroll".to_string();
                }
            }
            Err(err) => {
                self.terminal_error = Some(err.clone());
                self.push_log(false, format!("terminal: {err}"));
            }
        }
    }

    fn restart_terminal(&mut self) {
        // Dropping the failed session closes its pty and kills the child
        self.terminal = None;
        self.terminal_error = None;
        self.ensure_terminal();
        self.focus_terminal();
    }

    fn focus_terminal(&mut self) {
        self.terminal_focus = self.terminal.is_some();
        if self.terminal_focus {
            self.status = "Terminal focused · keys go to the shell · F12 releases".to_string();
        }
    }

    fn toggle_terminal_focus(&mut self) {
        if self.terminal_focus {
            self.terminal_focus = false;
            self.status = "Terminal · F12 or Enter to type, PgUp/PgDn to scroll".to_string();
            return;
        }
        if self.tab != TERMINAL_TAB {
            self.set_tab(TERMINAL_TAB);
        }
        self.ensure_terminal();
        self.focus_terminal();
    }

    /**
     * Keys while the shell owns the keyboard. Ctrl+C is sent to the shell here
     * (the TUI keeps quitting with Ctrl+C only outside the focus).
     */
    fn on_terminal_key(&mut self, key: KeyEvent) {
        let Some(session) = &self.terminal else {
            self.terminal_focus = false;
            return;
        };
        let exited = session.exited().is_some();
        let application_cursor = session.screen().application_cursor();
        if exited {
            match key.code {
                KeyCode::Enter => self.restart_terminal(),
                KeyCode::Esc => {
                    self.terminal_focus = false;
                    self.status = "Terminal · Enter restarts the shell".to_string();
                }
                _ => {}
            }
            return;
        }
        let Some(bytes) = terminal::key_bytes(&key, application_cursor) else {
            return;
        };
        self.write_terminal(&bytes);
    }

    fn write_terminal(&mut self, bytes: &[u8]) {
        let result = self.terminal.as_mut().map(|session| {
            session.scroll_to_bottom();
            session.write(bytes)
        });
        if let Some(Err(err)) = result {
            let message = format!("terminal: {err}");
            if let Some(session) = &mut self.terminal {
                session.mark_exited(message.clone());
            }
            self.terminal_focus = false;
            self.push_log(false, message);
        }
    }

    fn on_terminal_tab_key(&mut self, code: KeyCode) {
        if self.terminal.is_none() {
            if code == KeyCode::Enter {
                self.ensure_terminal();
            }
            return;
        }
        let exited = self
            .terminal
            .as_ref()
            .is_some_and(|session| session.exited().is_some());
        match code {
            KeyCode::PageUp => {
                if let Some(session) = &mut self.terminal {
                    session.scroll(-5);
                }
            }
            KeyCode::PageDown => {
                if let Some(session) = &mut self.terminal {
                    session.scroll(5);
                }
            }
            KeyCode::Enter if exited => self.restart_terminal(),
            KeyCode::Enter => self.focus_terminal(),
            _ => {}
        }
    }

    fn on_scan_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(0x7F),
            KeyCode::Up => self.cursor = self.cursor.saturating_sub(16),
            KeyCode::Down => self.cursor = (self.cursor + 16).min(0x7F),
            KeyCode::Char('s') => self.request_scan(),
            KeyCode::Char('i') => self.send(Req::Status),
            KeyCode::Enter => {
                self.reg_addr = self.cursor;
                self.reg_data.clear();
                self.tab = 1;
                self.request_read();
            }
            _ => {}
        }
    }

    fn open_prompt(&mut self, title: &str, hint: &str, kind: PromptKind, initial: String) {
        self.prompt = Some(Prompt {
            title: title.into(),
            hint: hint.into(),
            input: initial,
            kind,
        });
    }

    fn on_regs_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Up => self.reg_sel = self.reg_sel.saturating_sub(1),
            KeyCode::Down => {
                self.reg_sel = (self.reg_sel + 1).min(self.reg_data.len().saturating_sub(1))
            }
            KeyCode::Char('r') => self.request_read(),
            KeyCode::Char('p') => self.reg_poll = !self.reg_poll,
            KeyCode::Char('m') => self.read_only = !self.read_only,
            KeyCode::Char('a') => self.open_prompt(
                "Device address",
                "7bit hex, 0x03-0x77",
                PromptKind::RegAddr,
                format!("{:02X}", self.reg_addr),
            ),
            KeyCode::Char('g') => self.open_prompt(
                "Start register",
                "hex, 0x00-0xFF",
                PromptKind::RegStart,
                format!("{:02X}", self.reg_start),
            ),
            KeyCode::Char('n') => self.open_prompt(
                "Bytes to read",
                "decimal, 1-256",
                PromptKind::RegCount,
                self.reg_count.to_string(),
            ),
            KeyCode::Enter if self.reg_data.is_empty() => self.request_read(),
            KeyCode::Enter if self.read_only => {
                self.push_log(false, "read only mode is on, press m to allow writes")
            }
            KeyCode::Enter => {
                let reg = self.reg_start as usize + self.reg_sel;
                self.open_prompt(
                    &format!("Write register {reg:#04X}"),
                    "hex byte",
                    PromptKind::RegWrite,
                    String::new(),
                );
            }
            _ => {}
        }
    }

    fn on_plugins_key(&mut self, code: KeyCode) {
        let count = self.plugins.len();
        if self.action_focus {
            let n = self.actions().len();
            match code {
                KeyCode::Up => self.action_sel = self.action_sel.saturating_sub(1),
                KeyCode::Down => self.action_sel = (self.action_sel + 1).min(n.saturating_sub(1)),
                KeyCode::Esc | KeyCode::Left => self.action_focus = false,
                KeyCode::Enter if n > 0 => self.start_action(self.plugin_sel, self.action_sel),
                _ => {}
            }
            return;
        }
        match code {
            KeyCode::Up => self.select_plugin(self.plugin_sel.saturating_sub(1)),
            KeyCode::Down => self.select_plugin((self.plugin_sel + 1).min(count.saturating_sub(1))),
            KeyCode::Char('[') => self.select_view(-1),
            KeyCode::Char(']') => self.select_view(1),
            KeyCode::Right | KeyCode::Enter if !self.zoom && !self.actions().is_empty() => {
                self.action_focus = true;
                self.action_sel = 0;
            }
            KeyCode::Char('R') => self.reload_plugins(),
            KeyCode::Char('p') => self.toggle_pin(),
            KeyCode::Char('x') => self.unpin_selected(),
            KeyCode::Char(',') => self.move_pin(-1),
            KeyCode::Char('.') => self.move_pin(1),
            KeyCode::Char('z') => {
                if self.selected_view().is_some() {
                    self.zoom = !self.zoom;
                }
            }
            KeyCode::Char('g') => self.toggle_recording(),
            KeyCode::Char('m') => self.cycle_chart_metric(),
            KeyCode::Char('P') => {
                let count = self.pinned.len();
                self.pinned.clear();
                self.watch_scroll = 0;
                self.push_log(true, format!("{count} watch(es) unpinned"));
            }
            _ => {}
        }
    }

    fn select_plugin(&mut self, index: usize) {
        if index != self.plugin_sel {
            self.plugin_sel = index;
            self.view_sel = 0;
            self.action_sel = 0;
            self.zoom = false;
            self.action_out = None;
        }
    }

    fn on_log_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Up => self.log_scroll = (self.log_scroll + 1).min(self.log.len()),
            KeyCode::Down => self.log_scroll = self.log_scroll.saturating_sub(1),
            KeyCode::Char('c') => {
                self.log.clear();
                self.log_scroll = 0;
            }
            _ => {}
        }
    }

    /**
     * Collects the arguments of an action one prompt at a time, then runs it
     */
    fn start_action(&mut self, plugin: usize, action: usize) {
        self.continue_action(plugin, action, Vec::new());
    }

    fn continue_action(&mut self, plugin: usize, action: usize, values: Vec<String>) {
        let Some(act) = self
            .plugins
            .get(plugin)
            .and_then(|p| p.manifest.actions.get(action))
            .cloned()
        else {
            return;
        };
        if let Some(spec) = act.args.get(values.len()) {
            let hint = match spec.options.is_empty() {
                true => String::new(),
                false => format!("options: {}", spec.options.join(", ")),
            };
            self.open_prompt(
                &format!("{} - {}", act.title(), spec.title()),
                &hint,
                PromptKind::PluginArg {
                    plugin,
                    action,
                    values,
                },
                spec.default.clone().unwrap_or_default(),
            );
        } else if act.confirm {
            self.open_prompt(
                &format!("Run '{}'?", act.title()),
                "type y to confirm",
                PromptKind::Confirm {
                    plugin,
                    action,
                    values,
                },
                String::new(),
            );
        } else {
            self.run_action(plugin, &act, &values);
        }
    }

    fn run_action(&mut self, plugin: usize, act: &Action, values: &[String]) {
        let Some(name) = self.plugins.get(plugin).map(|p| p.name.clone()) else {
            return;
        };
        let tag = format!("action:{name}:{}", act.id);
        if !self.running_actions.insert(tag.clone()) {
            return;
        }
        let shared = act.device == DeviceAccess::Shared;
        if shared && self.socket.is_none() {
            self.push_log(
                false,
                "action needs a shared device but no broker socket is available",
            );
            self.running_actions.remove(&tag);
            return;
        }
        if !shared {
            // The plugin opens the chip itself: pause monitoring until it finishes
            self.exclusive_running = true;
            self.stop_streams();
        }
        self.action_out = Some((true, "Running...".into()));
        self.send(Req::Plugin {
            tag,
            name,
            args: act.build_args(values),
            shared,
        });
    }

    fn on_prompt_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.prompt = None,
            KeyCode::Backspace => {
                if let Some(p) = &mut self.prompt {
                    p.input.pop();
                }
            }
            KeyCode::Char(c) => {
                if let Some(p) = &mut self.prompt {
                    p.input.push(c);
                }
            }
            KeyCode::Enter => {
                let Some(prompt) = self.prompt.take() else {
                    return;
                };
                if let Err(msg) = self.submit_prompt(&prompt) {
                    self.status = msg;
                    self.prompt = Some(prompt);
                }
            }
            _ => {}
        }
    }

    fn submit_prompt(&mut self, prompt: &Prompt) -> Result<(), String> {
        let input = prompt.input.trim();
        let hex = |s: &str| {
            let s = s
                .strip_prefix("0x")
                .or_else(|| s.strip_prefix("0X"))
                .unwrap_or(s);
            u8::from_str_radix(s, 16).map_err(|_| format!("'{s}' is not a hex byte"))
        };
        match &prompt.kind {
            PromptKind::RegAddr => {
                let a = hex(input)?;
                if !(0x03..=0x77).contains(&a) {
                    return Err("address must be between 0x03 and 0x77".into());
                }
                self.reg_addr = a;
                self.reg_data.clear();
                self.request_read();
            }
            PromptKind::RegStart => {
                self.reg_start = hex(input)?;
                self.reg_data.clear();
                self.request_read();
            }
            PromptKind::RegCount => {
                let n: u16 = input.parse().map_err(|_| "not a number".to_string())?;
                if !(1..=256).contains(&n) {
                    return Err("count must be between 1 and 256".into());
                }
                self.reg_count = n;
                self.reg_data.clear();
                self.request_read();
            }
            PromptKind::RegWrite => {
                let value = hex(input)?;
                self.send(Req::Write {
                    addr: self.reg_addr,
                    reg: self.reg_start.wrapping_add(self.reg_sel as u8),
                    data: vec![value],
                });
            }
            PromptKind::PluginArg {
                plugin,
                action,
                values,
            } => {
                let spec = self
                    .plugins
                    .get(*plugin)
                    .and_then(|p| p.manifest.actions.get(*action))
                    .and_then(|a| a.args.get(values.len()))
                    .cloned();
                if let Some(spec) = spec {
                    spec.validate(input)?;
                }
                let mut values = values.clone();
                values.push(input.to_string());
                self.continue_action(*plugin, *action, values);
            }
            PromptKind::Confirm {
                plugin,
                action,
                values,
            } => {
                if matches!(input, "y" | "Y" | "yes")
                    && let Some(act) = self
                        .plugins
                        .get(*plugin)
                        .and_then(|p| p.manifest.actions.get(*action))
                        .cloned()
                {
                    self.run_action(*plugin, &act, values);
                }
            }
        }
        Ok(())
    }
}

/**
 * Removes the broker endpoint this TUI created. A Unix socket file would only
 * confuse the next client; a Windows named pipe disappears with the process.
 */
fn cleanup_endpoint(path: &std::path::Path) {
    #[cfg(any(unix, windows))]
    broker::cleanup(path);
    #[cfg(not(any(unix, windows)))]
    let _ = path;
}

/**
 * Removes the broker endpoint this TUI created. The thread that listens on it
 * ends with the process, so a stale path would only confuse the next client.
 */
impl Drop for App {
    fn drop(&mut self) {
        if let Some(path) = &self.socket {
            cleanup_endpoint(path);
        }
    }
}

/**
 * Runs the TUI until the user quits
 */
pub fn run(config: &Iocc) -> std::io::Result<()> {
    let mut app = App::new(config);
    app.send(Req::Status);
    app.request_scan();
    let mut terminal = ratatui::try_init()?;
    let result = (|| {
        while !app.quit {
            terminal.draw(|frame| ui::draw(frame, &app))?;
            if event::poll(Duration::from_millis(100))?
                && let Event::Key(key) = event::read()?
            {
                app.on_key(key);
            }
            app.drain_events();
            app.tick();
        }
        Ok(())
    })();
    app.stop_streams();
    let saved = app.stop_recording();
    ratatui::restore();
    if let Some((path, rows)) = saved {
        println!("recording saved to {} ({rows} data rows)", path.display());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn render(app: &App) -> String {
        let mut term = Terminal::new(TestBackend::new(110, 32)).unwrap();
        term.draw(|f| ui::draw(f, app)).unwrap();
        let buf = term.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_all_tabs() {
        let mut app = App::new_for_tests(&Iocc::default());
        app.connected = Some(true);
        app.found.extend([0x20, 0x4A]);
        app.reg_data = vec![0xFF, 0x00, 0x08, 0x41];
        app.reg_prev = vec![0xFF, 0x00, 0x00, 0x41];
        app.push_log(true, "scan: 2 device(s) found");

        let scan = render(&app);
        assert!(scan.contains("I2C bus") && scan.contains("■"));

        app.tab = 1;
        let regs = render(&app);
        assert!(regs.contains("00001000") && regs.contains("0x03"));

        app.tab = 3;
        assert!(render(&app).contains("scan: 2 device(s)"));
        println!("{scan}\n{regs}");
    }

    #[test]
    fn terminal_tab_is_reachable_and_does_not_steal_keys_unfocused() {
        let mut app = App::new_for_tests(&Iocc::default());
        app.on_key(KeyEvent::new(KeyCode::Char('5'), KeyModifiers::NONE));
        assert_eq!(app.tab, 4);
        assert!(!app.terminal_focus);

        let screen = render(&app);
        assert!(screen.contains("5 Terminal"), "{screen}");
        assert!(screen.contains("F12"), "{screen}");

        // Tests disable the automatic spawn, so F12 has no shell to focus
        app.on_key(KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE));
        assert!(!app.terminal_focus);

        // Outside the focus the usual keys still belong to the TUI
        app.on_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert!(app.quit);
    }

    #[cfg(unix)]
    #[test]
    fn terminal_focus_sends_keys_and_keeps_ctrl_c_for_the_shell() {
        let mut app = App::new_for_tests(&Iocc::default());
        app.terminal =
            Some(TerminalSession::spawn_for_test("/bin/sh", &[], 24, 80).expect("shell session"));
        app.tab = 4;
        app.on_key(KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE));
        assert!(app.terminal_focus);

        for character in "printf 'from the terminal\\n'".chars() {
            app.on_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
        }
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        let wait = |app: &mut App, cond: &dyn Fn(&App) -> bool| {
            for _ in 0..100 {
                app.tick();
                if cond(app) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("timed out\n{}", render(app));
        };
        wait(&mut app, &|app| {
            app.terminal
                .as_ref()
                .is_some_and(|session| session.screen().contents().contains("from the terminal"))
        });

        // Ctrl+C is a byte for the shell while the terminal has the focus
        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!app.quit);

        // F12 gives the keyboard back and the TUI shortcut works again
        app.on_key(KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE));
        assert!(!app.terminal_focus);
        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.quit);

        let screen = render(&app);
        assert!(screen.contains("from the terminal"), "{screen}");
    }

    fn test_view(id: &str) -> View {
        View {
            id: id.into(),
            label: None,
            command: Vec::new(),
            kind: ViewKind::Metrics,
            refresh_ms: None,
            stream: true,
            metric: None,
            min: None,
            max: None,
            device: DeviceAccess::Exclusive,
        }
    }

    fn test_app_with_views(ids: &[&str]) -> App {
        let mut app = App::new_for_tests(&Iocc::default());
        app.plugins = vec![PluginEntry {
            name: "p".into(),
            path: PathBuf::new(),
            described: true,
            manifest: manifest::Manifest {
                protocol: 1,
                views: ids.iter().map(|id| test_view(id)).collect(),
                ..Default::default()
            },
        }];
        app.plugins_loaded = true;
        app
    }

    #[test]
    fn pins_the_selected_panel_and_allows_several_per_plugin() {
        let mut app = test_app_with_views(&["one", "two"]);
        app.select_view(1);
        assert_eq!(app.view_sel, 1);
        app.toggle_pin();
        assert_eq!(app.pinned.len(), 1);
        assert_eq!(app.pinned[0].view.id, "two");

        app.select_view(-1);
        app.toggle_pin();
        assert_eq!(app.pinned.len(), 2);
        assert_eq!(app.pinned[1].view.id, "one");

        // selected view is "one", at the end: move it up
        app.move_pin(-1);
        assert_eq!(app.pinned[0].view.id, "one");
        assert_eq!(app.pinned[1].view.id, "two");

        app.unpin_selected();
        assert_eq!(app.pinned.len(), 1);
        assert_eq!(app.pinned[0].view.id, "two");
    }

    #[test]
    fn scrolls_the_selected_panel() {
        let mut app = test_app_with_views(&["one"]);
        let tag = view_tag("p", "one");
        app.views.insert(
            tag.clone(),
            ViewData {
                content: ViewContent::Text("a\nb\nc".into()),
                updated: Instant::now(),
            },
        );
        app.scroll_selected_view(2);
        assert_eq!(app.scroll.get(&tag), Some(&2));
        app.scroll_selected_view(10);
        assert_eq!(app.scroll.get(&tag), Some(&2));
        app.scroll_selected_view(-10);
        assert!(!app.scroll.contains_key(&tag));
    }

    #[test]
    fn zoom_draws_only_the_selected_panel() {
        let mut app = test_app_with_views(&["one", "two"]);
        for (id, text) in [("one", "FIRST PANEL"), ("two", "SECOND PANEL")] {
            app.views.insert(
                view_tag("p", id),
                ViewData {
                    content: ViewContent::Text(text.into()),
                    updated: Instant::now(),
                },
            );
        }
        app.tab = 2;
        app.view_sel = 1;
        app.zoom = true;
        let screen = render(&app);
        assert!(screen.contains("SECOND PANEL"), "{screen}");
        assert!(!screen.contains("FIRST PANEL"), "{screen}");
    }

    #[test]
    fn watch_column_scrolls_when_panels_do_not_fit() {
        let mut app = test_app_with_views(&["one"]);
        for id in 0..6 {
            app.pinned.push(Pinned {
                plugin: "p".into(),
                view: test_view(&format!("v{id}")),
            });
        }
        app.tab = 2;
        app.watch_scroll = 3;
        let screen = render(&app);
        assert!(screen.contains("Watches (p/P) 4-6/6"), "{screen}");
    }

    #[test]
    fn records_only_pinned_metrics() {
        let mut app = test_app_with_views(&["one", "two"]);
        app.pinned.push(Pinned {
            plugin: "p".into(),
            view: test_view("one"),
        });
        let path = std::env::temp_dir().join(format!("iocc-record-app-{}.csv", std::process::id()));
        app.recorder = Some(Recorder::create(path.clone()).unwrap());
        app.record_metrics(
            "view:p:one",
            &[Metric {
                name: "Current".into(),
                value: 1.25,
                unit: Some("A".into()),
            }],
        );
        app.record_metrics(
            "view:p:two",
            &[Metric {
                name: "Ignored".into(),
                value: 0.0,
                unit: None,
            }],
        );
        let (saved, rows) = app.stop_recording().unwrap();
        assert_eq!(saved, path);
        assert_eq!(rows, 1);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(",p,one,Current,A,1.25"));
        assert!(!text.contains("Ignored"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn chart_uses_the_metric_history() {
        let mut app = App::new_for_tests(&Iocc::default());
        let view = View {
            id: "graph".into(),
            label: Some("Current graph".into()),
            command: Vec::new(),
            kind: ViewKind::Chart,
            refresh_ms: None,
            stream: false,
            metric: Some("Current".into()),
            min: None,
            max: None,
            device: DeviceAccess::Shared,
        };
        app.plugins = vec![PluginEntry {
            name: "p".into(),
            path: PathBuf::new(),
            described: true,
            manifest: manifest::Manifest {
                protocol: 1,
                views: vec![view],
                ..Default::default()
            },
        }];
        app.plugins_loaded = true;
        let tag = view_tag("p", "graph");
        let history = app.history.entry(format!("{tag}:Current")).or_default();
        history.extend([1.0, 1.2, 1.4]);
        app.views.insert(
            tag,
            ViewData {
                content: ViewContent::Metrics(vec![Metric {
                    name: "Current".into(),
                    value: 1.4,
                    unit: Some("A".into()),
                }]),
                updated: Instant::now(),
            },
        );
        app.tab = 2;
        app.zoom = true;

        let screen = render(&app);
        assert!(screen.contains("Current: 1.400 A"), "{screen}");
        assert!(
            screen.contains("min 1.000") && screen.contains("3 samples"),
            "{screen}"
        );
        assert!(
            screen.contains("time") && screen.contains("1.40"),
            "{screen}"
        );
    }

    #[test]
    fn chart_can_fix_the_axis_for_a_discrete_metric() {
        let mut app = App::new_for_tests(&Iocc::default());
        let view = View {
            id: "graph".into(),
            label: Some("Ignition".into()),
            command: Vec::new(),
            kind: ViewKind::Chart,
            refresh_ms: None,
            stream: false,
            metric: Some("Ignition".into()),
            min: Some(0.0),
            max: Some(1.0),
            device: DeviceAccess::Shared,
        };
        app.plugins = vec![PluginEntry {
            name: "p".into(),
            path: PathBuf::new(),
            described: true,
            manifest: manifest::Manifest {
                protocol: 1,
                views: vec![view],
                ..Default::default()
            },
        }];
        app.plugins_loaded = true;
        let tag = view_tag("p", "graph");
        let history = app.history.entry(format!("{tag}:Ignition")).or_default();
        history.extend([0.0, 1.0, 0.0]);
        app.views.insert(
            tag,
            ViewData {
                content: ViewContent::Metrics(vec![Metric {
                    name: "Ignition".into(),
                    value: 0.0,
                    unit: None,
                }]),
                updated: Instant::now(),
            },
        );
        app.tab = 2;
        app.zoom = true;

        let screen = render(&app);
        // Fixed bounds keep the axis at 0..1 instead of padding it to -0.1..1.1
        assert!(screen.contains("min 0  max 1"), "{screen}");
        assert!(screen.contains("0.5"), "{screen}");
        assert!(!screen.contains("-0.100"), "{screen}");
        assert!(screen.contains("Ignition: 0"), "{screen}");
    }

    #[test]
    fn chart_cycles_metrics_with_m() {
        let mut app = App::new_for_tests(&Iocc::default());
        let view = View {
            id: "graph".into(),
            label: Some("Graph".into()),
            command: Vec::new(),
            kind: ViewKind::Chart,
            refresh_ms: None,
            stream: false,
            metric: Some("Current".into()),
            min: None,
            max: None,
            device: DeviceAccess::Shared,
        };
        app.plugins = vec![PluginEntry {
            name: "p".into(),
            path: PathBuf::new(),
            described: true,
            manifest: manifest::Manifest {
                protocol: 1,
                views: vec![view],
                ..Default::default()
            },
        }];
        app.plugins_loaded = true;
        let tag = view_tag("p", "graph");
        let metrics = vec![
            Metric {
                name: "Voltage".into(),
                value: 12.0,
                unit: Some("V".into()),
            },
            Metric {
                name: "Current".into(),
                value: 1.4,
                unit: Some("A".into()),
            },
            Metric {
                name: "Power".into(),
                value: 16.8,
                unit: Some("W".into()),
            },
        ];
        for metric in &metrics {
            let h = app
                .history
                .entry(format!("{tag}:{}", metric.name))
                .or_default();
            h.extend([1.0, 2.0, 3.0]);
        }
        app.views.insert(
            tag,
            ViewData {
                content: ViewContent::Metrics(metrics),
                updated: Instant::now(),
            },
        );
        app.tab = 2;
        app.zoom = true;

        let screen = render(&app);
        assert!(screen.contains("Current: 1.400 A"), "{screen}");
        assert!(screen.contains("m: next (2/3)"), "{screen}");

        app.on_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
        let screen = render(&app);
        assert!(screen.contains("Power: 16.800 W"), "{screen}");
        assert!(screen.contains("m: next (3/3)"), "{screen}");

        // Wraps around to the first metric
        app.on_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
        let screen = render(&app);
        assert!(screen.contains("Voltage: 12.000 V"), "{screen}");
        assert!(screen.contains("m: next (1/3)"), "{screen}");
    }

    #[test]
    fn an_action_refreshes_the_plugin_manifest() {
        let before = r#"{"protocol":1,"actions":[{"id":"cal","label":"Calibrate",
            "command":["calibrate","--max","{max}"],
            "args":[{"name":"max","type":"number","default":"5"}]}]}"#;
        let after = before.replace("\"default\":\"5\"", "\"default\":\"2\"");
        let mut app = App::new_for_tests(&Iocc::default());
        app.plugins = vec![PluginEntry {
            name: "p".into(),
            path: PathBuf::new(),
            described: true,
            manifest: manifest::Manifest::parse(before).unwrap(),
        }];
        app.plugins_loaded = true;

        // The TUI sends this request after a successful action; here the answer arrives directly
        app.on_event(Ev::Plugin {
            tag: "describe:p".into(),
            name: "p".into(),
            args: vec![manifest::MANIFEST_FLAG.into()],
            result: Ok(backend::PluginOutput {
                code: 0,
                stdout: after,
                stderr: String::new(),
            }),
        });

        assert_eq!(
            app.plugins[0].manifest.actions[0].args[0]
                .default
                .as_deref(),
            Some("2")
        );
    }

    #[cfg(unix)]
    #[test]
    fn demo_plugin_end_to_end() {
        let examples = concat!(env!("CARGO_MANIFEST_DIR"), "/examples");
        // SAFETY: no other test reads or writes PATH
        unsafe { std::env::set_var("PATH", format!("{examples}:/usr/bin:/bin")) };

        let mut app = App::new_for_tests(&Iocc::default());
        app.tab = 2;
        let wait = |app: &mut App, cond: &dyn Fn(&App) -> bool| {
            for _ in 0..100 {
                app.drain_events();
                app.tick();
                if cond(app) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            panic!("timed out\n{}", render(app));
        };

        wait(&mut app, &|a| a.plugins_loaded);
        app.plugin_sel = app.plugins.iter().position(|p| p.name == "demo").unwrap();
        let demo = app.selected_plugin().unwrap();
        assert!(demo.described);
        assert_eq!(demo.manifest.views.len(), 3);

        // views exist as soon as the snapshot commands finish; the stream needs
        // one more line to show Voltage, so wait for the rendered content too
        wait(&mut app, &|a| {
            a.views.len() == 3 && render(a).contains("Voltage")
        });
        let screen = render(&app);
        assert!(
            screen.contains("Voltage") && screen.contains("IOCC_TUI=1"),
            "{screen}"
        );

        // pinning keeps the live panel (and its stream) alive on other tabs
        let live = view_tag("demo", "live");
        app.toggle_pin();
        assert_eq!(app.pinned.len(), 1);
        app.set_tab(3);
        app.tick();
        let watches = render(&app);
        assert!(
            watches.contains("Watches") && watches.contains("Voltage"),
            "{watches}"
        );
        assert!(app.streams.contains(&live));

        // another panel of the same plugin can be pinned too
        app.set_tab(2);
        app.select_view(1);
        assert_eq!(app.view_sel, 1);
        app.toggle_pin();
        assert_eq!(app.pinned.len(), 2);
        assert!(app.pinned.iter().any(|p| p.view.id == "ports"));
        app.unpin_selected();
        assert_eq!(app.pinned.len(), 1);
        app.select_view(-1);

        // an exclusive action pauses the watch and it restarts afterwards
        app.continue_action(app.plugin_sel, 0, vec!["b".into(), "on".into()]);
        wait(&mut app, &|a| {
            a.action_out
                .as_ref()
                .is_some_and(|(ok, t)| *ok && t.contains("b -> on"))
        });
        wait(&mut app, &|a| a.streams.contains(&live));

        // a second plugin can be pinned at the same time (examples/iocc-wave)
        let wave = app
            .plugins
            .iter()
            .position(|p| p.name == "wave")
            .expect("wave demo plugin");
        app.select_plugin(wave);
        let signal = view_tag("wave", "live");
        wait(&mut app, &|a| a.streams.contains(&signal));
        app.toggle_pin();
        assert_eq!(app.pinned.len(), 2);
        app.set_tab(0);
        app.tick();
        let watches = render(&app);
        assert!(
            watches.contains("Live sensors") && watches.contains("Live signals"),
            "{watches}"
        );
        assert!(app.streams.contains(&live) && app.streams.contains(&signal));
        println!("{}", render(&app));
    }
}
