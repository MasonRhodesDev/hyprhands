//! Whether the owner has taken the seat back, judged from what Hyprland's IPC and the keyboards show.
//!
//! The first reason latches and every input after it is refused. With an idle period set, that
//! is a pause: physical activity keeps it going, and once the owner has been idle that long
//! `try_resume` takes a fresh baseline and hands the seat back. Without one, the latch lasts
//! until the next session's `baseline`. Observations while hyprhands' own input runs, and for `SETTLE` after it, are its
//! own echo (the pointer it moved, the focus it changed) and never count, but `hand_moved` reports a
//! move that a drag knows was not its own. The cursor seen during
//! the echo becomes where hyprhands left it: the owner's config may warp it after a focus change
//! (`cursor:no_warps = false` sends it to the focused window's centre), and that warp lands after
//! the dispatch has already answered.
//!
//! - The cursor more than `tolerance` px from where hyprhands last left it: a hand on the mouse.
//! - The focused monitor leaving the driven one: a click or workspace switch elsewhere.

use crate::keyboards::Press;
use std::time::{Duration, Instant};

pub const SETTLE: Duration = Duration::from_millis(400);

pub struct Takeover {
    tolerance: f64,
    expected: Option<(f64, f64)>,
    busy: u32,
    quiet_until: Option<Instant>,
    reason: Option<String>,
    idle: Option<Duration>,
    last_activity: Option<Instant>,
    pushed: (f64, f64),
}

impl Takeover {
    pub fn new(tolerance: f64, idle: Option<Duration>) -> Self {
        Self { tolerance, expected: None, busy: 0, quiet_until: None, reason: None, idle, last_activity: None, pushed: (0.0, 0.0) }
    }

    pub fn resumable(&self) -> bool {
        self.idle.is_some()
    }

    pub fn idle(&self) -> Option<Duration> {
        self.idle
    }

    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }

    fn echo(&self, now: Instant) -> bool {
        self.busy > 0 || self.quiet_until.is_some_and(|q| now < q)
    }

    fn latch(&mut self, reason: String, now: Instant) {
        self.reason.get_or_insert(reason);
        self.last_activity = Some(now);
    }

    pub fn baseline(&mut self, cursor: (f64, f64)) {
        *self = Self { expected: Some(cursor), ..Self::new(self.tolerance, self.idle) };
    }

    pub fn try_resume(&mut self, cursor: Option<(f64, f64)>, now: Instant) -> bool {
        let (Some(idle), Some(last), Some(cursor)) = (self.idle, self.last_activity, cursor) else { return false };
        if self.reason.is_none() || now.duration_since(last) < idle {
            return false;
        }
        self.baseline(cursor);
        true
    }

    pub fn begin(&mut self) {
        self.busy += 1;
        self.pushed = (0.0, 0.0);
    }

    pub fn hand_moved(&mut self, from: (f64, f64), to: (f64, f64), now: Instant) {
        self.pushed = (self.pushed.0 + to.0 - from.0, self.pushed.1 + to.1 - from.1);
        let drift = self.pushed.0.hypot(self.pushed.1);
        if drift > self.tolerance {
            self.latch(format!("owner took over: mouse moved {drift:.0}px during a drag"), now);
        }
    }

    /// Where hyprhands' own input is known to be sending the cursor, ahead of seeing it there.
    pub fn expect(&mut self, cursor: (f64, f64)) {
        self.expected = Some(cursor);
    }

    /// Input finished; `cursor` is where it left the pointer (None if it could not be read).
    pub fn end(&mut self, cursor: Option<(f64, f64)>, now: Instant) {
        self.busy = self.busy.saturating_sub(1);
        if cursor.is_some() {
            self.expected = cursor;
        }
        self.quiet_until = Some(now + SETTLE);
    }

    pub fn cursor_seen(&mut self, pos: (f64, f64), now: Instant) {
        let Some(exp) = self.expected else { return };
        if self.reason.is_some() {
            if (pos.0 - exp.0).hypot(pos.1 - exp.1) >= 1.0 {
                self.expected = Some(pos);
                self.last_activity = Some(now);
            }
            return;
        }
        if self.echo(now) {
            self.expected = Some(pos);
            return;
        }
        let drift = (pos.0 - exp.0).hypot(pos.1 - exp.1);
        if drift > self.tolerance {
            self.latch(format!("owner took over: mouse moved {drift:.0}px from where hyprhands left it"), now);
        }
    }

    pub fn key_pressed(&mut self, press: &Press, now: Instant) {
        if press.virtual_device && self.echo(now) {
            return;
        }
        self.latch(format!(
            "owner took over: a key was pressed on {}",
            press.device
        ), now);
    }

    pub fn focused_monitor(&mut self, name: &str, driven: &str, now: Instant) {
        if self.reason.is_some() {
            self.last_activity = Some(now);
        } else if name != driven && !self.echo(now) {
            self.latch(format!("owner took over: focus moved to {name}"), now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat() -> (Takeover, Instant) {
        let mut t = Takeover::new(64.0, None);
        t.baseline((500.0, 500.0));
        (t, Instant::now())
    }

    #[test]
    fn small_drift_is_still_ours_a_hand_on_the_mouse_latches() {
        let (mut t, now) = seat();
        t.cursor_seen((540.0, 530.0), now);
        assert!(t.reason().is_none());
        t.cursor_seen((900.0, 500.0), now);
        assert!(t.reason().unwrap().contains("400px"));
        t.cursor_seen((500.0, 500.0), now);
        assert!(t.reason().is_some(), "the first reason sticks");
    }

    #[test]
    fn our_own_moves_and_their_settle_never_count() {
        let (mut t, now) = seat();
        t.begin();
        t.cursor_seen((1500.0, 900.0), now);
        t.end(Some((1500.0, 900.0)), now);
        t.cursor_seen((1520.0, 910.0), now + Duration::from_millis(100));
        let later = now + SETTLE + Duration::from_millis(100);
        t.cursor_seen((1510.0, 905.0), later);
        assert!(t.reason().is_none());
        t.cursor_seen((1500.0, 1100.0), later);
        assert!(t.reason().is_some());
    }

    #[test]
    fn a_drag_that_finds_the_cursor_where_it_left_it_never_latches() {
        let (mut t, now) = seat();
        t.begin();
        for step in 0..1000 {
            let at = (500.0 + f64::from(step) * 3.0, 500.0);
            t.cursor_seen(at, now);
            t.hand_moved(at, at, now);
        }
        assert!(t.reason().is_none());
    }

    #[test]
    fn a_hand_that_pushes_against_a_drag_adds_up_until_it_latches() {
        let (mut t, now) = seat();
        t.begin();
        for step in 0..64 {
            let at = (500.0 + f64::from(step) * 10.0, 500.0);
            t.cursor_seen(at, now);
            t.hand_moved(at, (at.0, at.1 + 1.0), now);
        }
        assert!(t.reason().is_none());
        t.hand_moved((1140.0, 500.0), (1140.0, 501.0), now);
        assert_eq!(t.reason(), Some("owner took over: mouse moved 65px during a drag"));
    }

    #[test]
    fn a_cursor_that_shakes_by_a_pixel_during_a_drag_does_not_latch() {
        let (mut t, now) = seat();
        t.begin();
        for step in 0..1000 {
            let shake = if step % 2 == 0 { 1.0 } else { -1.0 };
            t.hand_moved((500.0, 500.0), (500.0 + shake, 500.0 - shake), now);
        }
        assert!(t.reason().is_none());
    }

    #[test]
    fn what_a_hand_pushed_in_one_drag_does_not_count_in_the_next() {
        let (mut t, now) = seat();
        for _ in 0..3 {
            t.begin();
            t.hand_moved((500.0, 500.0), (550.0, 500.0), now);
            t.end(Some((500.0, 500.0)), now);
        }
        assert!(t.reason().is_none());
    }

    #[test]
    fn a_warp_that_lands_after_the_op_answered_is_ours() {
        let (mut t, now) = seat();
        t.begin();
        t.end(Some((500.0, 500.0)), now); // read before the compositor's warp landed
        t.cursor_seen((-540.0, 510.0), now + Duration::from_millis(100));
        let later = now + SETTLE + Duration::from_millis(100);
        t.cursor_seen((-540.0, 510.0), later);
        assert!(t.reason().is_none());
        t.cursor_seen((-100.0, 510.0), later);
        assert!(t.reason().is_some(), "a hand on the mouse after the settle still latches");
    }

    #[test]
    fn focus_leaving_the_driven_monitor_latches() {
        let (mut t, now) = seat();
        t.focused_monitor("HDMI-A-1", "HDMI-A-1", now);
        assert!(t.reason().is_none());
        t.focused_monitor("DP-2", "HDMI-A-1", now);
        assert_eq!(t.reason(), Some("owner took over: focus moved to DP-2"));
    }

    fn pausing_seat() -> (Takeover, Instant) {
        let mut t = Takeover::new(64.0, Some(Duration::from_secs(5)));
        t.baseline((500.0, 500.0));
        (t, Instant::now())
    }

    #[test]
    fn a_pause_resumes_only_after_the_owner_has_been_idle() {
        let (mut t, now) = pausing_seat();
        t.cursor_seen((900.0, 500.0), now);
        assert!(t.reason().is_some());
        assert!(!t.try_resume(Some((900.0, 500.0)), now + Duration::from_secs(4)));
        assert!(t.try_resume(Some((900.0, 500.0)), now + Duration::from_secs(5)));
        assert!(t.reason().is_none());
    }

    #[test]
    fn owner_activity_during_a_pause_restarts_the_idle_clock() {
        let (mut t, now) = pausing_seat();
        t.cursor_seen((900.0, 500.0), now);
        t.cursor_seen((910.0, 500.0), now + Duration::from_secs(4));
        assert!(!t.try_resume(Some((910.0, 500.0)), now + Duration::from_secs(8)));
        t.focused_monitor("DP-2", "HDMI-A-1", now + Duration::from_secs(8));
        assert!(!t.try_resume(Some((910.0, 500.0)), now + Duration::from_secs(12)));
        assert!(t.try_resume(Some((910.0, 500.0)), now + Duration::from_secs(13)));
    }

    #[test]
    fn a_key_during_a_pause_restarts_the_idle_clock() {
        let (mut t, now) = pausing_seat();
        t.focused_monitor("DP-2", "HDMI-A-1", now);
        let press = Press { device: "Example Keyboard".into(), virtual_device: false };
        t.key_pressed(&press, now + Duration::from_secs(4));
        assert!(!t.try_resume(Some((500.0, 500.0)), now + Duration::from_secs(8)));
        assert!(t.try_resume(Some((500.0, 500.0)), now + Duration::from_secs(9)));
    }

    #[test]
    fn a_resume_takes_a_fresh_baseline_so_the_owners_new_cursor_is_ours() {
        let (mut t, now) = pausing_seat();
        t.cursor_seen((900.0, 500.0), now);
        let later = now + Duration::from_secs(6);
        assert!(t.try_resume(Some((900.0, 500.0)), later));
        t.cursor_seen((910.0, 505.0), later + Duration::from_millis(100));
        assert!(t.reason().is_none());
        t.cursor_seen((200.0, 500.0), later + Duration::from_millis(200));
        assert!(t.reason().is_some(), "a second takeover pauses again");
    }

    #[test]
    fn without_an_idle_period_the_latch_never_resumes() {
        let (mut t, now) = seat();
        t.cursor_seen((900.0, 500.0), now);
        assert!(!t.resumable());
        assert!(!t.try_resume(Some((900.0, 500.0)), now + Duration::from_secs(3600)));
        assert!(t.reason().is_some());
    }

    #[test]
    fn nothing_to_resume_when_nothing_took_over() {
        let (mut t, now) = pausing_seat();
        assert!(!t.try_resume(Some((500.0, 500.0)), now + Duration::from_secs(60)));
    }

    #[test]
    fn a_new_baseline_starts_clean() {
        let (mut t, now) = seat();
        t.cursor_seen((0.0, 0.0), now);
        t.baseline((10.0, 10.0));
        assert!(t.reason().is_none());
    }
}
