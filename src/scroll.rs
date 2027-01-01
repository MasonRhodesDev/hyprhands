use crate::drag::{DURATION_MS, Stage, wait_until, whole};
use crate::pointer::{Axis, Distance, Pointer, Wire};
use anyhow::{Result, anyhow, bail};
use serde_json::Value;
use std::ops::RangeInclusive;
use std::time::Duration;

const NOTCHES: RangeInclusive<i64> = -1000..=1000;
const PIXELS: RangeInclusive<f64> = -100_000.0..=100_000.0;
const DEFAULT_FLICK_MS: u64 = 1000;
const FLICK_STEP_MS: u128 = 10;
const FLICK_DECAY: f64 = 5.0;
const WIRE_UNITS_PER_PIXEL: f64 = 256.0;

pub enum Scroll {
    Once { axis: Axis, distance: Distance },
    Flick(Flick),
}

pub struct Flick {
    axis: Axis,
    pixels: f64,
    duration: Duration,
}

impl Scroll {
    pub fn parse(req: &Value) -> Result<Self> {
        if ["axis", "pixels", "flick", "duration"].iter().all(|option| req[*option].is_null()) {
            return Ok(Self::Once { axis: Axis::Vertical, distance: Distance::Notches(req["notches"].as_i64().unwrap_or(0) as i32) });
        }
        let (axis, distance) = (Axis::parse(req)?, distance(req)?);
        if !flick(req)? {
            if !req["duration"].is_null() {
                bail!("\"duration\" needs \"flick\": true");
            }
            return Ok(Self::Once { axis, distance });
        }
        let Distance::Pixels(pixels) = distance else { bail!("\"flick\" needs \"pixels\", not \"notches\"") };
        let duration = Duration::from_millis(whole(req, "duration", DEFAULT_FLICK_MS, DURATION_MS)?);
        Ok(Self::Flick(Flick { axis, pixels, duration }))
    }

    pub fn caption(&self) -> String {
        let (verb, axis, distance) = match self {
            Self::Once { axis, distance } => ("scroll", *axis, *distance),
            Self::Flick(flick) => ("flick", flick.axis, Distance::Pixels(flick.pixels)),
        };
        let (backwards, amount) = match distance {
            Distance::Notches(notches) => (notches < 0, notches.unsigned_abs().to_string()),
            Distance::Pixels(pixels) => (pixels < 0.0, format!("{:.0} px", pixels.abs())),
        };
        let direction = match (axis, backwards) {
            (Axis::Vertical, true) => "up",
            (Axis::Vertical, false) => "down",
            (Axis::Horizontal, true) => "left",
            (Axis::Horizontal, false) => "right",
        };
        format!("{verb} {direction} {amount}")
    }
}

impl Flick {
    pub fn run<W: Wire>(&self, pointer: &Pointer<W>, stage: &mut impl Stage) -> Result<()> {
        let started = stage.elapsed();
        let steps = (self.duration.as_millis() / FLICK_STEP_MS).max(1) as u32;
        let mut sent = 0.0;
        for step in 1..=steps {
            wait_until(stage, started + self.duration * step / steps)?;
            let due = self.after(f64::from(step) / f64::from(steps));
            pointer.scroll(self.axis, Distance::Pixels(due - sent))?;
            sent = due;
        }
        Ok(())
    }

    fn after(&self, time_done: f64) -> f64 {
        let decayed = |time: f64| 1.0 - (-FLICK_DECAY * time).exp();
        to_wire_precision(self.pixels * (decayed(time_done) / decayed(1.0)))
    }
}

fn to_wire_precision(pixels: f64) -> f64 {
    (pixels * WIRE_UNITS_PER_PIXEL).round() / WIRE_UNITS_PER_PIXEL
}

fn distance(req: &Value) -> Result<Distance> {
    match (&req["notches"], &req["pixels"]) {
        (Value::Null, Value::Null) => bail!("a scroll needs \"notches\" or \"pixels\""),
        (notches, Value::Null) => notches
            .as_i64()
            .filter(|n| NOTCHES.contains(n))
            .map(|n| Distance::Notches(n as i32))
            .ok_or_else(|| anyhow!("\"notches\" is {notches}, not a whole number from {} to {}", NOTCHES.start(), NOTCHES.end())),
        (Value::Null, pixels) => pixels
            .as_f64()
            .filter(|p| PIXELS.contains(p))
            .map(|p| Distance::Pixels(to_wire_precision(p)))
            .ok_or_else(|| anyhow!("\"pixels\" is {pixels}, not a number from {} to {}", PIXELS.start(), PIXELS.end())),
        _ => bail!("a scroll takes \"notches\" or \"pixels\", not both"),
    }
}

fn flick(req: &Value) -> Result<bool> {
    match &req["flick"] {
        Value::Null => Ok(false),
        Value::Bool(flick) => Ok(*flick),
        other => bail!("\"flick\" is {other}, not true or false"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drag::Point;
    use crate::pointer::fake::{Event, Event::*, FakeWire};
    use Axis::*;
    use Distance::*;
    use serde_json::json;
    use std::sync::Arc;

    struct Desk {
        wire: FakeWire,
        pointer: Arc<Pointer<FakeWire>>,
        now: Duration,
        owner_returns_at: Duration,
    }

    fn desk() -> Desk {
        let wire = FakeWire::default();
        Desk { pointer: Arc::new(Pointer::new(wire.clone())), wire, now: Duration::ZERO, owner_returns_at: Duration::MAX }
    }

    impl Stage for Desk {
        fn place(&mut self, _: Point) -> Result<()> {
            panic!("a scroll moved the pointer");
        }

        fn check(&mut self) -> Result<()> {
            if self.now >= self.owner_returns_at {
                bail!("the owner is back");
            }
            Ok(())
        }

        fn ripple(&mut self, _: Point) {
            panic!("a scroll showed a click");
        }

        fn elapsed(&self) -> Duration {
            self.now
        }

        fn sleep(&mut self, time: Duration) {
            self.now += time;
        }
    }

    impl Desk {
        fn run(&mut self, req: &Value) -> Result<()> {
            let pointer = self.pointer.clone();
            match Scroll::parse(req)? {
                Scroll::Once { axis, distance } => pointer.scroll(axis, distance),
                Scroll::Flick(flick) => flick.run(&pointer, self),
            }
        }
    }

    fn events(req: Value) -> Vec<Event> {
        let mut d = desk();
        d.run(&req).unwrap();
        d.wire.events()
    }

    fn pixels_on(wanted: Axis, events: &[Event]) -> Vec<f64> {
        events
            .iter()
            .map(|event| match event {
                Scrolled(axis, Pixels(pixels)) if *axis == wanted => *pixels,
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_plain_scroll_is_one_vertical_wheel_event() {
        assert_eq!(events(json!({"notches": 3})), [Scrolled(Vertical, Notches(3))]);
        assert_eq!(events(json!({"notches": -3, "x": 5, "y": 6, "caption": "up"})), [Scrolled(Vertical, Notches(-3))]);
        assert_eq!(events(json!({"notches": 2000, "axis": null, "pixels": null, "flick": null, "duration": null})), [Scrolled(Vertical, Notches(2000))]);
    }

    #[test]
    fn a_plain_scroll_without_whole_notches_sends_nothing_and_is_no_error() {
        for req in [json!({}), json!({"notches": null}), json!({"notches": "3"}), json!({"notches": 2.5}), json!({"notches": 0})] {
            assert_eq!(events(req.clone()), [], "{req}");
        }
    }

    #[test]
    fn notches_scroll_along_the_named_axis() {
        assert_eq!(events(json!({"axis": "horizontal", "notches": 2})), [Scrolled(Horizontal, Notches(2))]);
        assert_eq!(events(json!({"axis": "horizontal", "notches": -2, "flick": false})), [Scrolled(Horizontal, Notches(-2))]);
        assert_eq!(events(json!({"axis": "vertical", "notches": 2})), [Scrolled(Vertical, Notches(2))]);
    }

    #[test]
    fn pixels_scroll_by_less_than_a_notch_in_both_directions() {
        assert_eq!(events(json!({"pixels": 40})), [Scrolled(Vertical, Pixels(40.0))]);
        assert_eq!(events(json!({"pixels": 0.5})), [Scrolled(Vertical, Pixels(0.5))]);
        assert_eq!(events(json!({"pixels": -7.25, "axis": "horizontal", "notches": null})), [Scrolled(Horizontal, Pixels(-7.25))]);
        assert_eq!(events(json!({"pixels": 0})), []);
    }

    #[test]
    fn pixels_finer_than_the_wire_are_rounded_to_it() {
        assert_eq!(events(json!({"pixels": 0.999})), [Scrolled(Vertical, Pixels(1.0))]);
        assert_eq!(events(json!({"pixels": 0.001})), []);
    }

    #[test]
    fn a_wrong_scroll_is_an_error_and_not_a_guess() {
        for wrong in [
            json!({"axis": "sideways", "notches": 1}),
            json!({"axis": "Vertical", "notches": 1}),
            json!({"axis": 1, "notches": 1}),
            json!({"axis": "horizontal"}),
            json!({"axis": "horizontal", "notches": 1001}),
            json!({"axis": "horizontal", "notches": -1001}),
            json!({"axis": "horizontal", "notches": 2.5}),
            json!({"axis": "horizontal", "notches": "2"}),
            json!({"pixels": 100_000.5}),
            json!({"pixels": -100_001}),
            json!({"pixels": "40"}),
            json!({"pixels": [40]}),
            json!({"pixels": 40, "notches": 1}),
            json!({"pixels": 40, "notches": 0}),
            json!({"pixels": 40, "flick": 1}),
            json!({"pixels": 40, "flick": "true"}),
            json!({"flick": true}),
            json!({"flick": false}),
            json!({"flick": true, "notches": 3}),
            json!({"flick": true, "notches": 3, "pixels": 40}),
            json!({"duration": 100}),
            json!({"notches": 3, "duration": 100}),
            json!({"pixels": 40, "duration": 100}),
            json!({"pixels": 40, "duration": 100, "flick": false}),
            json!({"pixels": 40, "flick": true, "duration": 10_001}),
            json!({"pixels": 40, "flick": true, "duration": -1}),
            json!({"pixels": 40, "flick": true, "duration": 0.5}),
            json!({"pixels": 40, "flick": true, "duration": "100"}),
        ] {
            assert!(Scroll::parse(&wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_wrong_value_is_named_with_what_it_should_be() {
        for (req, text) in [
            (json!({"axis": "sideways", "notches": 1}), r#""axis" is "sideways", not "vertical" or "horizontal""#),
            (json!({"axis": "vertical", "notches": 2.5}), r#""notches" is 2.5, not a whole number from -1000 to 1000"#),
            (json!({"pixels": 100_001}), r#""pixels" is 100001, not a number from -100000 to 100000"#),
            (json!({"pixels": 1, "flick": 1}), r#""flick" is 1, not true or false"#),
            (json!({"pixels": 1, "flick": true, "duration": 10_001}), r#""duration" is 10001, not a whole number from 0 to 10000"#),
        ] {
            assert_eq!(Scroll::parse(&req).err().unwrap().to_string(), text);
        }
    }

    #[test]
    fn a_scroll_at_the_limits_is_accepted() {
        for req in [
            json!({"axis": "vertical", "notches": 1000}),
            json!({"axis": "vertical", "notches": -1000}),
            json!({"pixels": 100_000}),
            json!({"pixels": -100_000}),
            json!({"pixels": 100_000, "flick": true, "duration": 10_000}),
            json!({"pixels": 100_000, "flick": true, "duration": 0}),
        ] {
            assert!(Scroll::parse(&req).is_ok(), "{req}");
        }
    }

    #[test]
    fn a_flick_starts_fast_decays_and_adds_up_to_its_pixels() {
        for (pixels, axis, name) in [(6000.0, Vertical, "vertical"), (-6000.0, Horizontal, "horizontal"), (1234.5, Horizontal, "horizontal")] {
            let mut d = desk();
            d.run(&json!({"pixels": pixels, "axis": name, "flick": true, "duration": 500})).unwrap();
            let steps = pixels_on(axis, &d.wire.events());
            assert_eq!(steps.len(), 50);
            assert_eq!(steps.iter().sum::<f64>(), pixels);
            assert!(steps.iter().all(|step| step.signum() == pixels.signum()), "{steps:?}");
            assert!(steps.windows(2).all(|pair| pair[1].abs() <= pair[0].abs()), "{steps:?}");
            assert!(steps[0].abs() >= 50.0 * steps[49].abs(), "{steps:?}");
            assert_eq!(d.now, Duration::from_millis(500));
        }
    }

    #[test]
    fn a_flick_follows_an_exponential_decay() {
        assert_eq!(pixels_on(Vertical, &events(json!({"pixels": 1000, "flick": true, "duration": 50}))), [636.41015625, 234.12109375, 86.12890625, 31.68359375, 11.65625]);
    }

    #[test]
    fn a_small_slow_flick_still_adds_up_and_takes_its_time() {
        let mut d = desk();
        d.run(&json!({"pixels": 0.5, "flick": true})).unwrap();
        let steps = pixels_on(Vertical, &d.wire.events());
        assert_eq!(steps.iter().sum::<f64>(), 0.5);
        assert!(steps.iter().all(|step| *step > 0.0), "{steps:?}");
        assert_eq!(d.now, Duration::from_millis(1000));
    }

    #[test]
    fn a_flick_takes_a_second_by_default() {
        for req in [json!({"pixels": 6000, "flick": true}), json!({"pixels": 6000, "flick": true, "duration": null})] {
            let mut d = desk();
            d.run(&req).unwrap();
            assert_eq!(d.now, Duration::from_millis(1000));
            assert_eq!(d.wire.events().len(), 100);
        }
    }

    #[test]
    fn a_flick_shorter_than_two_steps_is_one_event() {
        for (duration, pixels) in [(0, 300.5), (9, -300.5)] {
            let mut d = desk();
            d.run(&json!({"pixels": pixels, "flick": true, "duration": duration})).unwrap();
            assert_eq!(d.wire.events(), [Scrolled(Vertical, Pixels(pixels))]);
            assert_eq!(d.now, Duration::from_millis(duration));
        }
    }

    #[test]
    fn a_takeover_on_the_way_stops_a_flick_within_10_ms() {
        let mut d = desk();
        d.owner_returns_at = Duration::from_millis(45);
        let error = d.run(&json!({"pixels": 6000, "flick": true})).unwrap_err();
        assert_eq!(error.to_string(), "the owner is back");
        assert_eq!(d.wire.events().len(), 4);
        assert!(d.now <= Duration::from_millis(55), "{:?}", d.now);
    }

    #[test]
    fn a_flick_after_the_session_closed_is_an_error_that_sends_nothing() {
        let mut d = desk();
        d.pointer.close();
        assert!(d.run(&json!({"pixels": 6000, "flick": true})).is_err());
        assert_eq!(d.wire.events(), []);
    }

    #[test]
    fn captions_name_the_direction_and_the_amount() {
        for (req, caption) in [
            (json!({"notches": 3}), "scroll down 3"),
            (json!({"notches": -3}), "scroll up 3"),
            (json!({}), "scroll down 0"),
            (json!({"axis": "horizontal", "notches": 2}), "scroll right 2"),
            (json!({"axis": "horizontal", "notches": -2}), "scroll left 2"),
            (json!({"pixels": 40}), "scroll down 40 px"),
            (json!({"pixels": -39.6}), "scroll up 40 px"),
            (json!({"axis": "horizontal", "pixels": -1200, "flick": true}), "flick left 1200 px"),
            (json!({"pixels": 1200, "flick": true}), "flick down 1200 px"),
        ] {
            assert_eq!(Scroll::parse(&req).unwrap().caption(), caption);
        }
    }
}
