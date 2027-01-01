use anyhow::{Context, Result, anyhow, bail};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use serde_json::Value;
use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use wayland_client::{Connection, Proxy};
use wayland_client::backend::protocol::Message;
use wayland_client::backend::{Backend, ObjectData, ObjectId, WaylandError};
use wayland_client::protocol::wl_display;
use wayland_client::protocol::wl_pointer::{self, AxisSource, ButtonState};
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const SCROLL_UNITS_PER_NOTCH: f64 = 15.0;
pub const CLICK_SETTLE: Duration = Duration::from_millis(20);
const CLICK_HOLD: Duration = Duration::from_millis(20);
const SETTLE_LIMIT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    pub fn parse(req: &Value) -> Result<Self> {
        let name = match &req["button"] {
            Value::Null => return Ok(Self::Left),
            Value::String(name) => name.as_str(),
            other => bail!("\"button\" is {other}, not a name"),
        };
        [Self::Left, Self::Right, Self::Middle].into_iter().find(|b| b.name() == name).ok_or_else(|| anyhow!("unknown button {name:?}"))
    }

    fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Middle => "middle",
        }
    }

    fn code(self) -> u32 {
        match self {
            Self::Left => BTN_LEFT,
            Self::Right => BTN_RIGHT,
            Self::Middle => BTN_MIDDLE,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Vertical,
    Horizontal,
}

impl Axis {
    pub fn parse(req: &Value) -> Result<Self> {
        match &req["axis"] {
            Value::Null => Ok(Self::Vertical),
            name if name == "vertical" => Ok(Self::Vertical),
            name if name == "horizontal" => Ok(Self::Horizontal),
            other => bail!("\"axis\" is {other}, not \"vertical\" or \"horizontal\""),
        }
    }

    fn code(self) -> wl_pointer::Axis {
        match self {
            Self::Vertical => wl_pointer::Axis::VerticalScroll,
            Self::Horizontal => wl_pointer::Axis::HorizontalScroll,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Distance {
    Notches(i32),
    Pixels(f64),
}

pub trait Wire: Send + Sync {
    fn send(&self, button: Button, state: ButtonState) -> Result<()>;
    fn scroll(&self, axis: Axis, distance: Distance) -> Result<()>;
    fn settle(&self) -> Result<()>;
}

enum Grip {
    Open(BTreeSet<Button>),
    Closed,
}

impl Grip {
    fn without(&mut self, button: Button) -> Result<&mut BTreeSet<Button>> {
        match self {
            Self::Closed => bail!("the session is ending"),
            Self::Open(held) if held.contains(&button) => bail!("the {} button is already held", button.name()),
            Self::Open(held) => Ok(held),
        }
    }

    fn with(&mut self, button: Button) -> Result<&mut BTreeSet<Button>> {
        match self {
            Self::Open(held) if held.contains(&button) => Ok(held),
            _ => bail!("the {} button is not held: it was never pressed, or a pause or a stop let it go", button.name()),
        }
    }
}

pub struct Pointer<W> {
    wire: W,
    grip: Mutex<Grip>,
}

impl<W: Wire> Pointer<W> {
    pub fn new(wire: W) -> Self {
        Self { wire, grip: Mutex::new(Grip::Open(BTreeSet::new())) }
    }

    fn grip(&self) -> MutexGuard<'_, Grip> {
        self.grip.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn is_closed(&self) -> bool {
        matches!(*self.grip(), Grip::Closed)
    }

    pub fn is_holding(&self) -> bool {
        matches!(&*self.grip(), Grip::Open(held) if !held.is_empty())
    }

    pub fn ensure_free(&self, button: Button) -> Result<()> {
        self.grip().without(button).map(|_| ())
    }

    pub fn ensure_held(&self, button: Button) -> Result<()> {
        self.grip().with(button).map(|_| ())
    }

    pub fn press(&self, button: Button) -> Result<()> {
        let sent = {
            let mut grip = self.grip();
            grip.without(button)?.insert(button);
            self.wire.send(button, ButtonState::Pressed)
        };
        let pressed = sent.and_then(|()| self.wire.settle());
        if pressed.is_err() {
            let _ = self.let_go(button);
        }
        pressed
    }

    pub fn release(&self, button: Button) -> Result<()> {
        self.let_go(button)?;
        self.wire.settle()
    }

    pub fn let_go_on_error<T>(&self, button: Button, done: Result<T>) -> Result<T> {
        done.map_err(|e| match self.release(button) {
            Ok(()) => e.context(format!("the {} button was let go where the pointer was", button.name())),
            Err(_) => e,
        })
    }

    fn let_go(&self, button: Button) -> Result<()> {
        let mut grip = self.grip();
        grip.with(button)?.remove(&button);
        self.wire.send(button, ButtonState::Released)
    }

    pub fn click(&self, button: Button) -> Result<()> {
        self.press(button)?;
        std::thread::sleep(CLICK_HOLD);
        self.release(button)
    }

    pub fn scroll(&self, axis: Axis, distance: Distance) -> Result<()> {
        if matches!(distance, Distance::Notches(0) | Distance::Pixels(0.0)) {
            return Ok(());
        }
        let grip = self.grip();
        if matches!(*grip, Grip::Closed) {
            bail!("the session is ending");
        }
        self.wire.scroll(axis, distance)
    }

    pub fn release_all(&self) {
        self.empty(&mut self.grip());
    }

    pub fn close(&self) {
        {
            let mut grip = self.grip();
            self.empty(&mut grip);
            *grip = Grip::Closed;
        }
        let _ = self.wire.settle();
    }

    fn empty(&self, grip: &mut Grip) {
        if let Grip::Open(held) = grip {
            while let Some(button) = held.pop_first() {
                let _ = self.wire.send(button, ButtonState::Released);
            }
        }
    }
}

pub struct VirtualPointer {
    proxy: ZwlrVirtualPointerV1,
    conn: Connection,
    epoch: Instant,
}

impl VirtualPointer {
    pub fn new(proxy: ZwlrVirtualPointerV1, conn: Connection, epoch: Instant) -> Self {
        Self { proxy, conn, epoch }
    }
}

impl Wire for VirtualPointer {
    fn send(&self, button: Button, state: ButtonState) -> Result<()> {
        self.proxy.button(self.epoch.elapsed().as_millis() as u32, button.code(), state);
        self.proxy.frame();
        self.conn.flush().context("sending a mouse button")
    }

    fn scroll(&self, axis: Axis, distance: Distance) -> Result<()> {
        let time = self.epoch.elapsed().as_millis() as u32;
        let source = match distance {
            Distance::Notches(notches) => {
                let length = f64::from(notches) * SCROLL_UNITS_PER_NOTCH;
                if self.proxy.version() >= 2 {
                    self.proxy.axis_discrete(time, axis.code(), length, notches);
                } else {
                    self.proxy.axis(time, axis.code(), length);
                }
                AxisSource::Wheel
            }
            Distance::Pixels(pixels) => {
                self.proxy.axis(time, axis.code(), pixels);
                AxisSource::Continuous
            }
        };
        self.proxy.axis_source(source);
        self.proxy.frame();
        self.conn.flush().context("sending a scroll")
    }

    fn settle(&self) -> Result<()> {
        settle(&self.conn, SETTLE_LIMIT)
    }
}

#[derive(Default)]
struct Answered(AtomicBool);

impl ObjectData for Answered {
    fn event(self: Arc<Self>, _: &Backend, _: Message<ObjectId, OwnedFd>) -> Option<Arc<dyn ObjectData>> {
        self.0.store(true, Ordering::Relaxed);
        None
    }

    fn destroyed(&self, _: ObjectId) {}
}

fn settle(conn: &Connection, limit: Duration) -> Result<()> {
    let answered = Arc::new(Answered::default());
    conn.send_request(&conn.display(), wl_display::Request::Sync {}, Some(answered.clone())).map_err(|_| anyhow!("the Wayland connection is gone"))?;
    let deadline = Instant::now() + limit;
    loop {
        conn.flush().context("waiting for the compositor")?;
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("the compositor did not answer within {limit:?}");
        }
        let Some(guard) = conn.prepare_read() else { continue };
        if answered.0.load(Ordering::Relaxed) {
            return Ok(());
        }
        let fd = guard.connection_fd();
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        match poll(&mut fds, Some(&Timespec::try_from(left)?)) {
            Ok(0) | Err(Errno::INTR) => {}
            Ok(_) => match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(e).context("waiting for the compositor"),
            },
            Err(e) => return Err(e).context("waiting for the compositor"),
        }
    }
}

#[cfg(test)]
pub mod fake {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum Event {
        Moved(f64, f64),
        Down(Button),
        Up(Button),
        Scrolled(Axis, Distance),
    }

    #[derive(Clone, Default)]
    pub struct FakeWire {
        log: Arc<Mutex<Vec<Event>>>,
        processed: Arc<Mutex<usize>>,
        frozen: bool,
    }

    impl FakeWire {
        pub fn frozen() -> Self {
            Self { frozen: true, ..Self::default() }
        }

        pub fn record(&self, event: Event) {
            self.log.lock().unwrap().push(event);
        }

        pub fn events(&self) -> Vec<Event> {
            self.log.lock().unwrap().clone()
        }

        pub fn processed(&self) -> usize {
            *self.processed.lock().unwrap()
        }
    }

    impl Wire for FakeWire {
        fn send(&self, button: Button, state: ButtonState) -> Result<()> {
            self.record(if state == ButtonState::Pressed { Event::Down(button) } else { Event::Up(button) });
            Ok(())
        }

        fn scroll(&self, axis: Axis, distance: Distance) -> Result<()> {
            self.record(Event::Scrolled(axis, distance));
            Ok(())
        }

        fn settle(&self) -> Result<()> {
            if self.frozen {
                bail!("the compositor is frozen");
            }
            *self.processed.lock().unwrap() = self.events().len();
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{Event::*, FakeWire};
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    fn pointer() -> (Pointer<FakeWire>, FakeWire) {
        let wire = FakeWire::default();
        (Pointer::new(wire.clone()), wire)
    }

    #[test]
    fn a_button_stays_down_until_it_is_released() {
        let (p, wire) = pointer();
        p.press(Button::Right).unwrap();
        assert_eq!(wire.events(), [Down(Button::Right)]);
        p.release(Button::Right).unwrap();
        assert_eq!(wire.events(), [Down(Button::Right), Up(Button::Right)]);
        assert_eq!(wire.processed(), 2);
    }

    #[test]
    fn a_release_that_cannot_reach_its_point_lets_go_and_still_reports_why() {
        let (p, wire) = pointer();
        p.press(Button::Left).unwrap();
        p.press(Button::Right).unwrap();
        let error = format!("{:#}", p.let_go_on_error(Button::Left, Err::<(), _>(anyhow!("-5, 10 is outside"))).unwrap_err());
        assert!(error.contains("left button was let go") && error.contains("-5, 10 is outside"), "{error}");
        assert_eq!(wire.events(), [Down(Button::Left), Down(Button::Right), Up(Button::Left)]);
    }

    #[test]
    fn a_failed_release_of_a_free_button_sends_nothing_and_claims_nothing() {
        let (p, wire) = pointer();
        let error = p.let_go_on_error(Button::Left, Err::<(), _>(anyhow!("not held"))).unwrap_err();
        assert_eq!(format!("{error:#}"), "not held");
        assert_eq!(wire.events(), []);
    }

    #[test]
    fn a_click_goes_down_and_up() {
        let (p, wire) = pointer();
        p.click(Button::Middle).unwrap();
        assert_eq!(wire.events(), [Down(Button::Middle), Up(Button::Middle)]);
    }

    #[test]
    fn a_held_button_cannot_be_pressed_or_clicked_and_stays_held() {
        let (p, wire) = pointer();
        p.press(Button::Left).unwrap();
        assert!(p.press(Button::Left).is_err());
        assert!(p.click(Button::Left).is_err());
        assert!(p.ensure_free(Button::Left).is_err());
        assert_eq!(wire.events(), [Down(Button::Left)]);
        p.click(Button::Right).unwrap();
        p.release(Button::Left).unwrap();
        assert_eq!(wire.events(), [Down(Button::Left), Down(Button::Right), Up(Button::Right), Up(Button::Left)]);
    }

    #[test]
    fn releasing_a_button_that_is_not_held_is_an_error_that_sends_nothing() {
        let (p, wire) = pointer();
        assert!(p.ensure_held(Button::Left).is_err());
        assert!(p.release(Button::Left).unwrap_err().to_string().contains("not held"));
        assert_eq!(wire.events(), []);
    }

    #[test]
    fn release_all_lets_every_button_go_once() {
        let (p, wire) = pointer();
        p.press(Button::Right).unwrap();
        p.press(Button::Left).unwrap();
        p.release_all();
        p.release_all();
        let released = wire.events().split_off(2);
        assert_eq!(released.len(), 2);
        assert!(released.contains(&Up(Button::Left)) && released.contains(&Up(Button::Right)));
        assert!(p.release(Button::Left).unwrap_err().to_string().contains("not held"));
        p.press(Button::Left).unwrap();
        assert_eq!(wire.events().last(), Some(&Down(Button::Left)));
    }

    #[test]
    fn close_waits_for_the_release_and_refuses_every_later_press() {
        let (p, wire) = pointer();
        p.press(Button::Left).unwrap();
        p.close();
        assert_eq!(wire.events(), [Down(Button::Left), Up(Button::Left)]);
        assert_eq!(wire.processed(), 2);
        p.release_all();
        assert!(p.press(Button::Left).is_err());
        assert!(p.click(Button::Right).is_err());
        p.close();
        assert_eq!(wire.events().len(), 2);
    }

    #[test]
    fn a_scroll_reaches_the_compositor_and_leaves_a_held_button_down() {
        let (p, wire) = pointer();
        p.press(Button::Left).unwrap();
        p.scroll(Axis::Horizontal, Distance::Pixels(0.5)).unwrap();
        assert_eq!(wire.events(), [Down(Button::Left), Scrolled(Axis::Horizontal, Distance::Pixels(0.5))]);
        assert!(p.is_holding());
    }

    #[test]
    fn a_scroll_after_close_is_an_error_that_sends_nothing() {
        let (p, wire) = pointer();
        p.close();
        assert!(p.scroll(Axis::Vertical, Distance::Notches(3)).is_err());
        assert_eq!(wire.events(), []);
    }

    #[test]
    fn a_press_the_compositor_never_confirms_is_released_and_reported() {
        let wire = FakeWire::frozen();
        let p = Pointer::new(wire.clone());
        assert!(p.press(Button::Left).is_err());
        assert_eq!(wire.events(), [Down(Button::Left), Up(Button::Left)]);
        assert!(p.click(Button::Left).is_err());
        assert_eq!(wire.events().len(), 4);
        assert_eq!(wire.events().last(), Some(&Up(Button::Left)));
        assert!(p.ensure_free(Button::Left).is_ok());
    }

    #[test]
    fn a_thread_that_panicked_with_the_pointer_does_not_keep_the_button_down() {
        let (p, wire) = pointer();
        p.press(Button::Left).unwrap();
        std::thread::scope(|s| {
            let panicked = s.spawn(|| {
                let _grip = p.grip();
                panic!("while the pointer is locked");
            });
            assert!(panicked.join().is_err());
        });
        p.close();
        assert_eq!(wire.events(), [Down(Button::Left), Up(Button::Left)]);
    }

    #[test]
    fn a_request_names_its_button_and_left_is_the_default() {
        assert_eq!(Button::parse(&json!({})).unwrap(), Button::Left);
        assert_eq!(Button::parse(&json!({"button": null})).unwrap(), Button::Left);
        assert_eq!(Button::parse(&json!({"button": "left"})).unwrap(), Button::Left);
        assert_eq!(Button::parse(&json!({"button": "right"})).unwrap(), Button::Right);
        assert_eq!(Button::parse(&json!({"button": "middle"})).unwrap(), Button::Middle);
        for wrong in [json!("Left"), json!("side"), json!(""), json!(1), json!(["left"])] {
            assert!(Button::parse(&json!({"button": wrong})).is_err(), "{wrong}");
        }
    }

    fn compositor() -> (Connection, UnixStream) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        (Connection::from_socket(ours).unwrap(), theirs)
    }

    #[test]
    fn settling_returns_once_the_compositor_has_answered() {
        let (conn, mut theirs) = compositor();
        let answering = std::thread::spawn(move || {
            let mut sync = [0u8; 12];
            theirs.read_exact(&mut sync).unwrap();
            let mut done = sync[8..].to_vec();
            done.extend((12u32 << 16).to_ne_bytes());
            done.extend(7u32.to_ne_bytes());
            theirs.write_all(&done).unwrap();
            theirs
        });
        settle(&conn, Duration::from_secs(10)).unwrap();
        answering.join().unwrap();
    }

    #[test]
    fn settling_gives_up_on_a_compositor_that_is_silent_or_gone() {
        let (conn, theirs) = compositor();
        assert!(settle(&conn, Duration::from_millis(30)).is_err());
        drop(theirs);
        assert!(settle(&conn, Duration::from_secs(10)).is_err());
    }
}
