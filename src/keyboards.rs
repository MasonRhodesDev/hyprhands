use crate::takeover::Takeover;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const DEVICES: &str = "/proc/bus/input/devices";
const RESCAN: Duration = Duration::from_secs(2);
const EV_KEY: u16 = 0x01;
const PRESSED: i32 = 1;
const EVENT_SIZE: usize = 2 * size_of::<usize>() + 8;
const LETTER_KEYS: [usize; 4] = [16, 30, 44, 57];

#[derive(Clone, Debug, PartialEq)]
pub struct Keyboard {
    pub name: String,
    pub node: PathBuf,
    pub virtual_device: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Press {
    pub device: String,
    pub virtual_device: bool,
}

pub trait KeySource {
    fn wait(&mut self, timeout: Duration) -> Vec<Press>;
    fn readable(&self) -> usize;
}

pub fn pump(
    source: &mut impl KeySource,
    seat: &Mutex<Takeover>,
    timeout: Duration,
) -> Option<String> {
    let presses = source.wait(timeout);
    let mut t = seat.lock().unwrap();
    for p in &presses {
        t.key_pressed(p, Instant::now());
    }
    t.reason().map(str::to_owned)
}

pub fn keyboards(listing: &str) -> Vec<Keyboard> {
    listing.split("\n\n").filter_map(keyboard).collect()
}

fn keyboard(block: &str) -> Option<Keyboard> {
    let field = |prefix: &str| {
        block
            .lines()
            .find_map(|l| l.strip_prefix(prefix))
            .map(str::trim)
    };
    let name = field("N: Name=")?.trim_matches('"').to_owned();
    let event = field("H: Handlers=")?
        .split_whitespace()
        .find(|h| h.starts_with("event"))?;
    let keys = bits(field("B: KEY=")?);
    if !LETTER_KEYS
        .iter()
        .all(|&k| keys.get(k / 64).is_some_and(|w| w >> (k % 64) & 1 == 1))
    {
        return None;
    }
    Some(Keyboard {
        name,
        node: PathBuf::from("/dev/input").join(event),
        virtual_device: field("S: Sysfs=").is_some_and(|s| s.starts_with("/devices/virtual/")),
    })
}

fn bits(hex_words: &str) -> Vec<u64> {
    hex_words
        .split_whitespace()
        .rev()
        .map(|w| u64::from_str_radix(w, 16).unwrap_or(0))
        .collect()
}

pub fn presses(events: &[u8]) -> usize {
    events
        .chunks_exact(EVENT_SIZE)
        .filter(|e| {
            let at = EVENT_SIZE - 8;
            let kind = u16::from_ne_bytes([e[at], e[at + 1]]);
            let value = i32::from_ne_bytes([e[at + 4], e[at + 5], e[at + 6], e[at + 7]]);
            kind == EV_KEY && value == PRESSED
        })
        .count()
}

struct Node {
    keyboard: Keyboard,
    file: File,
    pending: Vec<u8>,
}

#[derive(Default)]
pub struct Evdev {
    nodes: Vec<Node>,
    scanned: Option<Instant>,
}

impl Evdev {
    pub fn open() -> Self {
        let mut e = Self::default();
        e.rescan();
        e
    }

    fn rescan(&mut self) {
        self.scanned = Some(Instant::now());
        let listing = std::fs::read_to_string(DEVICES).unwrap_or_default();
        for keyboard in keyboards(&listing) {
            if self.nodes.iter().any(|n| n.keyboard.node == keyboard.node) {
                continue;
            }
            let opened = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
                .open(&keyboard.node);
            if let Ok(file) = opened {
                self.nodes.push(Node {
                    keyboard,
                    file,
                    pending: Vec::new(),
                });
            }
        }
    }

    fn drain(node: &mut Node) -> Result<usize, ()> {
        let mut buf = [0u8; EVENT_SIZE * 64];
        let mut count = 0;
        loop {
            match node.file.read(&mut buf) {
                Ok(0) => return Err(()),
                Ok(n) => {
                    node.pending.extend_from_slice(&buf[..n]);
                    let whole = node.pending.len() / EVENT_SIZE * EVENT_SIZE;
                    count += presses(&node.pending[..whole]);
                    node.pending.drain(..whole);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(count),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Err(()),
            }
        }
    }
}

impl KeySource for Evdev {
    fn wait(&mut self, timeout: Duration) -> Vec<Press> {
        if self.scanned.is_none_or(|s| s.elapsed() >= RESCAN) {
            self.rescan();
        }
        if self.nodes.is_empty() {
            std::thread::sleep(timeout);
            return vec![];
        }
        let ready: Vec<PollFlags> = {
            let mut fds: Vec<PollFd> = self
                .nodes
                .iter()
                .map(|n| PollFd::new(&n.file, PollFlags::IN))
                .collect();
            let limit = Timespec::try_from(timeout).unwrap_or(Timespec {
                tv_sec: 0,
                tv_nsec: 100_000_000,
            });
            if poll(&mut fds, Some(&limit)).is_err() {
                return vec![];
            }
            fds.iter().map(PollFd::revents).collect()
        };
        let mut out = Vec::new();
        let mut gone = Vec::new();
        for (i, flags) in ready.into_iter().enumerate() {
            if flags.is_empty() {
                continue;
            }
            let node = &mut self.nodes[i];
            match Self::drain(node) {
                Ok(n) => out.extend(std::iter::repeat_n(
                    Press {
                        device: node.keyboard.name.clone(),
                        virtual_device: node.keyboard.virtual_device,
                    },
                    n,
                )),
                Err(()) => gone.push(i),
            }
            if flags.intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL)
                && !gone.contains(&i)
            {
                gone.push(i);
            }
        }
        for i in gone.into_iter().rev() {
            self.nodes.remove(i);
        }
        out
    }

    fn readable(&self) -> usize {
        self.nodes.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::takeover::SETTLE;

    const LISTING: &str = "\
I: Bus=0019 Vendor=0000 Product=0001 Version=0000
N: Name=\"Power Button\"
P: Phys=PNP0C0C/button/input0
S: Sysfs=/devices/LNXSYSTM:00/LNXPWRBN:00/input/input0
H: Handlers=kbd event0
B: EV=3
B: KEY=10000000000000 0

I: Bus=0003 Vendor=1234 Product=5678 Version=0111
N: Name=\"Example USB Keyboard\"
P: Phys=usb-0000:00:14.0-1/input0
S: Sysfs=/devices/pci0000:00/0000:00:14.0/usb1/1-1/1-1:1.0/input/input3
H: Handlers=sysrq kbd leds event3
B: EV=120013
B: KEY=1000000000007 ff9f207ac14057ff febeffdfffefffff fffffffffffffffe

I: Bus=0003 Vendor=1234 Product=9abc Version=0111
N: Name=\"Example USB Mouse\"
S: Sysfs=/devices/pci0000:00/0000:00:14.0/usb1/1-2/1-2:1.0/input/input4
H: Handlers=mouse0 event4
B: EV=17
B: KEY=1f0000 0 0 0 0

I: Bus=0006 Vendor=0fac Product=0ade Version=0001
N: Name=\"example remapper virtual keyboard\"
S: Sysfs=/devices/virtual/input/input9
H: Handlers=sysrq kbd event9
B: EV=120013
B: KEY=1000000000007 ff9f207ac14057ff febeffdfffefffff fffffffffffffffe
";

    fn event(kind: u16, code: u16, value: i32) -> Vec<u8> {
        let mut e = vec![0u8; EVENT_SIZE - 8];
        e.extend(kind.to_ne_bytes());
        e.extend(code.to_ne_bytes());
        e.extend(value.to_ne_bytes());
        e
    }

    struct Scripted(Vec<Vec<Press>>);

    impl KeySource for Scripted {
        fn wait(&mut self, _: Duration) -> Vec<Press> {
            if self.0.is_empty() {
                vec![]
            } else {
                self.0.remove(0)
            }
        }
        fn readable(&self) -> usize {
            1
        }
    }

    fn physical() -> Press {
        Press {
            device: "Example USB Keyboard".into(),
            virtual_device: false,
        }
    }

    fn remapped() -> Press {
        Press {
            device: "example remapper virtual keyboard".into(),
            virtual_device: true,
        }
    }

    fn seat() -> Mutex<Takeover> {
        let mut t = Takeover::new(64.0, None);
        t.baseline((500.0, 500.0));
        Mutex::new(t)
    }

    #[test]
    fn only_devices_with_letter_keys_are_keyboards() {
        let found = keyboards(LISTING);
        assert_eq!(
            found.iter().map(|k| k.name.as_str()).collect::<Vec<_>>(),
            ["Example USB Keyboard", "example remapper virtual keyboard"]
        );
        assert_eq!(found[0].node, PathBuf::from("/dev/input/event3"));
        assert!(!found[0].virtual_device);
        assert!(found[1].virtual_device);
    }

    #[test]
    fn only_key_presses_count_not_releases_repeats_or_leds() {
        let mut raw = Vec::new();
        raw.extend(event(EV_KEY, 28, 0));
        raw.extend(event(EV_KEY, 28, 2));
        raw.extend(event(0x11, 1, 1));
        raw.extend(event(0x04, 4, 458792));
        raw.extend(event(0x00, 0, 0));
        assert_eq!(presses(&raw), 0);
        raw.extend(event(EV_KEY, 30, PRESSED));
        assert_eq!(presses(&raw), 1);
    }

    #[test]
    fn a_physical_key_press_latches_takeover() {
        let s = seat();
        let mut src = Scripted(vec![vec![], vec![physical()]]);
        assert_eq!(pump(&mut src, &s, Duration::ZERO), None);
        let reason = pump(&mut src, &s, Duration::ZERO).unwrap();
        assert_eq!(
            reason,
            "owner took over: a key was pressed on Example USB Keyboard"
        );
    }

    #[test]
    fn a_physical_press_while_the_agent_types_still_latches() {
        let s = seat();
        s.lock().unwrap().begin(None, Instant::now());
        let mut src = Scripted(vec![vec![physical()]]);
        assert!(pump(&mut src, &s, Duration::ZERO).is_some());
    }

    #[test]
    fn a_virtual_press_during_the_agents_own_input_is_its_echo() {
        let s = seat();
        let now = Instant::now();
        s.lock().unwrap().begin(None, now);
        s.lock().unwrap().key_pressed(&remapped(), now);
        assert!(s.lock().unwrap().reason().is_none());
        s.lock().unwrap().end(crate::takeover::Outcome { cursor: None, held: false, may_warp: true }, now);
        s.lock().unwrap().key_pressed(&remapped(), now + SETTLE / 2);
        assert!(s.lock().unwrap().reason().is_none());
        s.lock()
            .unwrap()
            .key_pressed(&remapped(), now + SETTLE + Duration::from_millis(1));
        assert!(s.lock().unwrap().reason().unwrap().contains("remapper"));
    }

    #[test]
    fn a_new_baseline_clears_a_keyboard_takeover() {
        let s = seat();
        s.lock().unwrap().key_pressed(&physical(), Instant::now());
        s.lock().unwrap().baseline((0.0, 0.0));
        assert!(s.lock().unwrap().reason().is_none());
    }
}
