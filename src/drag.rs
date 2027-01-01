use crate::pointer::{Button, CLICK_SETTLE, Pointer, Wire};
use anyhow::{Result, anyhow};
use serde_json::Value;
use std::ops::RangeInclusive;
use std::time::Duration;

const DEFAULT_STEPS: u64 = 20;
const STEPS: RangeInclusive<u64> = 1..=1000;
const DEFAULT_DURATION_MS: u64 = 400;
pub const DURATION_MS: RangeInclusive<u64> = 0..=10_000;
const LONGEST_SLEEP: Duration = Duration::from_millis(10);

pub type Point = (f64, f64);

pub struct Glide {
    steps: u32,
    duration: Duration,
}

pub struct Drag {
    pub from: Point,
    pub to: Point,
    pub button: Button,
    glide: Glide,
}

pub trait Stage {
    fn place(&mut self, at: Point) -> Result<()>;
    fn check(&mut self) -> Result<()>;
    fn ripple(&mut self, at: Point);
    fn elapsed(&self) -> Duration;
    fn sleep(&mut self, time: Duration);
}

impl Glide {
    pub fn parse(req: &Value) -> Result<Self> {
        Ok(Self {
            steps: whole(req, "steps", DEFAULT_STEPS, STEPS)? as u32,
            duration: Duration::from_millis(whole(req, "duration", DEFAULT_DURATION_MS, DURATION_MS)?),
        })
    }

    pub fn requested(req: &Value) -> Result<Option<Self>> {
        if req["steps"].is_null() && req["duration"].is_null() {
            return Ok(None);
        }
        Self::parse(req).map(Some)
    }

    pub fn travel(&self, from: Point, to: Point, stage: &mut impl Stage) -> Result<()> {
        let left_at = stage.elapsed();
        for step in 1..=self.steps {
            wait_until(stage, left_at + self.duration * step / self.steps)?;
            stage.place(self.after(step, from, to))?;
        }
        Ok(())
    }

    fn after(&self, step: u32, from: Point, to: Point) -> Point {
        let done = f64::from(step) / f64::from(self.steps);
        let between = |from: f64, to: f64| from * (1.0 - done) + to * done;
        (between(from.0, to.0), between(from.1, to.1))
    }
}

impl Drag {
    pub fn parse(req: &Value) -> Result<Self> {
        Ok(Self {
            from: point(req, "from")?,
            to: point(req, "to")?,
            button: Button::parse(req)?,
            glide: Glide::parse(req)?,
        })
    }

    pub fn run<W: Wire>(&self, pointer: &Pointer<W>, stage: &mut impl Stage) -> Result<()> {
        stage.place(self.from)?;
        settle(stage)?;
        pointer.press(self.button)?;
        let travelled = self.travel(stage);
        let released = pointer.release(self.button);
        travelled.and(released)?;
        stage.ripple(self.to);
        Ok(())
    }

    fn travel(&self, stage: &mut impl Stage) -> Result<()> {
        stage.check()?;
        stage.ripple(self.from);
        self.glide.travel(self.from, self.to, stage)?;
        settle(stage)
    }
}

fn settle(stage: &mut impl Stage) -> Result<()> {
    let due = stage.elapsed() + CLICK_SETTLE;
    wait_until(stage, due)
}

pub fn wait_until(stage: &mut impl Stage, due: Duration) -> Result<()> {
    loop {
        stage.check()?;
        let left = due.saturating_sub(stage.elapsed());
        if left.is_zero() {
            return Ok(());
        }
        stage.sleep(left.min(LONGEST_SLEEP));
    }
}

fn point(req: &Value, name: &str) -> Result<Point> {
    let value = &req[name];
    match value.as_array().map(Vec::as_slice) {
        Some([x, y]) => x.as_f64().zip(y.as_f64()),
        _ => None,
    }
    .ok_or_else(|| anyhow!("{name:?} is {value}, not [x, y]"))
}

pub fn whole(req: &Value, name: &str, default: u64, allowed: RangeInclusive<u64>) -> Result<u64> {
    let value = &req[name];
    if value.is_null() {
        return Ok(default);
    }
    value.as_u64().filter(|n| allowed.contains(n)).ok_or_else(|| anyhow!("{name:?} is {value}, not a whole number from {} to {}", allowed.start(), allowed.end()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pointer::fake::{Event, Event::*, FakeWire};
    use anyhow::bail;
    use serde_json::json;
    use std::sync::Arc;

    const LEFT: Button = Button::Left;

    struct Desk {
        wire: FakeWire,
        pointer: Arc<Pointer<FakeWire>>,
        now: Duration,
        ripples: Vec<Point>,
        owner_is_back: fn(&[Event], Duration) -> bool,
        watcher_lets_go: bool,
        cursor_is_stuck: fn(&[Event]) -> bool,
    }

    fn desk() -> Desk {
        let wire = FakeWire::default();
        Desk {
            pointer: Arc::new(Pointer::new(wire.clone())),
            wire,
            now: Duration::ZERO,
            ripples: vec![],
            owner_is_back: |_, _| false,
            watcher_lets_go: false,
            cursor_is_stuck: |_| false,
        }
    }

    impl Desk {
        fn run(&mut self, req: Value) -> Result<()> {
            let pointer = self.pointer.clone();
            Drag::parse(&req)?.run(&pointer, self)
        }

        fn glide(&mut self, from: Point, to: Point, req: Value) -> Result<()> {
            Glide::requested(&req)?.expect("a glide").travel(from, to, self)
        }
    }

    impl Stage for Desk {
        fn place(&mut self, (x, y): Point) -> Result<()> {
            if (self.cursor_is_stuck)(&self.wire.events()) {
                bail!("the cursor is stuck");
            }
            self.wire.record(Moved(x, y));
            Ok(())
        }

        fn check(&mut self) -> Result<()> {
            if (self.owner_is_back)(&self.wire.events(), self.now) {
                if self.watcher_lets_go {
                    self.pointer.release_all();
                }
                bail!("the owner is back");
            }
            Ok(())
        }

        fn ripple(&mut self, at: Point) {
            self.ripples.push(at);
        }

        fn elapsed(&self) -> Duration {
            self.now
        }

        fn sleep(&mut self, time: Duration) {
            self.now += time;
        }
    }

    fn moves(events: &[Event]) -> usize {
        events.iter().filter(|e| matches!(e, Moved(..))).count()
    }

    #[test]
    fn a_drag_presses_at_one_end_moves_in_even_steps_and_lets_go_at_the_other() {
        let mut d = desk();
        d.run(json!({"from": [10, 20], "to": [110, 60], "steps": 4, "duration": 200})).unwrap();
        assert_eq!(d.wire.events(), [Moved(10.0, 20.0), Down(LEFT), Moved(35.0, 30.0), Moved(60.0, 40.0), Moved(85.0, 50.0), Moved(110.0, 60.0), Up(LEFT)]);
        assert_eq!(d.ripples, [(10.0, 20.0), (110.0, 60.0)]);
        assert_eq!(d.now, CLICK_SETTLE + Duration::from_millis(200) + CLICK_SETTLE);
    }

    #[test]
    fn a_drag_without_options_takes_twenty_steps_and_400_ms_with_the_left_button() {
        let mut d = desk();
        d.run(json!({"from": [0.1, 0.2], "to": [0.7, -3.3]})).unwrap();
        let events = d.wire.events();
        assert_eq!(moves(&events), 21);
        assert_eq!(events[1], Down(LEFT));
        assert_eq!(events[events.len() - 2..], [Moved(0.7, -3.3), Up(LEFT)]);
        assert_eq!(d.now, CLICK_SETTLE + Duration::from_millis(400) + CLICK_SETTLE);
    }

    #[test]
    fn a_drag_holds_the_button_it_was_asked_for() {
        let mut d = desk();
        d.run(json!({"from": [0, 0], "to": [5, 5], "steps": 1, "duration": 0, "button": "right"})).unwrap();
        assert_eq!(d.wire.events(), [Moved(0.0, 0.0), Down(Button::Right), Moved(5.0, 5.0), Up(Button::Right)]);
    }

    #[test]
    fn a_move_that_fails_on_the_way_still_lets_go() {
        let mut d = desk();
        d.cursor_is_stuck = |events| moves(events) == 3;
        let error = d.run(json!({"from": [0, 0], "to": [100, 0], "steps": 10})).unwrap_err();
        assert_eq!(error.to_string(), "the cursor is stuck");
        assert_eq!(d.wire.events(), [Moved(0.0, 0.0), Down(LEFT), Moved(10.0, 0.0), Moved(20.0, 0.0), Up(LEFT)]);
    }

    #[test]
    fn a_takeover_on_the_way_lets_go_and_moves_no_further() {
        for watcher_lets_go in [false, true] {
            let mut d = desk();
            d.watcher_lets_go = watcher_lets_go;
            d.owner_is_back = |events, _| moves(events) == 3;
            let error = d.run(json!({"from": [0, 0], "to": [100, 0], "steps": 10})).unwrap_err();
            assert_eq!(error.to_string(), "the owner is back");
            assert_eq!(d.wire.events(), [Moved(0.0, 0.0), Down(LEFT), Moved(10.0, 0.0), Moved(20.0, 0.0), Up(LEFT)]);
            assert_eq!(d.ripples, [(0.0, 0.0)]);
        }
    }

    #[test]
    fn a_takeover_cuts_a_long_wait_for_a_single_step_within_10_ms() {
        let mut d = desk();
        d.owner_is_back = |_, now| now >= Duration::from_millis(3003);
        assert!(d.run(json!({"from": [0, 0], "to": [100, 0], "steps": 1, "duration": 10_000})).is_err());
        assert_eq!(d.wire.events(), [Moved(0.0, 0.0), Down(LEFT), Up(LEFT)]);
        assert!(d.now <= Duration::from_millis(3013), "{:?}", d.now);
    }

    #[test]
    fn a_takeover_right_after_the_press_lets_go_before_the_first_step() {
        let mut d = desk();
        d.owner_is_back = |events, _| events.contains(&Down(LEFT));
        assert!(d.run(json!({"from": [0, 0], "to": [100, 0]})).is_err());
        assert_eq!(d.wire.events(), [Moved(0.0, 0.0), Down(LEFT), Up(LEFT)]);
        assert_eq!(d.ripples, []);
    }

    #[test]
    fn a_takeover_before_the_press_presses_nothing() {
        let mut d = desk();
        d.owner_is_back = |events, _| moves(events) == 1;
        assert!(d.run(json!({"from": [0, 0], "to": [100, 0]})).is_err());
        assert_eq!(d.wire.events(), [Moved(0.0, 0.0)]);
    }

    #[test]
    fn a_takeover_at_the_end_of_the_path_is_reported() {
        let mut d = desk();
        d.owner_is_back = |events, _| moves(events) == 3;
        assert!(d.run(json!({"from": [0, 0], "to": [100, 0], "steps": 2})).is_err());
        assert_eq!(d.wire.events().last(), Some(&Up(LEFT)));
        assert_eq!(d.ripples, [(0.0, 0.0)]);
    }

    #[test]
    fn a_request_at_the_limits_is_a_drag() {
        for ok in [json!({"steps": 1}), json!({"steps": 1000}), json!({"duration": 0}), json!({"duration": 10_000}), json!({"steps": null, "duration": null, "button": null})] {
            let mut req = ok;
            req["from"] = json!([1, 2.5]);
            req["to"] = json!([-3, 4]);
            assert!(Drag::parse(&req).is_ok(), "{req}");
        }
    }

    #[test]
    fn a_wrong_request_is_an_error_and_not_a_guess() {
        let good = json!({"from": [1, 2], "to": [3, 4]});
        for (key, value) in [
            ("from", Value::Null),
            ("from", json!([1])),
            ("from", json!([1, 2, 3])),
            ("from", json!("1, 2")),
            ("to", Value::Null),
            ("to", json!([3, "4"])),
            ("to", json!({"x": 3, "y": 4})),
            ("button", json!("side")),
            ("steps", json!(0)),
            ("steps", json!(1001)),
            ("steps", json!(-5)),
            ("steps", json!(2.5)),
            ("steps", json!("20")),
            ("duration", json!(10_001)),
            ("duration", json!(-1)),
            ("duration", json!(0.5)),
            ("duration", json!("400")),
        ] {
            let mut req = good.clone();
            req[key] = value;
            assert!(Drag::parse(&req).is_err(), "{req}");
        }
    }

    #[test]
    fn a_glide_moves_in_even_steps_takes_its_duration_and_presses_nothing() {
        let mut d = desk();
        d.glide((10.0, 20.0), (110.0, 60.0), json!({"steps": 4, "duration": 200})).unwrap();
        assert_eq!(d.wire.events(), [Moved(35.0, 30.0), Moved(60.0, 40.0), Moved(85.0, 50.0), Moved(110.0, 60.0)]);
        assert_eq!(d.ripples, []);
        assert_eq!(d.now, Duration::from_millis(200));
    }

    #[test]
    fn a_glide_with_one_option_takes_the_default_of_the_other_and_ends_on_the_target() {
        for (req, steps, ms) in [
            (json!({"steps": 5}), 5, 400),
            (json!({"steps": 5, "duration": null}), 5, 400),
            (json!({"duration": 100}), 20, 100),
            (json!({"steps": null, "duration": 100}), 20, 100),
        ] {
            let mut d = desk();
            d.glide((0.1, 0.2), (0.7, -3.3), req.clone()).unwrap();
            let events = d.wire.events();
            assert_eq!(events.len(), steps, "{req}");
            assert_eq!(events.last(), Some(&Moved(0.7, -3.3)), "{req}");
            assert_eq!(d.now, Duration::from_millis(ms), "{req}");
        }
    }

    #[test]
    fn a_request_without_steps_and_duration_is_no_glide() {
        for req in [json!({"x": 1, "y": 2}), json!({"steps": null, "duration": null}), json!({"steps": null})] {
            assert!(Glide::requested(&req).unwrap().is_none(), "{req}");
        }
    }

    #[test]
    fn a_wrong_glide_fails_with_the_text_of_a_wrong_drag() {
        for (key, value, text) in [
            ("steps", json!(0), r#""steps" is 0, not a whole number from 1 to 1000"#),
            ("steps", json!("20"), r#""steps" is "20", not a whole number from 1 to 1000"#),
            ("duration", json!(10_001), r#""duration" is 10001, not a whole number from 0 to 10000"#),
            ("duration", json!(0.5), r#""duration" is 0.5, not a whole number from 0 to 10000"#),
        ] {
            let mut req = json!({"from": [1, 2], "to": [3, 4]});
            req[key] = value;
            assert_eq!(Glide::requested(&req).err().unwrap().to_string(), text);
            assert_eq!(Drag::parse(&req).err().unwrap().to_string(), text);
        }
    }

    #[test]
    fn a_takeover_on_the_way_stops_a_glide() {
        let mut d = desk();
        d.owner_is_back = |events, _| moves(events) == 2;
        let error = d.glide((0.0, 0.0), (100.0, 0.0), json!({"steps": 10})).unwrap_err();
        assert_eq!(error.to_string(), "the owner is back");
        assert_eq!(d.wire.events(), [Moved(10.0, 0.0), Moved(20.0, 0.0)]);
    }

    #[test]
    fn a_takeover_cuts_the_long_wait_of_a_glide_in_one_step_within_10_ms() {
        let mut d = desk();
        d.owner_is_back = |_, now| now >= Duration::from_millis(3003);
        assert!(d.glide((0.0, 0.0), (100.0, 0.0), json!({"steps": 1, "duration": 10_000})).is_err());
        assert_eq!(d.wire.events(), []);
        assert!(d.now <= Duration::from_millis(3013), "{:?}", d.now);
    }
}
