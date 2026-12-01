//! The screen's text read from the accessibility tree instead of from pixels.
//!
//! A browser page with its tree on (and most GTK and Qt apps) already publishes every visible
//! string with its exact frame. Reading those takes no time and misreads nothing, where OCR costs
//! seconds a capture. When the tree carries too little text (a terminal, a canvas, a thin tree)
//! there are no lines, and the client reads pixels as before.
//!
//! Only the deepest text is taken: a paragraph whose static-text children already said everything
//! is not said again as one block. Field contents are never read, and a password field is skipped
//! outright. Ported from typesafe-computer-use's `hyprland/tree_text.py`.

use crate::a11y::{Node, Tree};
use serde::Serialize;

/// Roles that are text, not controls. A control already reaches the agent as an element with its
/// label; offering it as a text line too lets OCR-tuned block merging glue stacked controls into
/// one block aimed between them. A link's words still arrive through its static-text children.
const TEXT_ROLES: [&str; 8] = [
    "static",
    "label",
    "text",
    "heading",
    "paragraph",
    "caption",
    "list-item",
    "table-cell",
];
const NEVER: [&str; 2] = ["entry", "password-text"];
/// A "line" taller than this share of the display is a container, not text.
const MAX_HEIGHT_SHARE: f64 = 0.4;
/// Thinner than this is visually hidden screen-reader text (sites clip it to 1px), never drawn.
const MIN_SIDE: f64 = 4.0;
/// Hidden text not clipped to a pixel is laid out in a sliver, a letter or two a row: a column far
/// taller than wide. Real horizontal text is never shaped like that.
const COLUMN_MIN_HEIGHT: f64 = 60.0;
const COLUMN_RATIO: f64 = 2.0;
/// Fewer strings than this, a web page's labeled controls counted, and the tree is too thin to
/// stand in for OCR.
const MIN_LINES: usize = 8;

/// Controls drawn on top of text they overlap: a sticky header's links cover the page scrolling
/// under it, and AT-SPI still reports the covered text as showing.
const COVER_ROLES: [&str; 9] = [
    "push-button",
    "toggle-button",
    "link",
    "entry",
    "combo-box",
    "page-tab",
    "menu-item",
    "check-box",
    "radio-button",
];
/// A web page: its text is only visible inside its frame.
const VIEWPORT_ROLES: [&str; 2] = ["document-web", "document-frame"];
/// Share of a text box a control must cover to hide it.
const MIN_COVER: f64 = 0.5;
const CANVAS_ROLES: [&str; 2] = ["canvas", "embedded"];
const MIN_CANVAS_SHARE: f64 = 0.25;

/// x1, y1, x2, y2.
type Box = [f64; 4];

#[derive(Debug, Serialize, PartialEq)]
pub struct Line {
    pub text: String,
    /// x1, y1, x2, y2 in capture pixels.
    #[serde(rename = "box")]
    pub bounds: Box,
}

fn to_box([x, y, w, h]: [f64; 4]) -> Box {
    [x, y, x + w, y + h]
}

fn clip(a: Box, b: Box) -> Option<Box> {
    let c = [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ];
    (c[2] > c[0] && c[3] > c[1]).then_some(c)
}

fn area(b: Box) -> f64 {
    (b[2] - b[0]) * (b[3] - b[1])
}

fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

struct Found {
    text: String,
    bounds: Box,
    ancestors: Vec<usize>,
}

pub struct ScreenText {
    pub lines: Vec<Line>,
    pub page_controls: usize,
}

impl ScreenText {
    pub fn instead_of_ocr(self) -> Option<Vec<Line>> {
        (self.lines.len() + self.page_controls >= MIN_LINES).then_some(self.lines)
    }
}

/// Visible leaf strings under the tree's application, as lines in capture pixels (logical points
/// times `scale`), for a display of `display_w` by `display_h` points, and how many labeled
/// controls are visible on a web page.
///
/// Each string is clipped to the display and to the web page's viewport, since Chromium reports a
/// heading scrolled half out of view with the frame it would have unclipped. A string mostly
/// covered by a control that is not its own ancestor is dropped: the control is what is drawn
/// there, and what a click there would hit.
pub fn read(tree: &Tree, scale: f64, display_w: f64, display_h: f64) -> ScreenText {
    let Some(app) = tree.app() else {
        return ScreenText {
            lines: vec![],
            page_controls: 0,
        };
    };
    let display = [0.0, 0.0, display_w, display_h];
    let covers: Vec<(Box, usize)> = (0..tree.nodes.len())
        .filter_map(|id| {
            let n = &tree.nodes[id];
            let f = n.frame?;
            (COVER_ROLES.contains(&n.role.as_str()) && f[2] > 0.0 && f[3] > 0.0)
                .then(|| (to_box(f), id))
        })
        .collect();
    let mut walk = Walk {
        tree,
        display_h,
        path: vec![],
        found: vec![],
        page_controls: vec![],
        page_canvas: false,
    };
    walk.visit(app, display, false);
    let lines: Vec<Line> = walk
        .found
        .into_iter()
        .filter(|f| {
            !covers.iter().any(|(cover, id)| {
                !f.ancestors.contains(id)
                    && clip(f.bounds, *cover)
                        .is_some_and(|hit| area(hit) >= MIN_COVER * area(f.bounds))
            })
        })
        .map(|f| Line {
            text: f.text,
            bounds: f.bounds.map(|v| v * scale),
        })
        .collect();
    let page_controls = match walk.page_canvas {
        true => 0,
        false => walk
            .page_controls
            .iter()
            .filter(|name| !lines.iter().any(|l| &l.text == *name))
            .count(),
    };
    ScreenText {
        lines,
        page_controls,
    }
}

/// An embedded object's placeholder (U+FFFC) alone is not text anyone can read.
fn readable(text: &str) -> bool {
    text.chars().any(|c| c != '\u{FFFC}' && !c.is_whitespace())
}

fn page_control(n: &Node, view: Box, in_page: bool) -> Option<String> {
    (in_page
        && (COVER_ROLES.contains(&n.role.as_str()) || NEVER.contains(&n.role.as_str()))
        && readable(&n.name)
        && n.frame
            .and_then(|f| clip(to_box(f), view))
            .is_some_and(|b| (b[2] - b[0]).min(b[3] - b[1]) >= MIN_SIDE))
    .then(|| collapse(&n.name))
}

fn page_canvas(n: &Node, view: Box, in_page: bool) -> bool {
    in_page
        && CANVAS_ROLES.contains(&n.role.as_str())
        && n.frame
            .and_then(|f| clip(to_box(f), view))
            .is_some_and(|b| area(b) > MIN_CANVAS_SHARE * area(view))
}

struct Walk<'t> {
    tree: &'t Tree,
    display_h: f64,
    path: Vec<usize>,
    found: Vec<Found>,
    page_controls: Vec<String>,
    page_canvas: bool,
}

impl Walk<'_> {
    /// Emits the deepest text; true when this subtree emitted anything.
    fn visit(&mut self, id: usize, mut view: Box, mut in_page: bool) -> bool {
        let tree = self.tree;
        let n = &tree.nodes[id];
        if NEVER.contains(&n.role.as_str()) {
            self.page_controls.extend(page_control(n, view, in_page));
            return false;
        }
        if VIEWPORT_ROLES.contains(&n.role.as_str()) {
            in_page = true;
            if let Some(f) = n.frame {
                view = clip(view, to_box(f)).unwrap_or(view);
            }
        }
        self.page_canvas |= page_canvas(n, view, in_page);
        self.path.push(id);
        let mut below = false;
        for &kid in &n.children {
            below |= self.visit(kid, view, in_page);
        }
        self.path.pop();
        if below {
            return true;
        }
        if let Some(name) = page_control(n, view, in_page) {
            self.page_controls.push(name);
            return false;
        }
        let Some(frame) = n.frame.filter(|_| TEXT_ROLES.contains(&n.role.as_str())) else {
            return false;
        };
        let text = match collapse(&n.name) {
            name if !name.is_empty() => name,
            _ => collapse(&n.text),
        };
        if !readable(&text) {
            return false;
        }
        let Some(b) = clip(to_box(frame), view) else {
            return false;
        };
        let (w, h) = (b[2] - b[0], b[3] - b[1]);
        if w.min(h) < MIN_SIDE
            || h > MAX_HEIGHT_SHARE * self.display_h
            || (h > COLUMN_MIN_HEIGHT && h > COLUMN_RATIO * w)
        {
            return false;
        }
        self.found.push(Found {
            text,
            bounds: b,
            ancestors: self.path.clone(),
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(role: &str, name: &str, frame: Option<[f64; 4]>) -> Node {
        Node {
            role: role.into(),
            name: name.into(),
            frame,
            ..Default::default()
        }
    }

    /// root → app → doc(frame) → [kids...]
    fn page(kids: Vec<Node>) -> Tree {
        let mut nodes = vec![
            Node {
                role: "desktop-frame".into(),
                children: vec![1],
                ..Default::default()
            },
            Node {
                role: "application".into(),
                children: vec![2],
                ..Default::default()
            },
            Node {
                role: "document-web".into(),
                frame: Some([0.0, 100.0, 1000.0, 800.0]),
                ..Default::default()
            },
        ];
        for k in kids {
            nodes.push(k);
            let id = nodes.len() - 1;
            nodes[2].children.push(id);
        }
        Tree {
            nodes,
            ..Default::default()
        }
    }

    #[test]
    fn deepest_text_is_clipped_to_the_viewport_and_scaled() {
        let mut t = page(vec![
            node(
                "heading",
                "Half   scrolled",
                Some([10.0, 80.0, 200.0, 40.0]),
            ),
            node("paragraph", "", Some([10.0, 300.0, 400.0, 60.0])),
        ]);
        // The paragraph's static child says its words, so the paragraph is not said again.
        t.nodes.push(node(
            "static",
            "child words",
            Some([10.0, 300.0, 400.0, 20.0]),
        ));
        t.nodes[4].children.push(5);
        let got = read(&t, 2.0, 1000.0, 1000.0).lines;
        assert_eq!(
            got,
            vec![
                Line {
                    text: "Half scrolled".into(),
                    bounds: [20.0, 200.0, 420.0, 240.0]
                },
                Line {
                    text: "child words".into(),
                    bounds: [20.0, 600.0, 820.0, 640.0]
                },
            ]
        );
    }

    #[test]
    fn hidden_covered_and_field_text_is_dropped() {
        let mut entry = node("entry", "typed secret", Some([0.0, 500.0, 300.0, 20.0]));
        entry.text = "typed secret".into();
        let t = page(vec![
            node("static", "sr-only", Some([0.0, 200.0, 1.0, 1.0])),
            node("static", "sliver", Some([0.0, 200.0, 10.0, 200.0])),
            node("static", "under header", Some([0.0, 120.0, 100.0, 20.0])),
            node("link", "", Some([0.0, 110.0, 100.0, 40.0])),
            entry,
            node("label", "kept", Some([500.0, 500.0, 100.0, 20.0])),
            node("static", "\u{FFFC}", Some([500.0, 600.0, 100.0, 20.0])),
        ]);
        let got: Vec<_> = read(&t, 1.0, 1000.0, 1000.0)
            .lines
            .into_iter()
            .map(|l| l.text)
            .collect();
        assert_eq!(got, vec!["kept"]);
    }

    fn login_page() -> Tree {
        let mut t = page(vec![
            node("heading", "Sign in", Some([400.0, 150.0, 200.0, 40.0])),
            node(
                "label",
                "Email or username",
                Some([400.0, 220.0, 200.0, 20.0]),
            ),
            node(
                "entry",
                "Email or username",
                Some([400.0, 245.0, 200.0, 30.0]),
            ),
            node(
                "password-text",
                "Password",
                Some([400.0, 300.0, 200.0, 30.0]),
            ),
            node(
                "check-box",
                "Remember me",
                Some([400.0, 345.0, 120.0, 20.0]),
            ),
            node("push-button", "Continue", Some([400.0, 380.0, 200.0, 36.0])),
            node(
                "link",
                "Forgot password?",
                Some([400.0, 430.0, 120.0, 20.0]),
            ),
            node(
                "link",
                "Create an account",
                Some([400.0, 460.0, 120.0, 20.0]),
            ),
            node("link", "Need help?", Some([400.0, 490.0, 120.0, 20.0])),
            node("link", "Privacy", Some([400.0, 860.0, 60.0, 20.0])),
        ]);
        t.nodes.push(node(
            "static",
            "Forgot password?",
            Some([400.0, 430.0, 120.0, 20.0]),
        ));
        let words = t.nodes.len() - 1;
        t.nodes[9].children.push(words);
        t
    }

    #[test]
    fn a_sparse_page_with_labeled_controls_stands_in_for_ocr() {
        let got = read(&login_page(), 1.0, 1000.0, 1000.0).instead_of_ocr();
        let texts: Option<Vec<_>> = got.map(|l| l.into_iter().map(|l| l.text).collect());
        assert_eq!(
            texts,
            Some(vec![
                "Sign in".to_string(),
                "Email or username".to_string(),
                "Forgot password?".to_string(),
            ])
        );
    }

    #[test]
    fn browser_chrome_controls_do_not_make_a_thin_page_enough() {
        let mut t = page(vec![
            node("heading", "Canvas app", Some([10.0, 150.0, 200.0, 40.0])),
            node("static", "Untitled", Some([10.0, 200.0, 200.0, 20.0])),
        ]);
        for i in 0..10 {
            t.nodes.push(node(
                "push-button",
                "Toolbar",
                Some([f64::from(i) * 40.0, 50.0, 32.0, 32.0]),
            ));
            let id = t.nodes.len() - 1;
            t.nodes[1].children.push(id);
        }
        let text = read(&t, 1.0, 1000.0, 1000.0);
        assert_eq!(text.page_controls, 0);
        assert_eq!(text.instead_of_ocr(), None);
    }

    #[test]
    fn unlabeled_hidden_and_already_read_controls_are_not_counted() {
        let mut kids = vec![node("heading", "Welcome", Some([10.0, 150.0, 200.0, 40.0]))];
        for i in 0..3 {
            let x = f64::from(i) * 100.0;
            kids.push(node("push-button", "", Some([x, 300.0, 80.0, 30.0])));
            kids.push(node("link", "Below the fold", Some([x, 950.0, 80.0, 20.0])));
            kids.push(node("link", "Skip to content", Some([x, 400.0, 1.0, 1.0])));
            kids.push(node(
                "push-button",
                "\u{FFFC}",
                Some([x, 500.0, 80.0, 30.0]),
            ));
        }
        let mut t = page(kids);
        t.nodes
            .push(node("link", "Docs", Some([10.0, 600.0, 60.0, 20.0])));
        let link = t.nodes.len() - 1;
        t.nodes[2].children.push(link);
        t.nodes
            .push(node("static", "Docs", Some([10.0, 600.0, 60.0, 20.0])));
        let words = t.nodes.len() - 1;
        t.nodes[link].children.push(words);
        for kid in [
            node("label", "Email", Some([10.0, 700.0, 100.0, 20.0])),
            node("entry", "Email", Some([10.0, 730.0, 200.0, 30.0])),
        ] {
            t.nodes.push(kid);
            let id = t.nodes.len() - 1;
            t.nodes[2].children.push(id);
        }
        let text = read(&t, 1.0, 1000.0, 1000.0);
        assert_eq!(text.page_controls, 0);
        assert_eq!(text.lines.len(), 3);
        assert_eq!(text.instead_of_ocr(), None);
    }

    fn canvas_page(canvas: [f64; 4]) -> Tree {
        let mut kids = vec![
            node("heading", "Untitled", Some([10.0, 110.0, 200.0, 30.0])),
            node("canvas", "", Some(canvas)),
        ];
        for i in 0..10 {
            kids.push(node(
                "push-button",
                &format!("Tool {i}"),
                Some([f64::from(i) * 40.0, 150.0, 32.0, 32.0]),
            ));
        }
        page(kids)
    }

    #[test]
    fn a_big_canvas_in_the_page_keeps_ocr_despite_its_toolbar() {
        let text = read(
            &canvas_page([0.0, 200.0, 1000.0, 700.0]),
            1.0,
            1000.0,
            1000.0,
        );
        assert_eq!(text.page_controls, 0);
        assert_eq!(text.instead_of_ocr(), None);
    }

    #[test]
    fn a_small_canvas_does_not_hide_the_page_controls() {
        let text = read(
            &canvas_page([600.0, 600.0, 200.0, 150.0]),
            1.0,
            1000.0,
            1000.0,
        );
        assert_eq!(text.page_controls, 10);
        assert!(text.instead_of_ocr().is_some());
    }
}
