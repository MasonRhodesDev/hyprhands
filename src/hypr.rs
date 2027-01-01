//! Hyprland's IPC, spoken directly: the request socket (`.socket.sock`) and the event stream
//! (`.socket2.sock`). No `hyprctl` process per call, so polling the cursor every 100 ms is cheap.

use crate::launch::Floating;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Where one Hyprland instance's sockets live, and which dispatcher language it speaks: with a
/// Lua config (0.55+), `dispatch` evaluates `hl.dispatch(<args>)`, so the legacy
/// `movecursor 10 20` form is a Lua syntax error there.
#[derive(Clone, Debug)]
pub struct Instance {
    dir: PathBuf,
    lua: bool,
}

impl Instance {
    /// The instance named by HYPRLAND_INSTANCE_SIGNATURE, or the most recently started one under
    /// $XDG_RUNTIME_DIR/hypr (what an ssh session without the variable needs).
    pub fn discover() -> Result<Self> {
        let runtime = runtime_dir();
        let hypr = runtime.join("hypr");
        if let Ok(sig) = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
            && !sig.is_empty()
        {
            return Ok(Self::at(hypr.join(sig)));
        }
        let newest = std::fs::read_dir(&hypr)
            .with_context(|| format!("no Hyprland instances under {}", hypr.display()))?
            .filter_map(|e| e.ok())
            .filter(|e| e.path().join(".socket.sock").exists())
            .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
            .ok_or_else(|| anyhow!("no running Hyprland instance under {}", hypr.display()))?;
        Ok(Self::at(newest.path()))
    }

    /// `hl.dsp.no_op()` is a harmless dispatch under a Lua config and an unknown dispatcher under a
    /// hyprlang one.
    fn at(dir: PathBuf) -> Self {
        let mut i = Self { dir, lua: false };
        i.lua = i.request_raw("dispatch hl.dsp.no_op()").is_ok_and(|r| r.trim() == "ok");
        i
    }

    pub fn lua(&self) -> bool {
        self.lua
    }

    pub fn signature(&self) -> String {
        self.dir.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    }

    /// One raw request; the reply is whatever Hyprland writes before closing the socket.
    pub fn request_raw(&self, command: &str) -> Result<String> {
        let mut s = UnixStream::connect(self.dir.join(".socket.sock")).context("Hyprland request socket")?;
        s.set_read_timeout(Some(Duration::from_secs(2)))?;
        s.write_all(command.as_bytes())?;
        let mut out = String::new();
        s.read_to_string(&mut out)?;
        Ok(out)
    }

    /// A JSON query: `j/<command>`.
    pub fn query(&self, command: &str) -> Result<Value> {
        let raw = self.request_raw(&format!("j/{command}"))?;
        serde_json::from_str(&raw).with_context(|| format!("Hyprland answered {command} with non-JSON: {raw:.200}"))
    }

    /// Warp the cursor to a global logical point.
    pub fn move_cursor(&self, x: i64, y: i64) -> Result<()> {
        self.dispatch(&if self.lua { format!("hl.dsp.cursor.move({{ x = {x}, y = {y} }})") } else { format!("movecursor {x} {y}") })
    }

    pub fn focus_window(&self, address: &str) -> Result<()> {
        self.dispatch(&if self.lua {
            format!("hl.dsp.focus({{ window = {} }})", lua_str(&format!("address:{address}")))
        } else {
            format!("focuswindow address:{address}")
        })
    }

    /// Move a window to a workspace without following it there.
    pub fn move_window_silent(&self, address: &str, workspace: i64) -> Result<()> {
        self.dispatch(&if self.lua {
            format!(
                "hl.dsp.window.move({{ workspace = {}, follow = false, window = {} }})",
                lua_str(&workspace.to_string()),
                lua_str(&format!("address:{address}"))
            )
        } else {
            format!("movetoworkspacesilent {workspace},address:{address}")
        })
    }

    /// Run a shell command whose windows open on `workspace` without taking focus there.
    pub fn exec_on_workspace(&self, cmd: &str, workspace: i64, floating: Option<&Floating>) -> Result<()> {
        self.dispatch(&exec_args(self.lua, cmd, workspace, floating))
    }

    pub fn close_window(&self, address: &str) -> Result<()> {
        self.dispatch(&window_args(self.lua, "close", address))
    }

    pub fn kill_window(&self, address: &str) -> Result<()> {
        self.dispatch(&window_args(self.lua, "kill", address))
    }

    /// A dispatcher, the way `hyprctl dispatch <args>` runs one, in this instance's dialect.
    pub fn dispatch(&self, args: &str) -> Result<()> {
        let reply = self.request_raw(&format!("dispatch {args}"))?;
        if reply.trim() != "ok" {
            bail!("dispatch {args}: {}", reply.trim());
        }
        Ok(())
    }

    pub fn cursor(&self) -> Result<(f64, f64)> {
        let v = self.query("cursorpos")?;
        Ok((num(&v["x"])?, num(&v["y"])?))
    }

    /// Subscribe to the event stream. One reader thread per call; every event line arrives on the
    /// channel as (name, data), split at the first `>>`.
    pub fn events(&self) -> Result<Receiver<(String, String)>> {
        let stream = UnixStream::connect(self.dir.join(".socket2.sock")).context("Hyprland event socket")?;
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                let (name, data) = line.split_once(">>").unwrap_or((line.as_str(), ""));
                if tx.send((name.to_owned(), data.to_owned())).is_err() {
                    break;
                }
            }
        });
        Ok(rx)
    }
}

/// Fans one event stream out to any number of listeners, so the takeover watcher and a `launch`
/// waiting for its window share one socket.
#[derive(Clone, Default)]
pub struct EventHub {
    listeners: Arc<Mutex<Vec<EventSender>>>,
}

type EventSender = Sender<(String, String)>;

impl EventHub {
    pub fn start(instance: &Instance) -> Result<Self> {
        let hub = Self::default();
        let rx = instance.events()?;
        let listeners = hub.listeners.clone();
        std::thread::spawn(move || {
            for event in rx {
                listeners.lock().unwrap().retain(|l| l.send(event.clone()).is_ok());
            }
        });
        Ok(hub)
    }

    pub fn subscribe(&self) -> Receiver<(String, String)> {
        let (tx, rx) = channel();
        self.listeners.lock().unwrap().push(tx);
        rx
    }
}

pub fn wait_for<T>(events: &Receiver<(String, String)>, limit: Duration, wanted: impl Fn(&str, &str) -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + limit;
    loop {
        let (name, data) = events.recv_timeout(deadline.checked_duration_since(Instant::now())?).ok()?;
        if let Some(found) = wanted(&name, &data) {
            return Some(found);
        }
    }
}

fn exec_args(lua: bool, cmd: &str, workspace: i64, floating: Option<&Floating>) -> String {
    let size = floating.and_then(|f| f.size);
    let position = floating.and_then(|f| f.position);
    if lua {
        let mut rules = vec![format!("workspace = {}", lua_str(&format!("{workspace} silent")))];
        rules.extend(floating.map(|_| "float = true".to_owned()));
        rules.extend(size.map(|(width, height)| format!("size = {{ {width}, {height} }}")));
        rules.extend(position.map(|(x, y)| format!("move = {{ {x}, {y} }}")));
        format!("hl.dsp.exec_cmd({}, {{ {} }})", lua_str(cmd), rules.join(", "))
    } else {
        let mut rules = vec![format!("workspace {workspace} silent")];
        rules.extend(floating.map(|_| "float".to_owned()));
        rules.extend(size.map(|(width, height)| format!("size {width} {height}")));
        rules.extend(position.map(|(x, y)| format!("move {x} {y}")));
        format!("exec [{}] {cmd}", rules.join(";"))
    }
}

fn window_args(lua: bool, verb: &str, address: &str) -> String {
    if lua {
        format!("hl.dsp.window.{verb}({{ window = {} }})", lua_str(&format!("address:{address}")))
    } else {
        format!("{verb}window address:{address}")
    }
}

pub fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", rustix::process::getuid().as_raw())))
}

pub fn num(v: &Value) -> Result<f64> {
    v.as_f64().ok_or_else(|| anyhow!("expected a number, got {v}"))
}

/// A monitor as Hyprland reports it, reduced to what placing input and captures needs.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Monitor {
    pub name: String,
    pub id: i64,
    pub x: f64,
    pub y: f64,
    /// Logical size: pixels over scale, and swapped when the output is rotated a quarter turn.
    pub width: f64,
    pub height: f64,
    pub scale: f64,
    pub workspace: i64,
    pub focused: bool,
    #[serde(skip)]
    active_workspace: String,
    #[serde(skip)]
    special_workspace: String,
}

impl Monitor {
    pub fn from_json(m: &Value) -> Result<Self> {
        let scale = num(&m["scale"])?;
        let (mut w, mut h) = (num(&m["width"])? / scale, num(&m["height"])? / scale);
        if m["transform"].as_i64().unwrap_or(0) % 2 == 1 {
            std::mem::swap(&mut w, &mut h);
        }
        Ok(Self {
            name: m["name"].as_str().unwrap_or_default().to_owned(),
            id: m["id"].as_i64().unwrap_or(-1),
            x: num(&m["x"])?,
            y: num(&m["y"])?,
            width: w,
            height: h,
            scale,
            workspace: m["activeWorkspace"]["id"].as_i64().unwrap_or(0),
            focused: m["focused"].as_bool().unwrap_or(false),
            active_workspace: m["activeWorkspace"]["name"].as_str().unwrap_or_default().to_owned(),
            special_workspace: m["specialWorkspace"]["name"].as_str().unwrap_or_default().to_owned(),
        })
    }

    pub fn shows(&self, workspace: &str) -> bool {
        !workspace.is_empty() && (self.is_active(workspace) || workspace == self.special_workspace)
    }

    pub fn is_active(&self, workspace: &str) -> bool {
        workspace == self.active_workspace
    }
}

/// A Lua string literal holding exactly `s`.
fn lua_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            // Other control characters as decimal byte escapes; everything else is UTF-8 as is.
            c if (c as u32) < 0x20 || c == '\u{7f}' => out.push_str(&format!("\\{:03}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn monitors(instance: &Instance) -> Result<Vec<Monitor>> {
    instance.query("monitors")?.as_array().ok_or_else(|| anyhow!("monitors: not a list"))?.iter().map(Monitor::from_json).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lua_strings_escape_quotes_backslashes_and_controls() {
        assert_eq!(lua_str(r#"it's "q" \ ok"#), r#""it's \"q\" \\ ok""#);
        assert_eq!(lua_str("a\nb\tc Wörld ✓"), "\"a\\nb\\009c Wörld ✓\"");
    }

    const LUA: bool = true;
    const HYPRLANG: bool = false;

    #[test]
    fn a_launch_without_a_size_or_a_place_only_names_its_workspace() {
        assert_eq!(exec_args(LUA, "foot -a 'a \"b\"'", 3, None), r#"hl.dsp.exec_cmd("foot -a 'a \"b\"'", { workspace = "3 silent" })"#);
        assert_eq!(exec_args(HYPRLANG, "foot -a 'a \"b\"'", 3, None), r#"exec [workspace 3 silent] foot -a 'a "b"'"#);
    }

    #[test]
    fn a_launch_floats_its_window_and_sets_only_what_was_asked() {
        for (size, position, lua, hyprlang) in [
            (None, None, "float = true", "float"),
            (Some((800, 600)), None, "float = true, size = { 800, 600 }", "float;size 800 600"),
            (None, Some((10, 20)), "float = true, move = { 10, 20 }", "float;move 10 20"),
            (Some((800, 600)), Some((0, 0)), "float = true, size = { 800, 600 }, move = { 0, 0 }", "float;size 800 600;move 0 0"),
        ] {
            let floating = Floating { size, position };
            assert_eq!(exec_args(LUA, "foot", 1, Some(&floating)), format!(r#"hl.dsp.exec_cmd("foot", {{ workspace = "1 silent", {lua} }})"#));
            assert_eq!(exec_args(HYPRLANG, "foot", 1, Some(&floating)), format!("exec [workspace 1 silent;{hyprlang}] foot"));
        }
    }

    #[test]
    fn closing_and_killing_always_name_their_window() {
        assert_eq!(window_args(LUA, "close", "0xa"), r#"hl.dsp.window.close({ window = "address:0xa" })"#);
        assert_eq!(window_args(LUA, "kill", "0xa"), r#"hl.dsp.window.kill({ window = "address:0xa" })"#);
        assert_eq!(window_args(HYPRLANG, "close", "0xa"), "closewindow address:0xa");
        assert_eq!(window_args(HYPRLANG, "kill", "0xa"), "killwindow address:0xa");
    }

    fn sent(events: &[(&str, &str)]) -> (Sender<(String, String)>, Receiver<(String, String)>) {
        let (tx, rx) = channel();
        for (name, data) in events {
            tx.send(((*name).to_owned(), (*data).to_owned())).unwrap();
        }
        (tx, rx)
    }

    #[test]
    fn a_wait_ends_at_the_first_event_it_wants() {
        let (_open, events) = sent(&[("closewindow", "b"), ("openwindow", "a,1,foot,foot"), ("closewindow", "a"), ("closewindow", "c")]);
        let closed = |address: &'static str| move |name: &str, data: &str| (name == "closewindow" && data == address).then(|| data.to_owned());
        assert_eq!(wait_for(&events, Duration::from_secs(10), closed("a")), Some("a".to_owned()));
        assert_eq!(wait_for(&events, Duration::from_secs(10), closed("c")), Some("c".to_owned()));
    }

    #[test]
    fn a_wait_gives_up_at_its_limit_or_when_the_events_end() {
        let never = |_: &str, _: &str| None::<()>;
        let (open, events) = sent(&[("closewindow", "b")]);
        assert_eq!(wait_for(&events, Duration::from_millis(20), never), None);
        drop(open);
        assert_eq!(wait_for(&events, Duration::from_secs(3600), never), None);
    }

    #[test]
    fn a_rotated_scaled_monitor_reports_its_logical_box() {
        let m = Monitor::from_json(&json!({
            "name": "DP-1", "id": 1, "x": 3440, "y": -560, "width": 2560, "height": 1440,
            "scale": 1.5, "transform": 3, "activeWorkspace": {"id": 2}, "focused": false
        }))
        .unwrap();
        assert_eq!((m.width.round(), m.height.round()), (960.0, 1707.0));
        assert_eq!(m.workspace, 2);
    }

    #[test]
    fn hello_describes_a_monitor_without_its_workspace_names() {
        let m = Monitor::from_json(&json!({
            "name": "DP-1", "id": 1, "x": 0, "y": 0, "width": 1920, "height": 1080, "scale": 1,
            "activeWorkspace": {"address": "2", "id": 2, "type": "normal", "name": "2"},
            "specialWorkspace": {"address": "special:magic", "type": "special", "name": "special:magic"}, "focused": true
        }))
        .unwrap();
        assert_eq!(
            json!(m),
            json!({"name": "DP-1", "id": 1, "x": 0.0, "y": 0.0, "width": 1920.0, "height": 1080.0, "scale": 1.0, "workspace": 2, "focused": true})
        );
    }
}
