use crate::drag::Point;
use crate::hypr::{Monitor, num};
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
#[serde(into = "[f64; 4]")]
pub struct Rect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl From<Rect> for [f64; 4] {
    fn from(r: Rect) -> Self {
        [r.x, r.y, r.width, r.height]
    }
}

impl Rect {
    pub fn px(self) -> (i32, i32, i32, i32) {
        (self.x as i32, self.y as i32, self.width as i32, self.height as i32)
    }

    fn clipped_to(self, monitor: &Monitor) -> Option<Self> {
        let (left, right) = (self.x.max(0.0).ceil(), (self.x + self.width).min(monitor.width).floor());
        let (top, bottom) = (self.y.max(0.0).ceil(), (self.y + self.height).min(monitor.height).floor());
        (left < right && top < bottom).then(|| Self { x: left, y: top, width: right - left, height: bottom - top })
    }

    fn contains(self, (x, y): Point) -> bool {
        (self.x..self.x + self.width).contains(&x) && (self.y..self.y + self.height).contains(&y)
    }

    fn last_px(self) -> Point {
        (self.x + self.width - 1.0, self.y + self.height - 1.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    pub frame: Rect,
    pub visible: Rect,
}

impl Placement {
    pub fn find(clients: &Value, monitor: &Monitor, address: &str) -> Result<Self> {
        let window = clients.as_array().into_iter().flatten().find(|c| c["address"] == address).ok_or_else(|| anyhow!("no window {address}"))?;
        if window["hidden"].as_bool().unwrap_or(false) {
            bail!("window {address} is hidden: it is an inactive tab of its group");
        }
        if !window["mapped"].as_bool().unwrap_or(true) {
            bail!("window {address} is not mapped");
        }
        if !window["workspace"]["name"].as_str().is_some_and(|name| monitor.shows(name)) {
            bail!("window {address} is on workspace {}, which {} does not show now", window["workspace"]["name"], monitor.name);
        }
        let (at, size) = (&window["at"], &window["size"]);
        let frame = Rect { x: num(&at[0])? - monitor.x, y: num(&at[1])? - monitor.y, width: num(&size[0])?, height: num(&size[1])? };
        let visible = frame.clipped_to(monitor).ok_or_else(|| anyhow!("no part of window {address} is on {}", monitor.name))?;
        Ok(Self { frame, visible })
    }

    pub fn to_monitor(self, req: &Value) -> Result<Value> {
        let mut req = req.clone();
        if let Some(at) = point(&req["x"], &req["y"]) {
            let (x, y) = self.point_to_monitor(at)?;
            req["x"] = x.into();
            req["y"] = y.into();
        }
        for end in ["from", "to"] {
            if let Some([x, y]) = req[end].as_array().map(Vec::as_slice)
                && let Some(at) = point(x, y)
            {
                req[end] = json!(self.point_to_monitor(at)?);
            }
        }
        Ok(req)
    }

    fn point_to_monitor(self, (x, y): Point) -> Result<Point> {
        let Self { frame, visible } = self;
        let (on_x, on_y) = (frame.x + x, frame.y + y);
        if !visible.contains((on_x, on_y)) {
            bail!("{x}, {y} is outside the visible part of the {}x{} window", frame.width, frame.height);
        }
        let (last_x, last_y) = visible.last_px();
        Ok((on_x.min(last_x), on_y.min(last_y)))
    }
}

pub fn has_a_point(req: &Value) -> bool {
    ["x", "y", "from", "to"].iter().any(|key| !req[*key].is_null())
}

fn point(x: &Value, y: &Value) -> Option<Point> {
    x.as_f64().zip(y.as_f64())
}

pub fn agents<'a>(clients: &'a Value, monitor: &Monitor, claimed: Option<&str>) -> Option<&'a Value> {
    let shown = || clients.as_array().into_iter().flatten().filter(|c| c["workspace"]["name"].as_str().is_some_and(|name| monitor.shows(name)));
    shown().find(|c| claimed.is_some_and(|address| c["address"] == address)).or_else(|| {
        shown()
            .filter(|c| c["mapped"].as_bool().unwrap_or(true) && !c["hidden"].as_bool().unwrap_or(false))
            .min_by_key(|c| c["focusHistoryID"].as_i64().unwrap_or(i64::MAX))
    })
}

#[derive(Debug, PartialEq)]
pub enum Origin<'a> {
    Monitor,
    Window { address: Option<&'a str> },
}

impl<'a> Origin<'a> {
    pub fn parse(req: &'a Value) -> Result<Self> {
        let in_window = match &req["origin"] {
            Value::Null => false,
            name if name == "monitor" => false,
            name if name == "window" => true,
            other => bail!("\"origin\" is {other}, not \"monitor\" or \"window\""),
        };
        match (in_window, address(req)?) {
            (true, address) => Ok(Self::Window { address }),
            (false, None) => Ok(Self::Monitor),
            (false, Some(_)) => bail!("a point in the window with an \"address\" needs \"origin\": \"window\""),
        }
    }
}

pub fn address(req: &Value) -> Result<Option<&str>> {
    match &req["address"] {
        Value::Null => Ok(None),
        Value::String(address) => Ok(Some(address)),
        other => bail!("\"address\" is {other}, not a string"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normal(id: i64, name: &str) -> Value {
        json!({"address": name, "id": id, "type": "normal", "name": name})
    }

    fn magic() -> Value {
        json!({"address": "special:magic", "type": "special", "name": "special:magic"})
    }

    fn none_open() -> Value {
        json!({"address": "", "type": "", "name": ""})
    }

    fn monitor_showing(active: Value, special: Value, at: [i64; 2], mode: [i64; 2], scale: f64) -> Monitor {
        Monitor::from_json(&json!({
            "name": "DP-1", "id": 0, "x": at[0], "y": at[1], "width": mode[0], "height": mode[1], "scale": scale,
            "activeWorkspace": active, "specialWorkspace": special, "focused": true
        }))
        .unwrap()
    }

    fn monitor(at: [i64; 2], mode: [i64; 2], scale: f64) -> Monitor {
        monitor_showing(normal(1, "1"), none_open(), at, mode, scale)
    }

    fn full_hd() -> Monitor {
        monitor([0, 0], [1920, 1080], 1.0)
    }

    fn client(at: [i64; 2], size: [i64; 2]) -> Value {
        json!({"address": "0xa", "mapped": true, "hidden": false, "at": at, "size": size, "workspace": normal(1, "1")})
    }

    fn client_with(key: &str, value: Value) -> Value {
        let mut c = client([100, 200], [800, 600]);
        c[key] = value;
        c
    }

    fn placed(c: Value, monitor: &Monitor) -> Result<Placement> {
        Placement::find(&json!([client_with("address", json!("0xb")), c]), monitor, "0xa")
    }

    fn boxes(c: Value, monitor: &Monitor) -> [[f64; 4]; 2] {
        let Placement { frame, visible } = placed(c, monitor).unwrap();
        [frame.into(), visible.into()]
    }

    fn refusal(c: Value, monitor: &Monitor) -> String {
        placed(c, monitor).unwrap_err().to_string()
    }

    #[test]
    fn a_window_is_measured_from_the_top_left_of_its_monitor() {
        let whole = [100.0, 200.0, 800.0, 600.0];
        assert_eq!(boxes(client([100, 200], [800, 600]), &full_hd()), [whole, whole]);
        assert_eq!(boxes(client([2020, 560], [800, 600]), &monitor([1920, 360], [1920, 1080], 1.0)), [whole, whole]);
        assert_eq!(boxes(client([-1820, -880], [800, 600]), &monitor([-1920, -1080], [1920, 1080], 1.0)), [whole, whole]);
    }

    #[test]
    fn a_window_across_an_edge_is_visible_up_to_that_edge() {
        let right_of_another = monitor([1920, 0], [1920, 1080], 1.0);
        for (at, size, frame, visible) in [
            ([1820, 200], [800, 600], [-100.0, 200.0, 800.0, 600.0], [0.0, 200.0, 700.0, 600.0]),
            ([2020, -50], [800, 600], [100.0, -50.0, 800.0, 600.0], [100.0, 0.0, 800.0, 550.0]),
            ([3740, 200], [800, 600], [1820.0, 200.0, 800.0, 600.0], [1820.0, 200.0, 100.0, 600.0]),
            ([2020, 1000], [800, 600], [100.0, 1000.0, 800.0, 600.0], [100.0, 1000.0, 800.0, 80.0]),
            ([1910, -10], [1940, 1100], [-10.0, -10.0, 1940.0, 1100.0], [0.0, 0.0, 1920.0, 1080.0]),
        ] {
            assert_eq!(boxes(client(at, size), &right_of_another), [frame, visible], "{at:?}");
        }
    }

    #[test]
    fn a_fractional_monitor_shows_only_its_whole_px() {
        let logical_1706_67_by_1066_67 = monitor([0, 0], [2560, 1600], 1.5);
        assert_eq!(boxes(client([0, 0], [1707, 1067]), &logical_1706_67_by_1066_67), [[0.0, 0.0, 1707.0, 1067.0], [0.0, 0.0, 1706.0, 1066.0]]);
        assert!(placed(client([1706, 0], [100, 100]), &logical_1706_67_by_1066_67).is_err());
    }

    #[test]
    fn a_window_that_cannot_be_seen_is_refused_with_its_address_and_the_reason() {
        for (c, reason) in [
            (client_with("address", json!("0xc")), "no window"),
            (client_with("hidden", json!(true)), "hidden"),
            (client_with("mapped", json!(false)), "not mapped"),
            (client_with("workspace", normal(5, "mail")), "workspace \"mail\""),
            (client([1920, 0], [800, 600]), "no part"),
            (client([-800, 0], [800, 600]), "no part"),
            (client([0, 1080], [800, 600]), "no part"),
            (client([0, -600], [800, 600]), "no part"),
        ] {
            let error = refusal(c, &full_hd());
            assert!(error.contains("0xa") && error.contains(reason), "{error:?} does not say {reason:?}");
        }
    }

    #[test]
    fn a_special_workspace_shows_its_windows_only_while_it_is_open() {
        let open = monitor_showing(normal(1, "1"), magic(), [0, 0], [1920, 1080], 1.0);
        assert!(placed(client_with("workspace", magic()), &open).is_ok());
        assert!(placed(client([100, 200], [800, 600]), &open).is_ok());
        assert!(refusal(client_with("workspace", magic()), &full_hd()).contains("special:magic"));
    }

    #[test]
    fn a_workspace_without_a_name_is_never_the_one_shown() {
        let nameless = monitor_showing(json!({}), Value::Null, [0, 0], [1920, 1080], 1.0);
        for monitor in [full_hd(), nameless] {
            for workspace in [none_open(), json!({"id": 1}), json!({"name": null}), Value::Null] {
                assert!(placed(client_with("workspace", workspace.clone()), &monitor).is_err(), "{workspace}");
            }
        }
    }

    fn open_window(address: &str, workspace: Value, focused: i64) -> Value {
        json!({"address": address, "mapped": true, "hidden": false, "workspace": workspace, "focusHistoryID": focused})
    }

    fn picked(clients: &Value, monitor: &Monitor, claimed: Option<&str>) -> Option<String> {
        agents(clients, monitor, claimed).map(|c| c["address"].as_str().unwrap().to_owned())
    }

    #[test]
    fn the_agent_keeps_the_window_it_chose_while_the_monitor_shows_it() {
        let clients = json!([open_window("0xa", normal(1, "1"), 1), open_window("0xb", normal(1, "1"), 0), open_window("0xc", magic(), 2), open_window("0xd", normal(5, "mail"), 3)]);
        let open = monitor_showing(normal(1, "1"), magic(), [0, 0], [1920, 1080], 1.0);
        assert_eq!(picked(&clients, &open, Some("0xa")).as_deref(), Some("0xa"));
        assert_eq!(picked(&clients, &open, Some("0xc")).as_deref(), Some("0xc"));
        assert_eq!(picked(&clients, &full_hd(), Some("0xc")).as_deref(), Some("0xb"));
        assert_eq!(picked(&clients, &open, Some("0xd")).as_deref(), Some("0xb"));
    }

    #[test]
    fn without_a_choice_the_agent_gets_the_last_focused_window_that_can_be_seen() {
        let mut tab = open_window("0xa", normal(1, "1"), 0);
        tab["hidden"] = json!(true);
        let clients = json!([tab, open_window("0xb", magic(), 1), open_window("0xc", normal(1, "1"), 3), open_window("0xd", normal(1, "1"), 2)]);
        assert_eq!(picked(&clients, &full_hd(), None).as_deref(), Some("0xd"));
        assert_eq!(picked(&clients, &monitor_showing(normal(1, "1"), magic(), [0, 0], [1920, 1080], 1.0), None).as_deref(), Some("0xb"));
        assert_eq!(picked(&json!([]), &full_hd(), None), None);
    }

    #[test]
    fn a_request_has_a_point_when_it_names_any_part_of_one() {
        for req in [json!({"x": 1}), json!({"y": "2"}), json!({"from": [1, 2]}), json!({"to": []})] {
            assert!(has_a_point(&req), "{req}");
        }
        assert!(!has_a_point(&json!({"op": "up", "origin": "window", "x": null})));
    }

    #[test]
    fn a_box_is_sent_as_x_y_width_height() {
        let visible = placed(client([-100, 200], [800, 600]), &full_hd()).unwrap().visible;
        assert_eq!(json!(visible), json!([0.0, 200.0, 700.0, 600.0]));
        assert_eq!(visible.px(), (0, 200, 700, 600));
    }

    fn translated(c: Value, req: Value) -> Result<Value> {
        placed(c, &monitor([1920, 0], [1920, 1080], 1.0)).unwrap().to_monitor(&req)
    }

    fn whole() -> Value {
        client([2020, 200], [800, 600])
    }

    fn cut_on_the_left() -> Value {
        client([1820, 200], [800, 600])
    }

    #[test]
    fn points_in_a_window_become_points_on_the_monitor() {
        let click = translated(whole(), json!({"op": "click", "x": 10, "y": 20.5, "button": "right"})).unwrap();
        assert_eq!(click, json!({"op": "click", "x": 110.0, "y": 220.5, "button": "right"}));
        let drag = translated(whole(), json!({"op": "drag", "from": [0, 0], "to": [799, 599], "steps": 4})).unwrap();
        assert_eq!(drag, json!({"op": "drag", "from": [100.0, 200.0], "to": [899.0, 799.0], "steps": 4}));
        let cut = translated(cut_on_the_left(), json!({"x": 100, "y": 0})).unwrap();
        assert_eq!(cut, json!({"x": 0.0, "y": 200.0}));
    }

    #[test]
    fn a_point_outside_the_visible_part_is_refused_with_the_window_size() {
        for (c, x, y) in [(whole(), -1, 20), (whole(), 800, 20), (whole(), 10, -1), (whole(), 10, 600), (cut_on_the_left(), 99, 20)] {
            for req in [json!({"x": x, "y": y}), json!({"from": [x, y], "to": [400, 300]}), json!({"from": [400, 300], "to": [x, y]})] {
                let error = translated(c.clone(), req.clone()).unwrap_err().to_string();
                assert!(error.contains(&format!("{x}, {y}")) && error.contains("800x600"), "{req}: {error}");
            }
        }
    }

    #[test]
    fn a_point_in_the_last_half_px_does_not_round_out_of_the_window() {
        let edge = translated(whole(), json!({"x": 799.5, "y": 599.75})).unwrap();
        assert_eq!((edge["x"].as_f64().unwrap().round(), edge["y"].as_f64().unwrap().round()), (899.0, 799.0));
    }

    #[test]
    fn missing_and_malformed_points_are_left_for_the_op_to_report() {
        for req in [
            json!({"op": "up"}),
            json!({"x": 10}),
            json!({"x": "10", "y": 20}),
            json!({"x": null, "y": null}),
            json!({"from": [10], "to": "there"}),
            json!({"from": [1, 2, 3], "to": [1, null]}),
        ] {
            assert_eq!(translated(whole(), req.clone()).unwrap(), req);
        }
    }

    #[test]
    fn points_count_from_the_monitor_unless_the_request_says_window() {
        for (req, origin) in [
            (json!({}), Origin::Monitor),
            (json!({"origin": null, "address": null}), Origin::Monitor),
            (json!({"origin": "monitor"}), Origin::Monitor),
            (json!({"origin": "window"}), Origin::Window { address: None }),
            (json!({"origin": "window", "address": "0xa"}), Origin::Window { address: Some("0xa") }),
        ] {
            assert_eq!(Origin::parse(&req).unwrap(), origin, "{req}");
        }
    }

    #[test]
    fn an_unknown_origin_or_an_address_that_would_be_ignored_is_an_error() {
        for wrong in [
            json!({"origin": "screen"}),
            json!({"origin": 1}),
            json!({"address": "0xa"}),
            json!({"origin": "monitor", "address": "0xa"}),
            json!({"origin": "window", "address": 10}),
        ] {
            assert!(Origin::parse(&wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn an_address_is_a_string_or_absent() {
        assert_eq!(address(&json!({})).unwrap(), None);
        assert_eq!(address(&json!({"address": null})).unwrap(), None);
        assert_eq!(address(&json!({"address": "0xa"})).unwrap(), Some("0xa"));
        assert!(address(&json!({"address": 10})).is_err());
    }
}
