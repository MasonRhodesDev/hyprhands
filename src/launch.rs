use crate::hypr::Monitor;
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::ops::RangeInclusive;
use std::time::Duration;

const SIDE_PX: RangeInclusive<f64> = 1.0..=65535.0;
const FRAME_READ_EVERY: Duration = Duration::from_millis(50);
const SAME_FRAME_READS: u32 = 8;
const MOST_FRAME_READS: u32 = 40;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Floating {
    pub size: Option<(i64, i64)>,
    pub position: Option<(i64, i64)>,
}

impl Floating {
    pub fn parse(req: &Value, monitor: &Monitor) -> Result<Option<Self>> {
        let asked = match &req["floating"] {
            Value::Null => None,
            Value::Bool(floating) => Some(*floating),
            other => bail!("\"floating\" is {other}, not true or false"),
        };
        let size = whole_px_pair(req, "size", "[width, height]")?;
        if let Some((width, height)) = size
            && !(SIDE_PX.contains(&width) && SIDE_PX.contains(&height))
        {
            bail!("\"size\" is {}, but each side must be from {} to {} px", req["size"], SIDE_PX.start(), SIDE_PX.end());
        }
        let position = whole_px_pair(req, "position", "[x, y]")?;
        if let Some((x, y)) = position
            && !((0.0..monitor.width.floor()).contains(&x) && (0.0..monitor.height.floor()).contains(&y))
        {
            bail!("\"position\" is {}, which is outside the {}x{} px of {}", req["position"], monitor.width.floor(), monitor.height.floor(), monitor.name);
        }
        let placed = size.is_some() || position.is_some();
        if placed && asked == Some(false) {
            bail!("only a floating window takes a \"size\" or a \"position\", and \"floating\" is false");
        }
        let px = |(a, b): (f64, f64)| (a as i64, b as i64);
        Ok((placed || asked == Some(true)).then(|| Self { size: size.map(px), position: position.map(px) }))
    }
}

fn whole_px_pair(req: &Value, name: &str, shape: &str) -> Result<Option<(f64, f64)>> {
    let value = &req[name];
    if value.is_null() {
        return Ok(None);
    }
    let pair = match value.as_array().map(Vec::as_slice) {
        Some([a, b]) => a.as_f64().zip(b.as_f64()),
        _ => None,
    };
    let (a, b) = pair.ok_or_else(|| anyhow!("{name:?} is {value}, not {shape} in px"))?;
    Ok(Some((a.round(), b.round())))
}

pub fn with_settled_frame(mut read: impl FnMut() -> Option<Value>, mut sleep: impl FnMut(Duration)) -> Option<Value> {
    let mut window = read()?;
    let mut same = 0;
    for _ in 0..MOST_FRAME_READS {
        if same == SAME_FRAME_READS {
            break;
        }
        sleep(FRAME_READ_EVERY);
        let next = read()?;
        same = if next["frame"] == window["frame"] { same + 1 } else { 0 };
        window = next;
    }
    Some(window)
}

pub fn reply(address: &str, window: Option<&Value>, floating: Option<&Floating>) -> Value {
    let of_window = |key: &str| window.map_or(Value::Null, |w| w[key].clone());
    let mut reply = json!({"address": address, "pid": of_window("pid")});
    if floating.is_some() {
        reply["frame"] = of_window("frame");
    }
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(at: [i64; 2], mode: [i64; 2], scale: f64) -> Monitor {
        Monitor::from_json(&json!({"name": "DP-1", "id": 0, "x": at[0], "y": at[1], "width": mode[0], "height": mode[1], "scale": scale})).unwrap()
    }

    fn full_hd() -> Monitor {
        monitor([0, 0], [1920, 1080], 1.0)
    }

    fn parsed(req: Value) -> Option<Floating> {
        Floating::parse(&req, &full_hd()).unwrap()
    }

    fn refusal(req: &Value, monitor: &Monitor) -> String {
        Floating::parse(req, monitor).unwrap_err().to_string()
    }

    #[test]
    fn a_launch_that_asks_for_nothing_leaves_the_window_to_the_compositor() {
        for req in [json!({}), json!({"floating": null, "size": null, "position": null}), json!({"floating": false}), json!({"floating": false, "size": null})] {
            assert_eq!(parsed(req.clone()), None, "{req}");
        }
    }

    #[test]
    fn a_size_or_a_position_makes_the_window_float() {
        for (req, size, position) in [
            (json!({"floating": true}), None, None),
            (json!({"size": [800, 600]}), Some((800, 600)), None),
            (json!({"position": [10, 20]}), None, Some((10, 20))),
            (json!({"floating": true, "size": [800, 600], "position": [10, 20]}), Some((800, 600)), Some((10, 20))),
        ] {
            assert_eq!(parsed(req.clone()), Some(Floating { size, position }), "{req}");
        }
    }

    #[test]
    fn a_tiled_window_takes_no_size_and_no_position() {
        for req in [json!({"floating": false, "size": [800, 600]}), json!({"floating": false, "position": [10, 20]})] {
            assert!(refusal(&req, &full_hd()).contains("\"floating\" is false"), "{req}");
        }
    }

    #[test]
    fn fractions_round_to_whole_px() {
        assert_eq!(parsed(json!({"size": [799.5, 600.4], "position": [-0.4, 20.6]})), Some(Floating { size: Some((800, 600)), position: Some((0, 21)) }));
    }

    #[test]
    fn a_side_is_from_1_to_65535_px() {
        assert!(parsed(json!({"size": [1, 65535]})).is_some());
        for size in [json!([0, 600]), json!([800, 0]), json!([0.4, 600]), json!([-800, 600]), json!([65536, 600]), json!([800, 1e300])] {
            assert!(refusal(&json!({"size": size}), &full_hd()).contains("from 1 to 65535"), "{size}");
        }
    }

    #[test]
    fn a_position_counts_from_the_top_left_of_the_driven_monitor_and_lies_on_it() {
        for monitor in [full_hd(), monitor([1920, 360], [1920, 1080], 1.0), monitor([-1920, -1080], [3840, 2160], 2.0)] {
            for position in [[0, 0], [1919, 1079]] {
                assert!(Floating::parse(&json!({"position": position}), &monitor).is_ok(), "{position:?}");
            }
            for position in [json!([1920, 0]), json!([0, 1080]), json!([-1, 0]), json!([0, -1]), json!([1919.5, 0]), json!([1e300, 0])] {
                let error = refusal(&json!({"position": position}), &monitor);
                assert!(error.contains("DP-1") && error.contains("1920x1080"), "{position}: {error}");
            }
        }
    }

    #[test]
    fn a_position_on_the_cut_px_of_a_fractional_monitor_is_off_it() {
        let logical_1706_67_by_1066_67 = monitor([0, 0], [2560, 1600], 1.5);
        assert!(Floating::parse(&json!({"position": [1705, 1065]}), &logical_1706_67_by_1066_67).is_ok());
        for position in [[1706, 0], [0, 1066]] {
            assert!(refusal(&json!({"position": position}), &logical_1706_67_by_1066_67).contains("1706x1066"), "{position:?}");
        }
    }

    #[test]
    fn a_wrong_type_or_length_is_an_error_that_names_the_argument() {
        for floating in [json!("true"), json!(1), json!([true])] {
            assert!(refusal(&json!({"floating": floating}), &full_hd()).contains("\"floating\""), "{floating}");
        }
        for name in ["size", "position"] {
            for wrong in [json!("800x600"), json!(800), json!([]), json!([800]), json!([1, 2, 3]), json!(["800", "600"]), json!([800, null]), json!([f64::NAN, 1]), json!({"width": 1})] {
                assert!(refusal(&json!({name: wrong}), &full_hd()).contains(&format!("{name:?}")), "{name}: {wrong}");
            }
        }
    }

    fn settled(frame_at: impl Fn(u32) -> Option<i64>) -> (Option<Value>, u32) {
        let mut reads = 0;
        let mut slept = Duration::ZERO;
        let window = with_settled_frame(
            || {
                reads += 1;
                frame_at(reads - 1).map(|width| json!({"frame": [0, 0, width, 100]}))
            },
            |time| slept += time,
        );
        assert_eq!(slept, FRAME_READ_EVERY * (reads - 1));
        (window.map(|w| w["frame"][2].clone()), reads)
    }

    #[test]
    fn a_frame_that_stays_the_same_is_settled() {
        assert_eq!(settled(|_| Some(200)), (Some(json!(200)), 1 + SAME_FRAME_READS));
    }

    #[test]
    fn a_frame_that_the_app_refuses_after_the_open_is_read_again() {
        for refused_at in 1..=SAME_FRAME_READS {
            assert_eq!(settled(|read| Some(if read < refused_at { 200 } else { 800 })), (Some(json!(800)), 1 + refused_at + SAME_FRAME_READS));
        }
    }

    #[test]
    fn a_frame_that_never_settles_is_the_last_one_read() {
        assert_eq!(settled(|read| Some(read.into())), (Some(json!(MOST_FRAME_READS)), 1 + MOST_FRAME_READS));
    }

    #[test]
    fn a_window_that_closes_before_its_frame_settles_is_gone() {
        assert_eq!(settled(|_| None), (None, 1));
        assert_eq!(settled(|read| (read < 3).then_some(200)), (None, 4));
    }

    const FLOATING: Floating = Floating { size: None, position: None };

    #[test]
    fn a_launch_replies_the_pid_and_the_frame_only_when_it_was_asked_to_place_the_window() {
        let window = json!({"address": "0xa", "class": "foot", "pid": 42, "frame": [10.0, 20.0, 800, 600]});
        assert_eq!(reply("0xa", Some(&window), None), json!({"address": "0xa", "pid": 42}));
        assert_eq!(reply("0xa", Some(&window), Some(&FLOATING)), json!({"address": "0xa", "pid": 42, "frame": [10.0, 20.0, 800, 600]}));
    }

    #[test]
    fn a_window_that_is_already_gone_has_no_pid_and_no_frame() {
        assert_eq!(reply("0xa", None, None), json!({"address": "0xa", "pid": null}));
        assert_eq!(reply("0xa", None, Some(&FLOATING)), json!({"address": "0xa", "pid": null, "frame": null}));
    }
}
