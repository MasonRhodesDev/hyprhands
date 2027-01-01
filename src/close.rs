use crate::window::address;
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Close<'a> {
    pub address: &'a str,
    pub force: bool,
}

impl<'a> Close<'a> {
    pub fn parse(req: &'a Value) -> Result<Self> {
        let address = address(req)?.ok_or_else(|| anyhow!("missing \"address\" of the window to close"))?;
        let force = match &req["force"] {
            Value::Null => false,
            Value::Bool(force) => *force,
            other => bail!("\"force\" is {other}, not true or false"),
        };
        Ok(Self { address, force })
    }

    pub fn check(self, clients: &Value) -> Result<()> {
        let Self { address, force } = self;
        let window = self.window(clients).ok_or_else(|| anyhow!("no window {address}"))?;
        if !force {
            return Ok(());
        }
        let pid = window["pid"].as_i64().filter(|pid| *pid > 1).ok_or_else(|| anyhow!("window {address} cannot be forced to close because its pid is {}", window["pid"]))?;
        let others: Vec<&str> = windows(clients).filter(|w| w["pid"] == pid && w["address"] != address).filter_map(|w| w["address"].as_str()).collect();
        if !others.is_empty() {
            bail!("window {address} cannot be forced to close because that would end process {pid}, which also has {}", others.join(", "));
        }
        Ok(())
    }

    pub fn is_done(self, clients: &Value) -> bool {
        self.window(clients).is_none()
    }

    pub fn still_open(self) -> Value {
        let note = if self.force {
            "its process was killed, but the window is still open"
        } else {
            "the window is still open. Its app may be asking to save, or may not answer. \"force\" ends its process"
        };
        json!({"closed": false, "note": note})
    }

    fn window(self, clients: &Value) -> Option<&Value> {
        windows(clients).find(|w| w["address"] == self.address)
    }
}

fn windows(clients: &Value) -> impl Iterator<Item = &Value> {
    clients.as_array().into_iter().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clients() -> Value {
        json!([
            {"address": "0xa", "pid": 100},
            {"address": "0xab", "pid": 200},
            {"address": "0xb", "pid": 300},
            {"address": "0xc", "pid": 300},
            {"address": "0xd", "pid": 300},
        ])
    }

    fn refusal(address: &str, force: bool, clients: &Value) -> String {
        Close { address, force }.check(clients).unwrap_err().to_string()
    }

    #[test]
    fn a_close_names_its_window_and_is_gentle_unless_forced() {
        for (req, force) in [
            (json!({"address": "0xa"}), false),
            (json!({"address": "0xa", "force": null}), false),
            (json!({"address": "0xa", "force": false}), false),
            (json!({"address": "0xa", "force": true}), true),
        ] {
            assert_eq!(Close::parse(&req).unwrap(), Close { address: "0xa", force }, "{req}");
        }
    }

    #[test]
    fn a_close_without_a_window_or_with_an_unclear_force_is_an_error() {
        for (req, argument) in [
            (json!({}), "address"),
            (json!({"address": null, "force": true}), "address"),
            (json!({"address": 10}), "address"),
            (json!({"address": "0xa", "force": "false"}), "force"),
            (json!({"address": "0xa", "force": 1}), "force"),
        ] {
            assert!(Close::parse(&req).unwrap_err().to_string().contains(argument), "{req}");
        }
    }

    #[test]
    fn only_the_exact_address_of_an_open_window_is_closed() {
        for force in [false, true] {
            assert!(Close { address: "0xa", force }.check(&clients()).is_ok());
            for address in ["", "0x", "a", "0xA", "0xa ", "0xabc", "0xdead", "class:foot"] {
                assert_eq!(refusal(address, force, &clients()), format!("no window {address}"));
            }
            assert_eq!(refusal("0xa", force, &json!([])), "no window 0xa");
        }
    }

    #[test]
    fn a_window_that_shares_its_process_is_closed_but_never_forced() {
        assert!(Close { address: "0xc", force: false }.check(&clients()).is_ok());
        let error = refusal("0xc", true, &clients());
        assert!(error.contains("process 300") && error.ends_with("0xb, 0xd"), "{error}");
    }

    #[test]
    fn a_window_without_a_process_of_its_own_is_never_forced() {
        for pid in [json!(1), json!(0), json!(-1), json!(-300), json!(null), json!("100"), json!(100.5)] {
            let clients = json!([{"address": "0xa", "pid": pid}]);
            assert!(Close { address: "0xa", force: false }.check(&clients).is_ok(), "{pid}");
            assert!(refusal("0xa", true, &clients).contains(&format!("its pid is {pid}")), "{pid}");
        }
        assert!(refusal("0xa", true, &json!([{"address": "0xa"}])).contains("its pid is null"));
    }

    #[test]
    fn a_close_is_done_when_its_window_is_gone_whatever_else_is_open() {
        assert!(!Close { address: "0xa", force: false }.is_done(&clients()));
        assert!(Close { address: "0xe", force: false }.is_done(&clients()));
        assert!(Close { address: "0xa", force: false }.is_done(&json!([])));
    }

    #[test]
    fn a_window_that_stays_open_is_reported_and_only_a_gentle_close_suggests_force() {
        for force in [false, true] {
            let reply = Close { address: "0xa", force }.still_open();
            assert_eq!(reply["closed"], false);
            assert_eq!(reply["note"].as_str().unwrap().contains("\"force\""), !force);
        }
    }
}
