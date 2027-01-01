//! The session: one driven monitor, the ops an agent loop calls, and the takeover watch.
//!
//! Every coordinate in and out is in the driven monitor's logical space with its top-left at
//! 0,0 (the one display an agent like jev believes it has), or a window's with `origin: "window"`;
//! the server adds the window's and the monitor's origin before touching the compositor.
//!
//! The server never writes the owner's config: it reads binds and options (config.rs) and uses
//! only dispatchers that act on windows and the cursor.

use crate::a11y::{self, A11y};
use crate::close::Close;
use crate::config::Config;
use crate::cursor::RobotCursor;
use crate::drag::{Drag, Glide, Point, Stage};
use crate::format::Format;
use crate::hypr::{self, EventHub, Instance, Monitor};
use crate::keyboards::{self, Evdev, KeySource};
use crate::keymap;
use crate::launch::{self, Floating};
use crate::notify::{Lasts, Notifier};
use crate::overlay::{self, Overlay};
use crate::pointer::{Button, CLICK_SETTLE, Pointer, VirtualPointer, Wire};
use crate::theme::Theme;
use crate::screentext;
use crate::scroll::Scroll;
use crate::takeover::{Outcome, Takeover};
use crate::window::{Origin, Placement, address};
use crate::wl::Wl;
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const DEFAULT_TOLERANCE: f64 = 64.0;
pub const DEFAULT_RESUME_IDLE: u64 = 5;
const CURSOR_POLL: Duration = Duration::from_millis(100);
const LAUNCH_WAIT: Duration = Duration::from_secs(10);
const CLOSE_WAIT: Duration = Duration::from_secs(3);
/// Ops that put input on the seat: refused once the owner took over or pressed the panic file.
const INPUT_OPS: [&str; 14] = ["click", "down", "up", "drag", "move", "scroll", "key", "type", "focus", "bring", "close", "launch", "spawn", "action"];
const OPS_THAT_NEVER_WARP: [&str; 5] = ["move", "scroll", "down", "up", "drag"];
const OPS_AT_A_POINT: [&str; 6] = ["move", "click", "down", "up", "drag", "scroll"];

pub fn stop_file() -> PathBuf {
    hypr::runtime_dir().join("hyprhands-stop")
}

/// What a session shows the owner: the overlay and notifications by default (`serve --no-overlay`
/// / `--no-notify`), and a tint over every monitor of the seat only on request (`--tint`).
pub struct Options {
    pub tolerance: f64,
    pub resume_idle: Option<Duration>,
    pub overlay: bool,
    pub notify: bool,
    pub tint: bool,
    /// A built-in theme name, a theme file, or a name in the owner's themes directory.
    pub theme: String,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Driving,
    Paused,
    Stopped,
}

/// Tells the owner when hyprhands is driving, paused for them, or stopped, and why.
struct Feedback<W> {
    /// The driven monitor's overlay.
    overlay: Option<overlay::Remote>,
    /// The tints on the seat's other monitors.
    seat: Vec<overlay::Remote>,
    notifier: Notifier,
    monitor: String,
    phase: Mutex<Phase>,
    pointer: Arc<Pointer<W>>,
}

impl<W: Wire> Feedback<W> {
    fn mode(&self, mode: overlay::Mode, caption: Option<String>) {
        for o in &self.seat {
            o.mode(mode);
        }
        if let Some(o) = &self.overlay {
            o.mode(mode);
            if let Some(c) = caption {
                o.caption(c);
            }
        }
    }

    fn driving(&self) {
        self.notifier.show(
            &format!("hyprhands is driving {}", self.monitor),
            "Move the mouse, press a key, or switch monitors to pause it; `hyprhands stop` stops it.",
            Lasts::Session,
        );
    }

    fn sync(&self, takeover: &Mutex<Takeover>, cursor: Option<(f64, f64)>) {
        self.release_if_refused(takeover);
        let mut phase = self.phase.lock().unwrap();
        if *phase == Phase::Stopped {
            return;
        }
        if stop_file().exists() {
            *phase = Phase::Stopped;
            self.stop("the panic file exists");
            return;
        }
        let mut t = takeover.lock().unwrap();
        if *phase == Phase::Paused && t.try_resume(cursor, Instant::now()) {
            *phase = Phase::Driving;
            self.mode(overlay::Mode::Driving, Some("resumed: you went idle".into()));
            self.driving();
            return;
        }
        let Some(reason) = t.reason() else { return };
        if *phase != Phase::Driving {
            return;
        }
        match t.idle() {
            Some(idle) => {
                *phase = Phase::Paused;
                let after = idle.as_secs();
                self.mode(overlay::Mode::Stopped, Some(format!("paused: {reason}")));
                self.notifier.show(
                    &format!("hyprhands paused on {}", self.monitor),
                    &format!("{reason}. Idle {after} s to hand it back."),
                    Lasts::Session,
                );
            }
            None => {
                *phase = Phase::Stopped;
                self.stop(reason);
            }
        }
    }

    fn release_if_refused(&self, takeover: &Mutex<Takeover>) {
        let t = takeover.lock().unwrap();
        if refusal(&t).is_some() {
            self.pointer.release_all();
        }
    }

    fn stop(&self, reason: &str) {
        self.mode(overlay::Mode::Stopped, Some(format!("stopped: {reason}")));
        self.notifier.show(&format!("hyprhands stopped on {}", self.monitor), reason, Lasts::For(10_000));
    }
}

pub struct Server {
    hypr: Instance,
    wl: Wl,
    pointer: Arc<Pointer<VirtualPointer>>,
    hub: EventHub,
    monitor: Monitor,
    config: Config,
    takeover: Arc<Mutex<Takeover>>,
    /// Connected at start when the bus is up, and again on a tree request after a failure.
    a11y: Option<A11y>,
    /// The window the agent launched, focused or brought, while it stays on the driven workspace:
    /// what it chose to work in, whether its own window or one of the owner's. Without one, the
    /// agent's window is the driven workspace's most recently focused one.
    claimed: Option<String>,
    overlay: Option<Overlay>,
    /// Tints on the other monitors of the seat; dropped with the session.
    _seat: Vec<Overlay>,
    /// Dropped last-but-one: puts the owner's cursor back.
    _cursor: Option<RobotCursor>,
    feedback: Arc<Feedback<VirtualPointer>>,
    keyboards: Arc<AtomicUsize>,
}

impl Server {
    pub fn start(monitor: Option<&str>, opts: &Options) -> Result<Self> {
        let hypr = Instance::discover()?;
        let wl = Wl::connect()?;
        let pointer = Arc::new(Pointer::new(wl.virtual_pointer()));
        let hub = EventHub::start(&hypr)?;
        let monitors = hypr::monitors(&hypr)?;
        let monitor = match monitor {
            Some(name) => monitors.iter().find(|m| m.name == name),
            None => monitors.iter().find(|m| m.focused).or(monitors.first()),
        }
        .cloned()
        .ok_or_else(|| anyhow!("no monitor {monitor:?}; have {:?}", monitors.iter().map(|m| &m.name).collect::<Vec<_>>()))?;
        let config = Config::load(&hypr)?;
        let _ = std::fs::remove_file(stop_file()); // a press from an earlier session does not stop this one
        let mut t = Takeover::new(opts.tolerance, opts.resume_idle);
        t.baseline(hypr.cursor()?);
        let takeover = Arc::new(Mutex::new(t));
        // Feedback is best effort: a session without an overlay or notifications still works.
        // Hyprland has one seat: the owner's pointer and keyboard are the agent's on every monitor,
        // so every monitor is tinted. (A compositor with a seat per agent would tint only the
        // driven monitor.)
        let theme = Theme::load(&opts.theme, config.theme_accent()).unwrap_or_else(|e| {
            eprintln!("hyprhands: {e:#}; using the construction theme");
            Theme::construction()
        });
        let overlay = opts.overlay.then(|| Overlay::start(&monitor, overlay::Role::Driven, theme.clone(), opts.tint).ok()).flatten();
        let seat: Vec<Overlay> = if opts.overlay && opts.tint {
            hypr::monitors(&hypr)?
                .iter()
                .filter(|m| m.name != monitor.name)
                .filter_map(|m| Overlay::start(m, overlay::Role::Seat, theme.clone(), true).ok())
                .collect()
        } else {
            vec![]
        };
        let cursor = opts.overlay.then(|| RobotCursor::install(&hypr).ok()).flatten();
        let all: Vec<overlay::Remote> = overlay.iter().chain(&seat).map(Overlay::remote).collect();
        let notifier = Notifier::connect(opts.notify);
        restore_on_signal(pointer.clone(), all, notifier.clone(), cursor.as_ref().map(RobotCursor::restorer));
        let feedback = Arc::new(Feedback {
            overlay: overlay.as_ref().map(Overlay::remote),
            seat: seat.iter().map(Overlay::remote).collect(),
            notifier,
            monitor: monitor.name.clone(),
            phase: Mutex::new(Phase::Driving),
            pointer: pointer.clone(),
        });
        feedback.driving();
        let server = Self {
            hypr,
            wl,
            pointer,
            hub,
            monitor,
            config,
            takeover,
            a11y: A11y::connect().ok(),
            claimed: None,
            overlay,
            _seat: seat,
            _cursor: cursor,
            feedback,
            keyboards: Arc::new(AtomicUsize::new(0)),
        };
        server.watch();
        Ok(server)
    }

    /// Three watchers feed the takeover state between requests: the keyboards, read from evdev, the
    /// cursor, polled over the request socket, and the focused monitor, from the event stream.
    fn watch(&self) {
        let (seat, fb, readable) = (
            self.takeover.clone(),
            self.feedback.clone(),
            self.keyboards.clone(),
        );
        let mut source = Evdev::open();
        readable.store(source.readable(), Ordering::Relaxed);
        std::thread::spawn(move || {
            loop {
                keyboards::pump(&mut source, &seat, CURSOR_POLL);
                readable.store(source.readable(), Ordering::Relaxed);
                fb.sync(&seat, None);
            }
        });
        let (hypr, seat, fb) = (self.hypr.clone(), self.takeover.clone(), self.feedback.clone());
        std::thread::spawn(move || loop {
            let asked = Instant::now();
            let cursor = hypr.cursor().ok();
            if let Some(pos) = cursor {
                seat.lock().unwrap().cursor_seen(pos, asked);
            }
            fb.sync(&seat, cursor);
            std::thread::sleep(CURSOR_POLL);
        });
        let (events, seat, driven, fb) = (self.hub.subscribe(), self.takeover.clone(), self.monitor.name.clone(), self.feedback.clone());
        std::thread::spawn(move || {
            for (name, data) in events {
                if name == "focusedmon" {
                    let focused = data.split(',').next().unwrap_or_default();
                    seat.lock().unwrap().focused_monitor(focused, &driven, Instant::now());
                    fb.sync(&seat, None);
                }
            }
        });
    }

    fn to_global(&self, x: f64, y: f64) -> (i64, i64) {
        ((self.monitor.x + x).round() as i64, (self.monitor.y + y).round() as i64)
    }

    fn to_local(&self, (x, y): (f64, f64)) -> (f64, f64) {
        (x - self.monitor.x, y - self.monitor.y)
    }

    fn refused(&self) -> Option<String> {
        if self.pointer.is_closed() {
            return Some("the session is ending".into());
        }
        refusal(&self.takeover.lock().unwrap())
    }

    fn ensure_driving(&self) -> Result<()> {
        let Some(reason) = self.refused() else { return Ok(()) };
        self.pointer.release_all();
        bail!("refused: {reason}")
    }

    fn paused(&self) -> bool {
        let t = self.takeover.lock().unwrap();
        t.reason().is_some() && t.resumable() && !stop_file().exists()
    }

    fn window(&self) -> Result<Option<Value>> {
        if let Some(addr) = &self.claimed {
            let ws = hypr::monitors(&self.hypr)?.into_iter().find(|m| m.name == self.monitor.name).map(|m| m.workspace);
            let clients = self.hypr.query("clients")?;
            if clients.as_array().into_iter().flatten().any(|c| c["address"] == addr.as_str() && c["workspace"]["id"].as_i64() == ws) {
                return self.client(addr);
            }
        }
        agent_window(&self.hypr, &self.monitor)
    }

    /// Any window by address, wherever it is, shaped like `window()`'s.
    fn client(&self, address: &str) -> Result<Option<Value>> {
        let clients = self.hypr.query("clients")?;
        Ok(clients.as_array().into_iter().flatten().find(|c| c["address"] == address).map(|c| {
            let (x, y) = self.to_local((c["at"][0].as_f64().unwrap_or(0.0), c["at"][1].as_f64().unwrap_or(0.0)));
            json!({
                "address": c["address"], "class": c["class"], "title": c["title"], "pid": c["pid"],
                "frame": [x, y, c["size"][0], c["size"][1]],
            })
        }))
    }

    fn place(&mut self, address: &str) -> Result<Placement> {
        self.monitor = hypr::monitors(&self.hypr)?.into_iter().find(|m| m.name == self.monitor.name).ok_or_else(|| anyhow!("monitor {} is gone", self.monitor.name))?;
        Placement::find(&self.hypr.query("clients")?, &self.monitor, address)
    }

    fn with_points_on_the_monitor<'r>(&mut self, op: &str, req: &'r Value) -> Result<Cow<'r, Value>> {
        if !OPS_AT_A_POINT.contains(&op) {
            return Ok(Cow::Borrowed(req));
        }
        let placement = match Origin::parse(req)? {
            Origin::Monitor => return Ok(Cow::Borrowed(req)),
            Origin::Window { address: Some(address) } => self.place(address)?,
            Origin::Window { address: None } => {
                let win = self.window()?.ok_or_else(|| anyhow!("no agent window to point in"))?;
                self.place(win["address"].as_str().unwrap_or_default())?
            }
        };
        placement.to_monitor(req).map(Cow::Owned)
    }

    pub fn handle(&mut self, req: &Value) -> Result<(Value, Option<Vec<u8>>)> {
        let op = req["op"].as_str().ok_or_else(|| anyhow!("request without an op"))?;
        if INPUT_OPS.contains(&op) {
            self.ensure_driving()?;
            let found_at = self.pointer.is_holding().then(|| self.hypr.cursor().ok()).flatten();
            self.takeover.lock().unwrap().begin(found_at, Instant::now());
            let result = self.ensure_driving().and_then(|()| {
                let req = self.with_points_on_the_monitor(op, req)?;
                if let Some(o) = &self.feedback.overlay {
                    o.caption(req["caption"].as_str().map_or_else(|| describe(op, &req), str::to_owned));
                }
                self.input(op, &req)
            });
            let outcome = Outcome { cursor: self.hypr.cursor().ok(), held: self.pointer.is_holding(), may_warp: !OPS_THAT_NEVER_WARP.contains(&op) };
            self.takeover.lock().unwrap().end(outcome, Instant::now());
            return result.map(|v| (v, None));
        }
        match op {
            "hello" => Ok((
                json!({"monitor": self.monitor, "outputs": self.wl.output_names(), "instance": self.hypr.signature(), "a11y": self.a11y.is_some(), "keyboards": self.keyboards.load(Ordering::Relaxed)}),
                None,
            )),
            "state" => Ok((
                json!({
                    "window": self.window()?,
                    "cursor": self.hypr.cursor().map(|c| self.to_local(c)).ok(),
                    "takeover": self.refused(),
                    "paused": self.paused(),
                }),
                None,
            )),
            "screenshot" => self.screenshot(req),
            "tree" => self.tree(req),
            "config" => Ok((serde_json::to_value(&self.config)?, None)),
            "find_window" => {
                let class = req["class"].as_str().unwrap_or_default();
                let clients = self.hypr.query("clients")?;
                let found = clients.as_array().into_iter().flatten().find(|c| c["class"] == class);
                Ok((json!({"address": found.map(|c| c["address"].clone()), "workspace": found.map(|c| c["workspace"]["id"].clone())}), None))
            }
            other => bail!("unknown op {other:?}"),
        }
    }

    fn screenshot(&mut self, req: &Value) -> Result<(Value, Option<Vec<u8>>)> {
        let format = Format::parse(req)?;
        let window = match address(req)? {
            Some(_) if !req["region"].is_null() => bail!("a screenshot takes an \"address\" or a \"region\", not both"),
            Some(address) => Some((address, self.place(address)?)),
            None => None,
        };
        let region = req.get("region").and_then(Value::as_array).map(|r| {
            let n = |i: usize| r.get(i).and_then(Value::as_f64).unwrap_or(0.0).round() as i32;
            (n(0), n(1), n(2), n(3))
        });
        let region = window.map_or(region, |(_, placement)| Some(placement.visible.px()));
        let started = Instant::now();
        let name = self.monitor.name.clone();
        let logical_w = region.map_or(self.monitor.width, |r| f64::from(r.2));
        // The overlay is drawn on the monitor, so it would be in the capture: hide it until the
        // compositor has drawn it hidden (a frame, ~12 ms), capture, and put it back.
        let hid = self.overlay.as_ref().is_some_and(|o| o.set_visible(false, Duration::from_millis(100)));
        let frame = self.wl.capture(&name, region);
        if hid && let Some(o) = &self.overlay {
            o.show();
        }
        let frame = frame?;
        let captured = started.elapsed();
        let (w, h) = (frame.width, frame.height);
        let image = frame.encode(format)?;
        let mut reply = json!({
            "format": format.name(), "width": w, "height": h, "scale": f64::from(w) / logical_w,
            "ms": {"capture": captured.as_secs_f64() * 1e3, "encode": (started.elapsed() - captured).as_secs_f64() * 1e3},
        });
        if let Some((address, placement)) = window {
            reply["address"] = address.into();
            reply["frame"] = json!(placement.frame);
            reply["region"] = json!(placement.visible);
        }
        Ok((reply, Some(image)))
    }

    /// The agent window's (or `address`'s) accessibility tree as OSWorld XML, and with `"text": true`
    /// its screen text as lines in capture pixels (null when the tree is too thin or capped to stand
    /// in for OCR).
    fn tree(&mut self, req: &Value) -> Result<(Value, Option<Vec<u8>>)> {
        let started = Instant::now();
        let win = match req["address"].as_str() {
            Some(addr) => self.client(addr)?,
            None => self.window()?,
        };
        let empty = |window: Value, a11y: bool| {
            let ms = started.elapsed().as_secs_f64() * 1e3;
            json!({"xml": a11y::Tree::default_xml(), "nodes": 0, "capped": false, "no_app": false, "window": window,
                   "lines": null, "a11y": a11y, "ms": {"walk": 0.0, "total": ms}})
        };
        let Some(win) = win else {
            return Ok((empty(Value::Null, self.a11y.is_some()), None));
        };
        if self.a11y.is_none() {
            // No bus: an empty tree, and the client reads pixels, as doctor says.
            match A11y::connect() {
                Ok(a) => self.a11y = Some(a),
                Err(_) => return Ok((empty(win["address"].clone(), false), None)),
            }
        }
        let tree = match self.a11y.as_ref().map(|a| a.tree(&target(&win, &self.monitor))) {
            Some(Ok(t)) => t,
            Some(Err(e)) => {
                self.a11y = None;
                return Err(e);
            }
            None => unreachable!(),
        };
        let walked = started.elapsed();
        let lines = (req["text"].as_bool().unwrap_or(false) && !tree.capped)
            .then(|| screentext::read(&tree, self.monitor.scale, self.monitor.width, self.monitor.height))
            .and_then(screentext::ScreenText::instead_of_ocr);
        Ok((
            json!({
                "xml": tree.xml(), "nodes": tree.count, "capped": tree.capped, "no_app": tree.no_app,
                "window": win["address"], "lines": lines, "a11y": true,
                "ms": {"walk": walked.as_secs_f64() * 1e3, "total": started.elapsed().as_secs_f64() * 1e3},
            }),
            None,
        ))
    }

    fn arg_f64(req: &Value, name: &str) -> Result<f64> {
        req[name].as_f64().ok_or_else(|| anyhow!("missing number {name:?}"))
    }

    /// Warp the pointer to a point on the driven monitor, drawing the jump for the owner.
    fn move_to(&self, x: f64, y: f64) -> Result<()> {
        if let (Some(o), Ok(from)) = (&self.feedback.overlay, self.hypr.cursor()) {
            o.jump(self.to_local(from), (x, y));
        }
        let (gx, gy) = self.to_global(x, y);
        self.hypr.move_cursor(gx, gy)
    }

    fn approach(&self, at: Option<Point>) -> Result<()> {
        if let Some((x, y)) = at {
            self.move_to(x, y)?;
            std::thread::sleep(CLICK_SETTLE);
            self.ensure_driving()?;
        }
        Ok(())
    }

    fn stage(&self) -> Result<PointerStage<'_>> {
        Ok(PointerStage { server: self, cursor: self.hypr.cursor()?, started: Instant::now() })
    }

    fn glide_to(&self, to: Point, glide: &Glide) -> Result<()> {
        let mut stage = self.stage()?;
        let from = self.to_local(stage.cursor);
        if let Some(o) = &self.feedback.overlay {
            o.jump(from, to);
        }
        glide.travel(from, to, &mut stage)
    }

    fn drag(&self, drag: &Drag) -> Result<()> {
        self.pointer.ensure_free(drag.button)?;
        let mut stage = self.stage()?;
        if let Some(o) = &self.feedback.overlay {
            o.jump(drag.from, drag.to);
        }
        drag.run(&self.pointer, &mut stage)
    }

    fn focus_agent_window(&self) -> Result<()> {
        if let Some(w) = self.window()?
            && let Some(addr) = w["address"].as_str()
        {
            self.focus(addr)?;
        }
        Ok(())
    }

    /// Focus a window unless it already has focus (a redundant focus still warps the cursor), and
    /// tell the takeover watch where the owner's config will warp the cursor, if it does.
    fn focus(&self, addr: &str) -> Result<()> {
        if self.hypr.query("activewindow").is_ok_and(|w| w["address"] == addr) {
            return Ok(());
        }
        self.hypr.focus_window(addr)?;
        if self.config.warps_on_focus() {
            let clients = self.hypr.query("clients")?;
            if let Some(c) = clients.as_array().into_iter().flatten().find(|c| c["address"] == addr) {
                let n = |v: &Value| v.as_f64().unwrap_or(0.0);
                let centre = ((n(&c["at"][0]) + n(&c["size"][0]) / 2.0).floor(), (n(&c["at"][1]) + n(&c["size"][1]) / 2.0).floor());
                self.takeover.lock().unwrap().expect(centre);
            }
        }
        Ok(())
    }

    fn input(&mut self, op: &str, req: &Value) -> Result<Value> {
        match op {
            "move" => {
                let (x, y) = (Self::arg_f64(req, "x")?, Self::arg_f64(req, "y")?);
                match Glide::requested(req)? {
                    Some(glide) => self.glide_to((x, y), &glide)?,
                    None => self.move_to(x, y)?,
                }
            }
            "click" => {
                let button = Button::parse(req)?;
                let (x, y) = (Self::arg_f64(req, "x")?, Self::arg_f64(req, "y")?);
                self.pointer.ensure_free(button)?;
                self.approach(Some((x, y)))?;
                self.pointer.click(button)?;
                if let Some(o) = &self.feedback.overlay {
                    o.click(x, y);
                }
            }
            "down" => {
                let (button, at) = (Button::parse(req)?, optional_point(req)?);
                self.pointer.ensure_free(button)?;
                self.approach(at)?;
                self.pointer.press(button)?;
                self.ensure_driving()?;
                if let (Some(o), Ok(cursor)) = (&self.feedback.overlay, self.hypr.cursor()) {
                    let (x, y) = self.to_local(cursor);
                    o.click(x, y);
                }
            }
            "up" => {
                let (button, at) = (Button::parse(req)?, optional_point(req)?);
                self.pointer.ensure_held(button)?;
                self.approach(at)?;
                self.pointer.release(button)?;
            }
            "drag" => self.drag(&Drag::parse(req)?)?,
            "scroll" => {
                let scroll = Scroll::parse(req)?;
                if let (Some(x), Some(y)) = (req["x"].as_f64(), req["y"].as_f64()) {
                    self.move_to(x, y)?;
                }
                match scroll {
                    Scroll::Once { axis, distance } => self.pointer.scroll(axis, distance)?,
                    Scroll::Flick(flick) => flick.run(&self.pointer, &mut self.stage()?)?,
                }
                self.wl.roundtrip()?;
            }
            "key" => {
                let combo = keymap::parse_combo(req["combo"].as_str().unwrap_or_default())?;
                if let Some(bind) = self.config.swallowed_by(&combo)
                    && !req["allow_bind"].as_bool().unwrap_or(false)
                {
                    bail!(
                        "{} is the owner's compositor bind ({}{}); it would not reach the app. Pass allow_bind to trigger it.",
                        bind.label(),
                        bind.dispatcher,
                        if bind.description.is_empty() { String::new() } else { format!(": {}", bind.description) }
                    );
                }
                self.focus_agent_window()?;
                self.wl.combo(&combo)?;
            }
            "type" => {
                self.focus_agent_window()?;
                self.wl.type_text(req["text"].as_str().unwrap_or_default())?;
            }
            "focus" => {
                let addr = req["address"].as_str().unwrap_or_default();
                self.focus(addr)?;
                self.claimed = Some(addr.to_owned());
            }
            "bring" => {
                let addr = req["address"].as_str().unwrap_or_default();
                let ws = hypr::monitors(&self.hypr)?.into_iter().find(|m| m.name == self.monitor.name).map(|m| m.workspace);
                let clients = self.hypr.query("clients")?;
                let at = clients.as_array().into_iter().flatten().find(|c| c["address"] == addr).and_then(|c| c["workspace"]["id"].as_i64());
                if let (Some(ws), Some(at)) = (ws, at)
                    && ws != at
                {
                    self.hypr.move_window_silent(addr, ws)?;
                }
                self.focus(addr)?;
                self.claimed = Some(addr.to_owned());
            }
            "close" => return self.close(Close::parse(req)?),
            "launch" => return self.launch(req),
            "action" => {
                let reference = req["ref"].as_str().ok_or_else(|| anyhow!("missing ref"))?;
                let name = req["name"].as_str().ok_or_else(|| anyhow!("missing action name"))?;
                let win = self.window()?.ok_or_else(|| anyhow!("no agent window to act in"))?;
                let pid = win["pid"].as_u64().and_then(|p| u32::try_from(p).ok()).ok_or_else(|| anyhow!("the agent window has no pid"))?;
                let a11y = match self.a11y.take() {
                    Some(a) => a,
                    None => A11y::connect()?,
                };
                let accepted = a11y.claim(reference, pid).and_then(|label| {
                    if let (Some(o), None) = (&self.feedback.overlay, req["caption"].as_str()) {
                        o.caption(action_caption(name, &label, win["class"].as_str().unwrap_or_default()));
                    }
                    a11y.act(reference, name)
                });
                if !accepted.as_ref().is_err_and(a11y::lost_bus) {
                    self.a11y = Some(a11y);
                }
                return Ok(json!({"accepted": accepted?}));
            }
            "spawn" => {
                let argv = argv(req)?;
                use std::os::unix::process::CommandExt;
                std::process::Command::new(&argv[0])
                    .args(&argv[1..])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .process_group(0)
                    .spawn()?;
            }
            _ => unreachable!(),
        }
        Ok(json!({}))
    }

    /// Start an app on the driven monitor's workspace and wait for its window to open.
    fn launch(&mut self, req: &Value) -> Result<Value> {
        let argv = argv(req)?;
        let monitor = hypr::monitors(&self.hypr)?.into_iter().find(|m| m.name == self.monitor.name);
        let ws = monitor.as_ref().map_or(1, |m| m.workspace);
        let floating = Floating::parse(req, monitor.as_ref().unwrap_or(&self.monitor))?;
        if floating.is_some() {
            self.monitor = monitor.ok_or_else(|| anyhow!("monitor {} is gone", self.monitor.name))?;
        }
        let events = self.hub.subscribe();
        let cmd = argv.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ");
        self.hypr.exec_on_workspace(&cmd, ws, floating.as_ref())?;
        let opened = hypr::wait_for(&events, LAUNCH_WAIT, |name, data| (name == "openwindow").then(|| format!("0x{}", data.split(',').next().unwrap_or_default())));
        let Some(address) = opened else {
            return Ok(json!({"address": null, "note": "launched, but no window opened in time (a single-instance app may have reused one)"}));
        };
        self.claimed = Some(address.clone());
        let read = || self.client(&address).ok().flatten();
        let window = if floating.is_some() { launch::with_settled_frame(read, std::thread::sleep) } else { read() };
        Ok(launch::reply(&address, window.as_ref(), floating.as_ref()))
    }

    fn close(&mut self, close: Close) -> Result<Value> {
        close.check(&self.hypr.query("clients")?)?;
        let events = self.hub.subscribe();
        if close.force {
            self.hypr.kill_window(close.address)?;
        } else {
            self.hypr.close_window(close.address)?;
        }
        hypr::wait_for(&events, CLOSE_WAIT, |name, data| (name == "closewindow" && Some(data) == close.address.strip_prefix("0x")).then_some(()));
        if !close.is_done(&self.hypr.query("clients")?) {
            return Ok(close.still_open());
        }
        if self.claimed.as_deref() == Some(close.address) {
            self.claimed = None;
        }
        Ok(json!({"closed": true}))
    }
}

struct PointerStage<'a> {
    server: &'a Server,
    cursor: Point,
    started: Instant,
}

impl Stage for PointerStage<'_> {
    fn place(&mut self, (x, y): Point) -> Result<()> {
        let (gx, gy) = self.server.to_global(x, y);
        self.server.hypr.move_cursor(gx, gy)?;
        self.cursor = self.server.hypr.cursor()?;
        Ok(())
    }

    fn check(&mut self) -> Result<()> {
        let left_at = std::mem::replace(&mut self.cursor, self.server.hypr.cursor()?);
        self.server.takeover.lock().unwrap().hand_moved(left_at, self.cursor, Instant::now());
        self.server.ensure_driving()
    }

    fn ripple(&mut self, (x, y): Point) {
        if let Some(o) = &self.server.feedback.overlay {
            o.click(x, y);
        }
    }

    fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    fn sleep(&mut self, time: Duration) {
        std::thread::sleep(time);
    }
}

fn optional_point(req: &Value) -> Result<Option<Point>> {
    if req["x"].is_null() && req["y"].is_null() {
        return Ok(None);
    }
    Ok(Some((Server::arg_f64(req, "x")?, Server::arg_f64(req, "y")?)))
}

fn refusal(takeover: &Takeover) -> Option<String> {
    if stop_file().exists() {
        return Some("stopped: the panic file exists".into());
    }
    let reason = takeover.reason()?;
    Some(match takeover.idle() {
        Some(idle) => format!("paused: {reason}; it resumes after {} s without your input", idle.as_secs()),
        None => reason.to_owned(),
    })
}

/// The agent's window: the most recently focused one on the driven monitor's current workspace,
/// not Hyprland's active window, which follows the owner around the other monitors. Its frame is in
/// the monitor's logical space.
pub fn agent_window(hypr: &Instance, monitor: &Monitor) -> Result<Option<Value>> {
    let ws = hypr::monitors(hypr)?.into_iter().find(|m| m.name == monitor.name).map(|m| m.workspace);
    let clients = hypr.query("clients")?;
    let here = clients
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["workspace"]["id"].as_i64() == ws && c["mapped"].as_bool().unwrap_or(true) && !c["hidden"].as_bool().unwrap_or(false))
        .min_by_key(|c| c["focusHistoryID"].as_i64().unwrap_or(i64::MAX));
    Ok(here.map(|c| {
        let (x, y) = (c["at"][0].as_f64().unwrap_or(0.0) - monitor.x, c["at"][1].as_f64().unwrap_or(0.0) - monitor.y);
        json!({
            "address": c["address"], "class": c["class"], "title": c["title"], "pid": c["pid"],
            "frame": [x, y, c["size"][0], c["size"][1]],
        })
    }))
}

/// What a tree walk needs to find a window's app and place its frames.
pub fn target<'a>(win: &'a Value, monitor: &Monitor) -> a11y::Target<'a> {
    let f = |i: usize| win["frame"][i].as_f64().unwrap_or(0.0);
    a11y::Target {
        pid: win["pid"].as_u64().unwrap_or(0) as u32,
        title: win["title"].as_str().unwrap_or_default(),
        class: win["class"].as_str().unwrap_or_default(),
        origin: (f(0), f(1)),
        width: f(2),
        scale: monitor.scale,
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.pointer.close();
        if *self.feedback.phase.lock().unwrap() != Phase::Stopped {
            self.feedback.notifier.show(&format!("hyprhands is done with {}", self.monitor.name), "The session ended.", Lasts::For(3000));
        }
    }
}

/// What the caption says an input op is doing, when the client gave none: the op and its
/// arguments, short. Typed text is shown (the owner is watching it land anyway), cut to a line.
fn describe(op: &str, req: &Value) -> String {
    let px = |v: &Value| v.as_f64().map_or_else(|| "?".into(), |v| format!("{v:.0}"));
    let num = |k: &str| px(&req[k]);
    let button = req["button"].as_str().filter(|b| *b != "left").map_or(String::new(), |b| format!(" ({b})"));
    let stays_put = req["x"].is_null() && req["y"].is_null();
    match op {
        "click" => format!("click {}, {}{button}", num("x"), num("y")),
        "down" if stays_put => format!("hold the button{button}"),
        "down" => format!("hold {}, {}{button}", num("x"), num("y")),
        "up" if stays_put => format!("release the button{button}"),
        "up" => format!("release at {}, {}{button}", num("x"), num("y")),
        "drag" => format!("drag {}, {} to {}, {}{button}", px(&req["from"][0]), px(&req["from"][1]), px(&req["to"][0]), px(&req["to"][1])),
        "move" => format!("move to {}, {}", num("x"), num("y")),
        "scroll" => Scroll::parse(req).map_or_else(|_| "scroll".into(), |scroll| scroll.caption()),
        "key" => format!("key {}", req["combo"].as_str().unwrap_or_default()),
        "type" => {
            let text: String = crate::redact::redact(req["text"].as_str().unwrap_or_default()).chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
            format!("type \u{201c}{text}\u{201d}")
        }
        "close" if req["force"] == true => format!("force window {} to close", req["address"].as_str().unwrap_or_default()),
        "focus" | "bring" | "close" => format!("{op} window {}", req["address"].as_str().unwrap_or_default()),
        "launch" | "spawn" => format!("{op} {}", req["argv"][0].as_str().unwrap_or_default()),
        "action" => format!("{} an element", req["name"].as_str().unwrap_or("act on")),
        other => other.to_owned(),
    }
}

fn action_caption(action: &str, label: &str, class: &str) -> String {
    let label = crate::redact::redact(label);
    match (label.trim(), class) {
        ("", "") => format!("{action} an element"),
        ("", class) => format!("{action} in {class}"),
        (label, _) => format!("{action} \u{2018}{label}\u{2019}"),
    }
}

/// SIGTERM, SIGINT or SIGHUP end the process without running `Drop`, so a signal thread takes the
/// overlay and the session's notice down at once and then puts the owner's cursor back (which takes
/// about a second). (A closed stdin, the usual end, runs `Drop` normally.)
fn restore_on_signal(pointer: Arc<Pointer<VirtualPointer>>, overlays: Vec<overlay::Remote>, notifier: Notifier, restore: Option<impl Fn() + Send + 'static>) {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    let Ok(mut signals) = signal_hook::iterator::Signals::new([SIGTERM, SIGINT, SIGHUP]) else { return };
    std::thread::spawn(move || {
        if let Some(sig) = signals.forever().next() {
            pointer.close();
            for o in &overlays {
                o.quit();
            }
            notifier.close();
            if let Some(restore) = &restore {
                restore();
            }
            std::process::exit(128 + sig);
        }
    });
}

fn argv(req: &Value) -> Result<Vec<String>> {
    let argv: Vec<String> = req["argv"].as_array().into_iter().flatten().filter_map(|a| a.as_str().map(expand_env)).collect();
    if argv.is_empty() {
        bail!("missing argv");
    }
    Ok(argv)
}

/// `$HOME` and `${VAR}` in arguments, so a client can name paths on this machine.
fn expand_env(arg: &str) -> String {
    let mut out = String::new();
    let mut rest = arg;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        rest = &rest[i + 1..];
        let (name, after) = if let Some(stripped) = rest.strip_prefix('{') {
            stripped.split_once('}').unwrap_or((stripped, ""))
        } else {
            let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(rest.len());
            (&rest[..end], &rest[end..])
        };
        out.push_str(&std::env::var(name).unwrap_or_default());
        rest = after;
    }
    out.push_str(rest);
    out
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:,@%+".contains(c)) {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pointer::fake::{Event, FakeWire};

    #[test]
    fn env_and_quoting_for_launch_commands() {
        // SAFETY: tests in this module do not read this variable concurrently.
        unsafe { std::env::set_var("HH_TEST", "/home/x") };
        assert_eq!(expand_env("--user-data-dir=$HH_TEST/.cache/b"), "--user-data-dir=/home/x/.cache/b");
        assert_eq!(expand_env("${HH_TEST}x"), "/home/xx");
        assert_eq!(shell_quote("--flag=a,b"), "--flag=a,b");
        assert_eq!(shell_quote("it's here"), r"'it'\''s here'");
    }

    #[test]
    fn captions_say_what_each_input_does() {
        use serde_json::json;
        assert_eq!(describe("click", &json!({"x": 438.4, "y": 253.5})), "click 438, 254");
        assert_eq!(describe("click", &json!({"x": 1, "y": 2, "button": "right"})), "click 1, 2 (right)");
        assert_eq!(describe("scroll", &json!({"notches": -3})), "scroll up 3");
        assert_eq!(describe("type", &json!({"text": "hi\nthere"})), "type \u{201c}hi there\u{201d}");
        assert_eq!(describe("launch", &json!({"argv": ["chromium", "--x"]})), "launch chromium");
        assert_eq!(describe("type", &json!({"text": "ghp_aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3z5A"})), "type \u{201c}[redacted]\u{201d}");
        assert_eq!(describe("action", &json!({"ref": ":1.2/a", "name": "press"})), "press an element");
    }

    #[test]
    fn a_scroll_caption_says_what_was_asked_or_only_scroll() {
        assert_eq!(describe("scroll", &json!({"notches": 0})), "scroll down 0");
        assert_eq!(describe("scroll", &json!({"pixels": -1200, "axis": "horizontal", "flick": true})), "flick left 1200 px");
        assert_eq!(describe("scroll", &json!({"pixels": 40, "notches": 1})), "scroll");
    }

    #[test]
    fn a_hold_and_its_release_say_where_and_with_which_button() {
        assert_eq!(describe("down", &json!({"x": 10, "y": 20})), "hold 10, 20");
        assert_eq!(describe("down", &json!({"x": 10, "y": 20, "button": "right"})), "hold 10, 20 (right)");
        assert_eq!(describe("down", &json!({})), "hold the button");
        assert_eq!(describe("up", &json!({"x": 10, "y": 20, "button": "left"})), "release at 10, 20");
        assert_eq!(describe("up", &json!({"button": "middle"})), "release the button (middle)");
    }

    #[test]
    fn a_close_caption_names_the_window_and_says_when_it_is_forced() {
        assert_eq!(describe("close", &json!({"address": "0xa"})), "close window 0xa");
        assert_eq!(describe("close", &json!({"address": "0xa", "force": false})), "close window 0xa");
        assert_eq!(describe("close", &json!({"address": "0xa", "force": true})), "force window 0xa to close");
    }

    #[test]
    fn closing_a_window_is_input_the_owner_can_stop_and_may_warp_the_cursor() {
        assert!(INPUT_OPS.contains(&"close"));
        assert!(!OPS_THAT_NEVER_WARP.contains(&"close"));
    }

    #[test]
    fn a_drag_caption_names_both_ends() {
        assert_eq!(describe("drag", &json!({"from": [10, 20], "to": [30.4, 40]})), "drag 10, 20 to 30, 40");
        assert_eq!(describe("drag", &json!({"from": [10, 20], "to": [30, 40], "button": "right"})), "drag 10, 20 to 30, 40 (right)");
        assert_eq!(describe("drag", &json!({"from": [10, 20]})), "drag 10, 20 to ?, ?");
    }

    #[test]
    fn a_hold_takes_both_coordinates_or_none() {
        assert_eq!(optional_point(&json!({})).unwrap(), None);
        assert_eq!(optional_point(&json!({"x": 10, "y": 20.5})).unwrap(), Some((10.0, 20.5)));
        for wrong in [json!({"x": 10}), json!({"y": 20}), json!({"x": "10", "y": 20}), json!({"x": 10, "y": [20]})] {
            assert!(optional_point(&wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn holding_a_button_is_input_the_owner_can_stop() {
        assert!(INPUT_OPS.contains(&"down"));
        assert!(INPUT_OPS.contains(&"up"));
        assert!(INPUT_OPS.contains(&"drag"));
    }

    #[test]
    fn an_action_caption_names_the_element_or_its_app() {
        assert_eq!(action_caption("press", "New Tab", "chromium"), "press \u{2018}New Tab\u{2019}");
        assert_eq!(action_caption("press", " ", "chromium"), "press in chromium");
        assert_eq!(action_caption("click", "", ""), "click an element");
    }

    #[test]
    fn an_action_caption_never_shows_a_token_in_the_label() {
        let token = "ghp_aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3z5A";
        let caption = action_caption("press", &format!("Copy {token}"), "chromium");
        assert!(!caption.contains(token));
        assert_eq!(caption, "press \u{2018}Copy [redacted]\u{2019}");
    }

    fn feedback(phase: Phase) -> (Feedback<FakeWire>, FakeWire) {
        let wire = FakeWire::default();
        let pointer = Arc::new(Pointer::new(wire.clone()));
        (Feedback { overlay: None, seat: vec![], notifier: Notifier::default(), monitor: "Virtual-1".into(), phase: Mutex::new(phase), pointer }, wire)
    }

    fn taken_over(idle: Option<Duration>) -> Mutex<Takeover> {
        let mut t = Takeover::new(DEFAULT_TOLERANCE, idle);
        t.baseline((0.0, 0.0));
        t.cursor_seen((500.0, 0.0), Instant::now());
        Mutex::new(t)
    }

    #[test]
    fn a_takeover_lets_go_of_a_held_button_whether_it_pauses_or_stops() {
        for idle in [Some(Duration::from_secs(5)), None] {
            let (fb, wire) = feedback(Phase::Driving);
            fb.pointer.press(Button::Left).unwrap();
            fb.sync(&taken_over(idle), None);
            fb.sync(&taken_over(idle), None);
            assert_eq!(wire.events(), [Event::Down(Button::Left), Event::Up(Button::Left)]);
        }
    }

    #[test]
    fn a_session_that_was_stopped_before_still_lets_go_when_the_owner_takes_over() {
        let (fb, wire) = feedback(Phase::Stopped);
        fb.pointer.press(Button::Left).unwrap();
        fb.sync(&taken_over(None), None);
        assert_eq!(wire.events(), [Event::Down(Button::Left), Event::Up(Button::Left)]);
    }

    #[test]
    fn an_action_is_input_the_owner_can_stop() {
        assert!(INPUT_OPS.contains(&"action"));
    }
}
