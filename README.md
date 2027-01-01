# hyprhands

**Give an AI agent hands on your Hyprland desktop, and keep the steering wheel.**

hyprhands lets a program see the screen, read what apps say is on it, move the pointer, click
and type, in any app on a Hyprland desktop: terminals, editors, file managers, settings, games,
browsers. It is built for agent loops, so it is fast, it never touches your config, and it
stops the instant you reach for the mouse.

![An agent opens a calculator, works out 12 × 3, types the answer into a text editor, then browses folders in a file manager](assets/demo/tour.webp)

<sub>A real run, recorded in a VM: one agent drives three different apps. The hazard tape,
the robot cursor, the click ripples, the motion tail and the captions are hyprhands telling the
person at the desk what it is doing.</sub>

## What it can do

| | |
|---|---|
| **See** | Capture the screen, a region or one window, sent as raw QOI or PNG bytes, never base64. |
| **Read** | Walk an app's accessibility tree and return it as XML, plus the visible text as lines, so an agent can often skip OCR. |
| **Act** | Move, click, drag, hold a mouse button, scroll, press key combos and type any Unicode text, independent of your keyboard layout. |
| **Manage apps** | Launch an app, at a size and place of your choice, and wait for its window. Focus, bring or close a window, or find one by class. |
| **Work anywhere** | One process per session speaking a small framed protocol on stdio, so `ssh desk hyprhands serve` works the same as running it locally. |

## You stay in charge

![The agent is clicking in a calculator; the owner moves the mouse, and the tape turns red with the caption "stopped: owner took over"](assets/demo/takeover.webp)

- **Grab the mouse and it pauses.** If the pointer drifts more than 64 px from where hyprhands
  left it, a key is pressed on a keyboard hyprhands can read, or focus moves to another
  monitor, the session pauses: the overlay turns to barrier tape with a "paused" caption, a
  notification says why, and every input is refused. Once you have been idle for 5 seconds it
  takes a fresh baseline and resumes. `--resume-idle SECS` changes the wait, and `0` keeps the
  old behaviour of stopping for good. `hyprhands stop` always ends the session outright.
- **It is always obvious.** While a session drives a monitor you get a marching tape frame, a
  robot badge on your cursor, a ripple at every click, a caption saying what it is doing, and
  one desktop notification. All of it is click-through and disappears with the process.
  Captures hide the overlay, so the agent never sees it.
- **Your config is read, never written.** hyprhands reads your binds over IPC and refuses to
  send a combo your compositor would swallow as a bind (say `SUPER+Q`), unless the agent
  explicitly asks to trigger it.

## Get started

Build it (Rust, edition 2024):

```sh
cargo install --path .
```

Arch users can build the package in `packaging/arch`.

Check what your session supports:

```sh
$ hyprhands doctor
[ok]   hyprland     instance efb509937800, Lua dispatchers
[ok]   monitor      Virtual-1 at 0,0 1280x800 scale 1 ws 1
[ok]   config       48 binds, 3 keyboards, read only
[ok]   cursor       focusing a window warps the cursor to its centre; warp on workspace change 0, on monitor change null, back after keys false; follow_mouse 1
[ok]   wayland      screencopy, virtual pointer and keyboard bound; outputs ["Virtual-1"]
[ok]   a11y         AT-SPI bus up, 1 apps registered
```

Then start a session and talk to it. Each message is a 4 byte big endian length followed by
JSON; a reply that carries an image says how many raw bytes follow it.

```python
import json, struct, subprocess

hh = subprocess.Popen(["hyprhands", "serve"], stdin=subprocess.PIPE, stdout=subprocess.PIPE)

def call(**req):
    body = json.dumps(req).encode()
    hh.stdin.write(struct.pack(">I", len(body)) + body)
    hh.stdin.flush()
    (n,) = struct.unpack(">I", hh.stdout.read(4))
    reply = json.loads(hh.stdout.read(n))
    blob = hh.stdout.read(reply["blob"]) if "blob" in reply else None
    return reply, blob

call(op="launch", argv=["gnome-calculator"], caption="open the calculator")
call(op="click", x=367, y=695)
reply, qoi = call(op="screenshot")
call(op="type", text="hello, wörld ✓")
```

Run it on another machine by swapping the command for `["ssh", "my-desktop", "hyprhands", "serve"]`.

## Commands

```
hyprhands serve [--monitor NAME]    the protocol on stdio (requests below)
          [--tolerance PX]          how far the pointer may drift before it counts as you (64)
          [--resume-idle SECS]      idle time after a takeover before it hands the seat back, 0 to stop for good (5)
          [--theme NAME|FILE]       overlay look: construction (default) or adaptive
          [--no-overlay] [--no-notify] [--tint]
hyprhands doctor                    what this session can and cannot do
hyprhands stop                      refuse all input until the next session
hyprhands restore-cursor            put your cursor theme back after a crash
hyprhands bench [--monitor NAME]    read-only timings, sends no input
hyprhands overlay-check             show the overlay and confirm captures stay clean
```

## Requests

| op | does |
|---|---|
| `hello`, `state` | the driven monitor; the agent's window, the cursor, and whether you took over |
| `screenshot` | the monitor, a `region` `[x, y, width, height]` of it, or the window with an `address`; `format` is `qoi` (default) or `png` |
| `tree` | the accessibility tree as XML, each node with actions carrying a `ref`; `text: true` adds the visible lines |
| `config` | your loaded binds and keyboard options |
| `find_window` | a window's address by `class` |
| `move`, `click`, `scroll` | `x`, `y` in the monitor's logical px; `button`, `notches` |
| `move` with `steps` or `duration` | travel from the cursor to `x`, `y` in a straight line instead of one jump, with the limits and defaults of `drag`; it stops with an error if you take over on the way |
| `scroll` with `axis`, `pixels` or `flick` | `axis` is `vertical` (default) or `horizontal`; `pixels` is a finer amount than `notches`, from -100000 to 100000 and positive for down or right, sent as a smooth scroll of that length (a notch is sent as 15), and the app decides how far it moves; `flick: true` spreads the `pixels` over a `duration` of 0 to 10000 ms (default 1000), starts at about five times the average speed and decays, and stops with an error if you take over on the way |
| `down`, `up` | press a mouse `button` (`left` by default, `right`, `middle`) and keep it down, then let it go; with `x` and `y` the pointer moves there first |
| `drag` | press a `button` at `from`, move to `to` and let go, both `[x, y]` in the same px; `steps` from 1 to 1000 (default 20) spread over a `duration` of 0 to 10000 ms (default 400) |
| any of these with `origin: "window"` | every point counts from the top left of a window's frame, still in logical px: the window with the `address`, or the agent's window without one; a point outside the visible part of the window is refused, and so is an `address` without `origin: "window"` |
| `key` | a `combo` like `ctrl+shift+t`; `allow_bind` to trigger one of your binds |
| `type` | any Unicode `text` |
| `launch`, `spawn` | an `argv`; `launch` waits for its window and replies with its `address` and `pid` (`null` if the window is already gone) |
| `launch` with `floating`, `size` or `position` | `floating: true` opens the window floating; `size` is `[width, height]`, each from 1 to 65535, and `position` is `[x, y]` of its top left, both in the monitor's logical px, and either one makes the window float; the reply also has the `frame` `[x, y, width, height]` that the window got |
| `focus`, `bring` | a window by `address`; `bring` moves it to the driven monitor |
| `close` | asks the window with the `address` to close and waits up to 3 seconds; replies with `closed`, and with a `note` if the window is still open; `force: true` kills its process instead |
| `action` | an AT-SPI action by `name` (`click`, `press`, ...) on the node whose `ref` the tree gave; replies `accepted` |

Every input request takes an optional `caption`, shown on screen while it runs.

A screenshot with an `address` copies the part of the monitor inside the window's frame, without the
border. Another window or a panel that covers the window is in the picture too, and a click at that
point lands on it. The window must be on the workspace that the driven monitor shows, so `focus` or
`bring` it first. The reply has the whole `frame` and the captured `region`, both `[x, y, width,
height]` in the monitor's logical px. They differ only when part of the window is off the monitor.
For a pixel at `px`, `py` and the `scale` from the reply, the point to click is `px / scale +
region[0]`, `py / scale + region[1]`. If the whole window is on the monitor, `px / scale`, `py /
scale` with `origin: "window"` is the same point. While a window is animated, the frame is already
the one it will have at the end, so wait for the animation before you capture a window that was just
opened or moved.

An app can refuse the `size` that `launch` asks for. Hyprland then resizes the window around its center
just after it opens, so the top left moves away from the `position` too. `launch` therefore replies once
the `frame` has stayed the same for 0.4 seconds, or after about 2 seconds if it keeps changing. An app
that answers later than that can still change it, and `state` has the current `frame` of the agent's
window.

`close` is refused unless the `address` is exactly that of an open window. Hyprland gives the address
of a closed window to a later one, so forget an address once its window is gone. Without `force` the app
decides, so it can still ask to save and stay open. `force` sends SIGKILL to the process behind the
window, so unsaved work is lost. It is refused if that process has another window, because the other
window would close too, and if Hyprland knows no process for the window, which can happen with X11 apps.
An X11 app without support for `WM_DELETE_WINDOW` cannot be asked. Hyprland disconnects it even without
`force`, and that closes all its windows.

A held button is let go when the session pauses or stops, when the connection drops, and on SIGTERM,
SIGINT and SIGHUP. Moving the mouse past the tolerance during a hold pauses the session, however fast
requests arrive. An `up` is refused during the pause and fails with "not held" after it. An `up` that
cannot reach its point, such as one outside the window, fails but still lets the button go, where the
pointer is then.
`src/proto.rs` and `src/server.rs` are the reference.

## Themes

The overlay look is a theme. `construction` (the default) is 8 bit hazard tape in hi vis yellow
and black, turning to red and white barrier tape when stopped. `adaptive` is smooth and takes
the complement of your window border colour. Your own goes in
`~/.config/hyprhands/themes/NAME.toml` and extends a built in one; `src/theme.rs` lists the keys.

## Accessibility notes

Apps that speak AT-SPI (GTK, Chromium, Electron and others) expose a tree. Chromium reports web content in buffer
pixels on a fractionally scaled monitor; hyprhands notices and scales it back. Apps without
accessibility (kitty, most games) answer `no_app`, so fall back to screenshots there.

## macOS

`macos/` gives a Mac the same hands without a daemon or a signing identity of its own.
[Hammerspoon](https://www.hammerspoon.org) holds the Screen Recording and Accessibility grants
under its own Developer ID, so they survive updates, and `machands.lua` runs inside it. The
`machands` command (Python 3, standard library only) reaches it through Hammerspoon's `hs` CLI.

Setup on the Mac:

1. Install Hammerspoon, grant it Accessibility and Screen Recording, and put `machands.lua` in
   `~/.hammerspoon/`.
2. In `~/.hammerspoon/init.lua`, load it and keep any key remapper away from its events:

   ```lua
   require("hs.ipc")
   Machands = require("machands")
   ```

   An existing `hs.eventtap` that rewrites keys should return `false` early for
   `Machands.ours(event)`, or it will remap what an agent types.
   `hs.ipc` lets every process of the logged-in user run Lua inside Hammerspoon. Such a process
   can use Hammerspoon's Screen Recording and Accessibility grants without any of the checks
   below, so load it only on a Mac where you trust what runs under your account.
3. Put `machands` on `PATH` and run `machands doctor`.

Then:

```
machands shot | click X Y | type TEXT | key cmd+space | scroll N | tree | press ID | state
machands open APP [URL]           returns once a window of APP is in front, and says so if URL
                                  brought no new window
machands serve                    the hyprhands framed protocol on stdio, for jev over ssh
machands mcp                      an MCP server on stdio (screenshot, click, type_text, key,
                                  scroll, tree, press, state, open_app)
machands stop | resume            refuse all input until resume
```

`serve` uses the same framing and most of the same request names as `hyprhands serve`, but not every
request matches. `launch` and `spawn` take an `app` name with an optional `url` and `args` instead
of an `argv`. They and `bring` reply once the window is in front, or with an error after 20 seconds.
`launch` and `spawn` ignore `floating`, `size` and `position`. Their reply has no `pid` or `frame` next to
the `address`, because both are inside its `window`.
`tree` replies with a list of `nodes` instead of XML.
`screenshot` replies with JPEG or PNG and ignores `region` and `address`. `origin` is ignored too, so
every point counts from the top left of the screen. There is no `config`, `action`, `close`, `down`, `up` or `drag`,
and `move` ignores `steps` and `duration` and always jumps. `scroll` takes `notches` or
`lines`, with an optional `x` and `y`. It always scrolls vertically, so it ignores `axis`, `pixels`,
`flick` and `duration`.

Coordinates are logical points of the driven screen. The tree comes back as a flat list of AX
nodes with ids that `press` (AXPress) and the `ax_*` requests act on, valid for the last two trees.
While a session drives, the screen gets a tape frame and a caption, hidden for every capture.

machands watches the owner's own mouse and keyboard events all the time (it tags its own). Any
key, modifier, click, or scroll counts, and so does a pointer move that ends more than 64 points
from where the agent left the pointer. An owner event latches every open session for good: it can
still look, but its input is refused until the client starts a new session. Input from any session
is refused until 5 seconds pass without the owner. The same 5 seconds apply after the watch was
off, which includes the moment `machands.lua` loads. They do not apply when macOS switches the watch
off and Hammerspoon turns it on again by itself, because machands is not told. A session that Hammerspoon forgets in a
config reload comes back latched, so restart `serve` after a reload.

All input is also refused while the stop file exists, while the screen is locked, while macOS
secure input is on, and while another text is still being typed. machands does not read or write
a field that macOS marks as a password field, or one whose mark it cannot read, so a password or
Touch ID prompt is always the owner's.

Text goes only to its target window. `open` returns once a window of the app is in front and has the
focus, and that window becomes the target. If that takes more than 20 seconds, if the owner uses the
Mac meanwhile, or if the app starts on a password field, `open` fails and the next text is refused.
With a URL or a file, `open` waits up to 2 seconds for a window that was not in front before. If none
comes, the page may be in a new tab, in the old window, or still loading. `open` then succeeds with a
note, and text is refused until you look at the screen and click where it should go. All other input is refused while an app is
being opened. After a click, a key, a press or a focus change by machands, the target is the window
that is in front once the app has answered. `type` has no option for the target. It refuses the text
if another window has the focus, also when the owner switched on purpose, and it never brings the
target back. Click the window or `open` its app again, then send the text. The first text after machands was
loaded goes to the window in front, if machands has not opened, clicked or pressed anything before,
and that window is the target from then on.

Before every character, typing checks all of the above and that the target's app is in front. At every
second character it also asks for that app's focused window and for the app that holds the keyboard,
and less often if the app takes long to answer. The second question is for panels such as Spotlight,
which take the keyboard while another app stays in front. An app that is busy does not answer, so typing waits. One character can already be on its way
then. If no answer comes within 3 seconds, typing stops. After
a Return, a tab, a key, a click, or an opened app it first waits 0.2 seconds so that focus can move,
and asks for the focused element until the app has answered twice. If that is a password field, typing
stops. Every refusal and every stop says `typed N of M characters`, unless
Hammerspoon itself reloads or quits in the middle of the text.

`type` reports success only if the app names a focused element that takes text, at the start of the
text, around each Return or tab in it, and at the end. A Return or tab that ends the text is not
followed by a check. Otherwise all of the text is still
sent, but `machands type` says `sent N characters, but could not confirm where they went` and ends with
exit code 3. The MCP tool marks that answer as an error, and `serve` replies with `ok: false` and the
count in `sent`. Look at the screen before you type again, because the text may be there already. An app
that draws its own content, for example a game or a page with only a canvas, always gets this answer. So
do a button, a list, a web field that is read-only, and a page with nothing focused. Terminal, kitty,
Chromium and Electron apps name their text fields. If a list of suggestions takes the focus from the
field, `type` succeeds if the field grew by at least the characters typed.

Electron and Chromium name the focused element only while their accessibility tree is on. If the app names
no text field, typing switches the tree on, as `tree` does, and it stays on, at least for the minute that
was tested. In an Electron app typing then waits up to 2 seconds per text for the field, which also covers
a page that is still loading. For a text close to the length limit that wait is shorter, at least 1 second,
so that the text can finish. In any other app that names no element it waits up to 0.3 seconds.

What this does not catch:

- The last characters before the stop can reach whatever took the focus. Tests saw up to two in another
  app or in a panel, and four in a second window of the same app. If the app takes long to answer (20 to 40 ms),
  about 0.1 seconds of text can reach its second window. N counts these characters too, so look at the
  field before you send the rest.
- A password field that takes the focus by itself, without a Return, a tab or a click. Tests saw up to
  three characters in it before secure input stopped the text.
- A window that opens late, about 0.25 seconds or more after a key, a click or a press by machands. The
  next text is refused, because the target is still the window that was in front before. Click the new
  window, or `open` its app without a URL, which takes the app's window in front. A Return inside a text
  that opens a new window stops the text there for the same reason.
- An app that first shows a splash window, a start window or its old windows and then the right one. If
  it was not running, `open` takes the first window. The text goes there until the other one comes.
- A key that machands presses after the owner switched windows. Only text is held back, so the key goes
  to the owner's window, and that window is the target from then on. Clicks do the same.
- After a click or a key, an app that comes to the front only after the old one has answered twice.
  The text goes to the old one until then. Use `open`, which waits for the right app.
- An app that never reports a focused window. Only the app is checked there, not the window, and `open`
  takes 3 seconds longer. An app without an accessibility server gets no text at all, because it looks
  like one that is busy.
- An app that answers before it has moved the focus, for example a page that opens a password field a
  second later.
- Another text field that takes the focus between two Returns or tabs. The text is split over both, and
  `type` reports success.
- A native text area that is read-only. It looks like a terminal, so `type` reports success.
- Two agents at once. There is one target, so the last `open` or click sets it for both.

Typing stops when its session ends, when `machands` gives up on it, or about 3 seconds after the
`machands` process dies. It also stops when the other end of stdout closes. A direct command such
as `machands type` watches stderr as well, and stops when its terminal closes. Over ssh, that
happens when sshd notices that the connection is gone. Without a terminal it cannot notice this
when both stdout and stderr go to a file or `/dev/null`. `mcp` reads no message while a text is
being typed, so a `notifications/cancelled` does not stop it. A text that needs more than about 24
seconds (3000 characters, less with line breaks) is refused before the first character, so send it
in parts. An accepted text can still take longer when the app is slow after its line breaks
or takes long to answer. Typing then stops after 28 seconds. In an app that takes 20 ms per answer that
was after about 2300 characters, and with 40 ms after about 1800.

The macOS tests run on any machine with Lua 5.4 and Python 3, against a stub of Hammerspoon. `LUA`
names the interpreter if it is not `lua5.4`:

```sh
python3 -m unittest discover -s tests/macos
```

## The demos

The clips above are real hyprhands sessions recorded in a QEMU VM with
[vmkit](https://github.com/MasonRhodesDev/vmkit) and
[hypr-qa](https://github.com/MasonRhodesDev/hypr-qa). `demo/*.toml` are the scenarios and
`demo/render` rebuilds every clip:

```sh
HYPR_QA=/path/to/hypr-qa/bin/hypr-qa demo/render
```

`tests/qa` holds the scenarios that check the overlay, dragging, and the release of a held button the
same way.

## Credits

hyprhands learned from [hypruse](https://github.com/IlyasKhallouki/hypruse) and
[typesafe-computer-use](https://github.com/awlevin/typesafe-computer-use); see `NOTICE.md`.
MIT licensed.
