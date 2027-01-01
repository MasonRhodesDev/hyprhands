import base64
import importlib.machinery
import importlib.util
import io
import json
import math
import os
import pty
import select
import signal
import struct
import subprocess
import sys
import tempfile
import time
import types
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
MACOS = HERE.parents[1] / "macos"
LUA = os.environ.get("LUA", "lua5.4")
HS_LATENCY = 0.02
LINUX_POLL = select.poll

sys.dont_write_bytecode = True
_loader = importlib.machinery.SourceFileLoader("machands", str(MACOS / "machands"))
machands = importlib.util.module_from_spec(importlib.util.spec_from_loader("machands", _loader))
_loader.exec_module(machands)


class Mac:
    def __init__(self):
        self.home = tempfile.TemporaryDirectory()
        self.state_dir = Path(self.home.name, ".local/state/machands")
        self.state_dir.mkdir(parents=True)
        self.lua = subprocess.Popen(
            [LUA, str(HERE / "hammerspoon.lua")], stdin=subprocess.PIPE, stdout=subprocess.PIPE, encoding="utf-8",
            env=dict(os.environ, HOME=self.home.name),
        )
        self.at_time = []
        self.reload()

    def close(self):
        self.lua.stdin.close()
        self.lua.stdout.close()
        self.lua.wait()
        self.home.cleanup()

    def do(self, command, *args):
        self.lua.stdin.write(json.dumps({"do": command, "args": args, "n": len(args)}) + "\n")
        self.lua.stdin.flush()
        reply = json.loads(self.lua.stdout.readline())
        if not reply["ok"]:
            raise AssertionError(reply["value"])
        return reply.get("value")

    def reload(self):
        self.do("load", os.environ.get("MACHANDS_LUA") or str(MACOS / "machands.lua"))

    def set(self, name, value):
        self.do("set", name, value)

    def advance(self, seconds):
        self.do("advance", seconds)
        for due in [d for d in self.at_time if d[0] <= self.clock()]:
            self.at_time.remove(due)
            due[1]()

    def clock(self):
        return self.do("clock")

    def raw(self, req):
        return json.loads(self.do("call", json.dumps(req)))

    def raw_call(self, req):
        reply = self.raw(req)
        self.advance(HS_LATENCY)
        return reply

    def posted(self):
        return self.do("look")["posted"]

    def typed(self, since=0):
        return "".join(
            "\n" if e.get("key") == "return" else e["text"]
            for e in self.posted()[since:]
            if e["kind"] == "keyDown" and (e.get("text") or e.get("key") == "return")
        )

    def typed_into_password_field(self):
        return "".join(e.get("text") or "<%s>" % e["key"] for e in self.posted() if e["kind"] == "keyDown" and e["secure"])


class MacTest(unittest.TestCase):
    def setUp(self):
        self.mac = Mac()
        self.addCleanup(self.mac.close)
        clock = types.SimpleNamespace(sleep=self.mac.advance, monotonic=self.mac.clock, time=self.mac.clock)
        for name, stand_in in (("raw_call", self.mac.raw_call), ("time", clock)):
            patch = mock.patch.object(machands, name, stand_in)
            patch.start()
            self.addCleanup(patch.stop)
        self.mac.advance(6)

    def hello(self):
        return self.mac.raw({"op": "hello", "client": "test"})["session"]

    def send(self, session, op, **args):
        return self.mac.raw(dict(args, op=op, session=session))

    def finish(self, reply):
        while reply["ok"] and "pending" in reply:
            self.mac.advance(0.03)
            reply = self.mac.raw({"op": "result", "job": reply["pending"]})
        return reply

    def type(self, session, text):
        return self.finish(self.send(session, "type", text=text))

    def when(self, op, action):
        send = machands.raw_call

        def watched(req):
            if req["op"] == op:
                action()
            return send(req)

        patch = mock.patch.object(machands, "raw_call", watched)
        patch.start()
        self.addCleanup(patch.stop)

    def piped(self, server, sent):
        read_end, write_end = os.pipe()
        self.reader, self.writer = os.fdopen(read_end, "rb"), os.fdopen(write_end, "wb")
        self.addCleanup(self.reader.close)
        stdin = io.TextIOWrapper(io.BytesIO(sent), encoding="utf-8")
        with mock.patch.multiple(sys, stdin=stdin, stdout=io.TextIOWrapper(self.writer, encoding="utf-8")):
            try:
                server()
            finally:
                try:
                    sys.stdout.close()
                except BrokenPipeError:
                    pass
        return self.reader.read()

    def assertRefused(self, reply):
        self.assertFalse(reply["ok"], reply)
        self.assertIn("refused: ", reply["error"])


STAND_IN_FOR_HS = """#!%s
import json, re, signal, sys
signal.signal(signal.SIGINT, signal.SIG_IGN)
request = json.loads(re.search(r"Machands\\.call\\(\\[(=*)\\[(.*)\\]\\1\\]\\)", sys.argv[-1], re.S).group(2))
with open(%r, "a") as log:
    log.write(request["op"] + " " + request.get("text", "") + "\\n")
replies = {
    "hello": {"session": "s", "monitor": {}, "version": %r}, "type": {"pending": "j"}, "result": {"pending": "j"},
    "cancel": {"count": "typed 1 of 3 characters"},
}
print(json.dumps(dict({"ok": True}, **replies.get(request["op"], {}))))
"""


def frames(*requests):
    bodies = [r if isinstance(r, bytes) else json.dumps(r).encode() for r in requests]
    return b"".join(struct.pack(">I", len(body)) + body for body in bodies)


INPUTS = [
    ("click", {"x": 10, "y": 10}),
    ("move", {"x": 10, "y": 10}),
    ("scroll", {"notches": 1}),
    ("key", {"combo": "return"}),
    ("type", {"text": "abc"}),
]


class WatchTest(MacTest):
    def test_input_goes_ahead_while_the_watch_runs(self):
        session = self.hello()
        for op, args in INPUTS:
            with self.subTest(op):
                before = len(self.mac.posted())
                self.assertTrue(self.finish(self.send(session, op, **args))["ok"])
                self.assertGreater(len(self.mac.posted()), before)

    def test_input_is_refused_when_the_watch_was_off_and_so_is_the_retry(self):
        for op, args in INPUTS:
            with self.subTest(op):
                session = self.hello()
                self.mac.advance(6)
                before = len(self.mac.posted())
                self.mac.do("tap_off")
                self.assertRefused(self.finish(self.send(session, op, **args)))
                self.assertRefused(self.finish(self.send(session, op, **args)))
                self.mac.advance(4)
                self.assertRefused(self.finish(self.send(session, op, **args)))
                self.assertEqual(len(self.mac.posted()), before)
                self.mac.advance(1.5)
                self.assertTrue(self.finish(self.send(session, op, **args))["ok"])

    def test_a_watch_the_timer_brought_back_still_holds_input(self):
        session = self.hello()
        self.mac.do("tap_off")
        self.mac.advance(2.1)
        self.assertRefused(self.send(session, "click", x=10, y=10))
        self.assertEqual(self.mac.posted(), [])

    def test_a_new_session_does_not_hide_that_the_watch_was_off(self):
        self.mac.do("tap_off")
        self.assertRefused(self.send(self.hello(), "click", x=10, y=10))
        self.assertEqual(self.mac.posted(), [])

    def test_input_is_refused_while_the_watch_cannot_start(self):
        session = self.hello()
        self.mac.set("tapCanStart", False)
        self.mac.do("tap_off")
        self.mac.advance(20)
        self.assertRefused(self.send(session, "click", x=10, y=10))

    def test_every_kind_of_owner_event_latches(self):
        for kind in (
            "mouseMoved", "leftMouseDragged", "rightMouseDragged", "otherMouseDragged", "leftMouseDown",
            "rightMouseDown", "otherMouseDown", "scrollWheel", "keyDown", "flagsChanged",
        ):
            with self.subTest(kind):
                session = self.hello()
                self.mac.do("owner", kind, 300, 300)
                self.assertTrue(self.send(session, "state").get("takeover"))


class ModifierTest(MacTest):
    TAG = 0x6D616368

    def down(self):
        return self.mac.do("look")["down"]

    def press(self, session, combo):
        before = len(self.mac.posted())
        self.assertTrue(self.send(session, "key", combo=combo)["ok"])
        self.mac.advance(0.1)
        return self.mac.posted()[before:]

    def owner_holds(self, *mods):
        self.mac.do("owner", "flagsChanged", 300, 300, mods)
        self.mac.advance(6)
        return self.hello()

    def test_no_modifier_stays_down_after_a_combination(self):
        session = self.hello()
        for combo in (
            "cmd+c", "alt+c", "ctrl+c", "shift+c", "fn+c", "cmd+alt+c", "ctrl+alt+cmd+c", "cmd+shift+c",
            "cmd+command+c", "cmd+shift",
        ):
            with self.subTest(combo):
                events = self.press(session, combo)
                self.assertEqual(self.down(), [])
                self.assertEqual(events[-1]["flags"], [])

    def test_the_modifiers_come_up_one_by_one_after_the_key(self):
        events = self.press(self.hello(), "ctrl+alt+cmd+c")
        self.assertEqual([(e["kind"], e["key"], e["flags"]) for e in events], [
            ("keyDown", "c", ["alt", "cmd", "ctrl"]),
            ("keyUp", "c", ["alt", "cmd", "ctrl"]),
            ("flagsChanged", "ctrl", ["alt", "cmd"]),
            ("flagsChanged", "alt", ["cmd"]),
            ("flagsChanged", "cmd", []),
        ])

    def test_the_releases_are_tagged_and_do_not_latch_the_session(self):
        session = self.hello()
        events = self.press(session, "cmd+alt+c")
        self.assertIn("flagsChanged", [e["kind"] for e in events])
        self.assertEqual({e.get("tag") for e in events}, {self.TAG})
        self.assertNotIn("takeover", self.send(session, "state"))
        self.assertTrue(self.send(session, "key", combo="cmd+c")["ok"])

    def test_a_modifier_the_owner_holds_stays_down(self):
        for held, combo in (("cmd", "cmd+c"), ("cmd", "cmd+alt+c"), ("shift", "cmd+alt+c")):
            with self.subTest(held=held, combo=combo):
                events = self.press(self.owner_holds(held), combo)
                self.assertNotIn(("flagsChanged", held), [(e["kind"], e["key"]) for e in events])
                self.assertEqual(events[-1]["flags"], [held])
                self.assertEqual(self.down(), [held])

    def let_go_while_the_watch_is_off(self):
        self.mac.do("tap_off")
        self.mac.do("owner", "flagsChanged")

    def let_go_while_the_watch_sees_nothing(self):
        self.mac.set("tapsBlind", True)
        self.mac.do("owner", "flagsChanged")
        self.mac.set("tapsBlind", False)

    def test_a_modifier_the_owner_let_go_of_unseen_does_not_come_back(self):
        for let_go in (self.let_go_while_the_watch_is_off, self.let_go_while_the_watch_sees_nothing):
            for held, combo in ((("cmd", "alt"), "ctrl+c"), (("shift",), "cmd+alt+c"), (("cmd",), "cmd+c")):
                with self.subTest(let_go=let_go.__name__, held=held, combo=combo):
                    self.owner_holds(*held)
                    let_go()
                    self.mac.advance(8)
                    for _ in range(2):
                        events = self.press(self.hello(), combo)
                        self.assertEqual(events[-1]["flags"], [])
                        self.assertEqual(self.down(), [])

    def test_a_modifier_the_owner_let_go_of_unseen_is_released_after_the_pointer_moved(self):
        self.owner_holds("cmd")
        self.mac.do("owner", "mouseMoved", 300, 300)
        self.mac.advance(6)
        self.press(self.hello(), "cmd+alt+c")
        self.assertEqual(self.down(), [])

    def test_text_clicks_and_scrolls_leave_no_modifier_down(self):
        session = self.hello()
        for op, args in INPUTS + [("type", {"text": "A\nb\tc"})]:
            with self.subTest(op):
                self.assertTrue(self.finish(self.send(session, op, **args))["ok"])
                self.assertEqual(self.down(), [])


class TypingTest(MacTest):
    def test_nothing_is_typed_into_a_password_field_a_return_or_tab_moved_to(self):
        for delay in (0, 0.05, 0.15):
            for text in ("\nabcdefg", "user\nabcdefghijk", "user\tabcdefghijk"):
                with self.subTest(text=text, delay=delay):
                    self.mac.set("secure", False)
                    self.mac.set("focusDelay", delay)
                    self.assertRefused(self.type(self.hello(), text))
                    self.assertEqual(self.mac.typed_into_password_field(), "")

    def test_a_tab_pressed_as_a_key_settles_before_the_next_text(self):
        session = self.hello()
        self.mac.set("focusDelay", 0.1)
        self.assertTrue(self.send(session, "key", combo="tab")["ok"])
        self.assertRefused(self.type(session, "abc"))
        self.assertEqual(self.mac.typed(), "")

    def test_text_with_returns_and_tabs_arrives_whole(self):
        text = "first line\nsecond\tcolumn\n\u00e9\U0001f600 end"
        reply = self.type(self.hello(), text)
        self.assertEqual((reply["ok"], reply.get("typed")), (True, len(text)))
        self.assertEqual(self.mac.typed(), text)

    def test_every_guard_stops_the_very_next_character(self):
        guards = {
            "secure input": lambda: self.mac.set("secure", True),
            "stop file": lambda: self.mac.set("stopFile", True),
            "locked screen": lambda: self.mac.set("locked", True),
            "watch off": lambda: self.mac.do("tap_off"),
            "owner key": lambda: self.mac.do("owner", "keyDown"),
        }
        for name, trip in guards.items():
            with self.subTest(name):
                for flag in ("secure", "stopFile", "locked"):
                    self.mac.set(flag, False)
                self.mac.advance(6)
                session = self.hello()
                job = self.send(session, "type", text="x" * 400)
                self.mac.advance(0.101)
                before = len(self.mac.posted())
                trip()
                self.assertRefused(self.finish(job))
                self.assertEqual(len(self.mac.posted()), before)

    def test_text_too_long_to_finish_is_refused_before_the_first_character(self):
        reply = self.type(self.hello(), "x" * 8000)
        self.assertFalse(reply["ok"])
        self.assertEqual(self.mac.typed(), "")


    def test_a_text_is_typed_whole_or_refused_at_the_speed_of_a_real_mac(self):
        self.mac.set("lag", 0.005)
        for length in (2900, 3000, 3100, 3900, 4500, 4800):
            with self.subTest(length):
                before = len(self.mac.posted())
                with machands.Session("cli") as session:
                    try:
                        session("type", text="x" * length)
                    except machands.HandsError as e:
                        self.assertIn("send it in parts", str(e))
                        self.assertGreater(length, 3000)
                        length = 0
                self.assertEqual(len(self.mac.typed(since=before)), length)


class OrphanTypingTest(MacTest):
    def test_typing_ends_with_its_session(self):
        session = self.hello()
        self.send(session, "type", text="x" * 1000)
        self.mac.advance(1)
        self.send(session, "bye")
        before = self.mac.typed()
        self.assertTrue(before)
        self.mac.advance(60)
        self.assertEqual(self.mac.typed(), before)

    def test_typing_ends_when_its_client_vanishes(self):
        self.send(self.hello(), "type", text="x" * 2000)
        self.mac.advance(3.1)
        before = self.mac.typed()
        self.assertTrue(before)
        self.mac.advance(60)
        self.assertEqual(self.mac.typed(), before)

    def test_an_abandoned_job_stays_dead_when_its_client_asks_again(self):
        job = self.send(self.hello(), "type", text="x" * 2000)
        self.mac.advance(4)
        before = self.mac.typed()
        self.assertFalse(self.finish(job)["ok"])
        self.mac.advance(60)
        self.assertEqual(self.mac.typed(), before)

    def test_no_input_starts_while_another_text_is_being_typed(self):
        first = self.send(self.hello(), "type", text="A" * 200)
        self.mac.advance(0.1)
        second = self.hello()
        for op, args in INPUTS:
            with self.subTest(op):
                self.assertRefused(self.finish(self.send(second, op, **args)))
        self.assertTrue(self.finish(first)["ok"])
        self.assertTrue(self.type(second, "B")["ok"])
        self.assertEqual(self.mac.typed(), "A" * 200 + "B")

    def test_a_retry_after_bye_does_not_interleave(self):
        first = self.hello()
        self.send(first, "type", text="A" * 200)
        self.mac.advance(0.1)
        self.send(first, "bye")
        self.assertTrue(self.type(self.hello(), "B" * 50)["ok"])
        self.mac.advance(10)
        self.assertRegex(self.mac.typed(), "^A+B{50}$")

    @mock.patch.object(machands, "JOB_TIMEOUT", 10)
    def test_a_client_that_times_out_stops_the_typing_before_it_says_bye(self):
        self.mac.set("lag", 0.1)
        with machands.Session("cli") as session:
            with self.assertRaises(machands.HandsError):
                session("type", text="A" * 2000)
            before = self.mac.typed()
            self.assertTrue(before)
            self.mac.advance(60)
            self.assertEqual(self.mac.typed(), before)


class ServeFrames(MacTest):
    def serve(self, *requests):
        out = self.piped(lambda: machands.serve(None), frames(*requests))
        replies = []
        while out:
            (n,) = struct.unpack(">I", out[:4])
            reply = json.loads(out[4:4 + n])
            out = out[4 + n:]
            if "blob" in reply:
                reply["image"], out = out[:reply["blob"]].decode(), out[reply["blob"]:]
            replies.append(reply)
        return replies


class ServeTest(ServeFrames):
    @mock.patch.object(machands, "JOB_TIMEOUT", 10)
    def test_a_timeout_ends_the_typing_and_the_retry_is_whole(self):
        self.mac.set("lag", 0.1)
        sent = []

        def first_done():
            if sent:
                self.mac.set("lag", 0)
            sent.append(len(self.mac.posted()))

        self.when("type", first_done)
        hello, timed_out, retry, state = self.serve(
            {"op": "hello"}, {"op": "type", "text": "A" * 2000}, {"op": "type", "text": "B" * 500}, {"op": "state"}
        )
        self.assertFalse(timed_out["ok"])
        self.assertIn("did not finish in time", timed_out["error"])
        self.assertTrue(retry["ok"], retry)
        self.assertTrue(state["ok"])
        self.mac.advance(60)
        self.assertRegex(self.mac.typed(), "^A+B{500}$")
        self.assertEqual(self.mac.typed(since=sent[1]), "B" * 500)

    def test_a_latched_session_stays_latched_after_a_long_idle(self):
        steps = iter((lambda: self.mac.do("owner", "keyDown"), lambda: self.mac.advance(400)))
        self.when("click", lambda: next(steps, lambda: None)())
        click = {"op": "click", "x": 10, "y": 10}
        replies = self.serve({"op": "hello"}, click, click, click, {"op": "state"})
        for reply in replies[1:4]:
            self.assertRefused(reply)
        self.assertTrue(replies[4]["takeover"])
        self.assertEqual(self.mac.posted(), [])

    def test_a_session_lost_in_a_reload_reads_but_never_drives_again(self):
        steps = iter((lambda: self.mac.do("owner", "keyDown"), self.reload_and_wait, lambda: self.mac.advance(10)))
        self.when("click", lambda: next(steps, lambda: None)())
        click = {"op": "click", "x": 10, "y": 10}
        replies = self.serve({"op": "hello"}, click, click, click, {"op": "tree"})
        for reply in replies[1:4]:
            self.assertRefused(reply)
        self.assertTrue(replies[4]["ok"])
        self.assertEqual(self.mac.posted(), [])

    def reload_and_wait(self):
        self.mac.reload()
        self.mac.advance(10)

    def test_a_session_that_idled_without_a_takeover_resumes(self):
        steps = iter((lambda: self.mac.advance(400),))
        self.when("click", lambda: next(steps, lambda: None)())
        hello, click = self.serve({"op": "hello"}, {"op": "click", "x": 10, "y": 10})
        self.assertTrue(click["ok"], click)

    def test_a_bad_frame_gets_an_error_and_the_next_one_is_served(self):
        for bad in (b"[]", b"7", b"null", b"not json", b"\xff\xfe\xfd", b"[" * 200000):
            with self.subTest(bad[:8]):
                refused, state = self.serve(bad, {"op": "state"})
                self.assertFalse(refused["ok"])
                self.assertTrue(state["ok"])


class MacPoll:
    def __init__(self):
        self.real = LINUX_POLL()

    def register(self, stream, mask):
        if mask:
            self.real.register(stream, mask)

    def poll(self, timeout):
        gone = select.POLLHUP | select.POLLERR
        events = {fd: select.POLLHUP if event & gone else event for fd, event in self.real.poll(timeout)}
        null = os.stat(os.devnull).st_rdev
        return [(fd, select.POLLNVAL if os.fstat(fd).st_rdev == null else event) for fd, event in events.items()]


def type_directly(text):
    try:
        machands.main(["type", text])
    except SystemExit:
        pass


class ListenerTest(MacTest):
    SERVERS = {
        "serve": lambda text: (lambda: machands.serve(None), frames({"op": "hello"}, {"op": "type", "text": text})),
        "mcp": lambda text: (machands.mcp, json.dumps({
            "id": 1, "method": "tools/call", "params": {"name": "type_text", "arguments": {"text": text}},
        }).encode() + b"\n"),
        "type": lambda text: (lambda: type_directly(text), b""),
    }

    def each_server(self, check):
        for server, start in self.SERVERS.items():
            for system, poll in (("Linux", LINUX_POLL), ("macOS", MacPoll)):
                for full in (False, True):
                    with self.subTest(server=server, poll=system, pipe_full=full):
                        with mock.patch.object(machands.select, "poll", poll):
                            check(start, full)

    def fill_pipe(self):
        os.set_blocking(self.writer.fileno(), False)
        try:
            while True:
                self.filled += os.write(self.writer.fileno(), b"x")
        except BlockingIOError:
            os.set_blocking(self.writer.fileno(), True)

    def drain_pipe(self):
        while self.filled:
            self.filled -= len(os.read(self.reader.fileno(), self.filled))

    def while_typing(self, start, text, full, action):
        before = len(self.mac.posted())
        self.filled = 0

        def begin():
            if full:
                self.fill_pipe()
            self.mac.at_time.append((self.mac.clock() + 1, action))

        with mock.patch.object(machands, "raw_call", machands.raw_call):
            self.when("type", begin)
            self.when("cancel", lambda: self.reader.closed or self.drain_pipe())
            try:
                self.piped(*start(text))
            except (BrokenPipeError, ValueError):
                self.assertTrue(self.reader.closed)
        return self.mac.typed(since=before)

    def test_typing_ends_when_nobody_reads_the_replies(self):
        def check(start, full):
            typed = self.while_typing(start, "A" * 3000, full, lambda: self.reader.close())
            self.assertGreater(len(typed), 0)
            self.assertLess(len(typed), 400)

        self.each_server(check)

    def test_a_client_that_reads_late_still_gets_its_whole_text(self):
        def check(start, full):
            typed = self.while_typing(start, "A" * 1000, full, self.drain_pipe)
            self.assertEqual(typed, "A" * 1000)

        self.each_server(check)


class DirectCommandTest(MacTest):
    TEXT = "A" * 1000

    def setUp(self):
        super().setUp()
        self.addCleanup(signal.signal, signal.SIGHUP, signal.getsignal(signal.SIGHUP))
        self.addCleanup(machands.terminal_closed.clear)

    def type_to(self, stdout, stderr=None):
        before = len(self.mac.posted())
        with mock.patch.multiple(sys, stdout=stdout, stderr=stderr or sys.stderr):
            type_directly(self.TEXT)
        return self.mac.typed(since=before)

    def test_a_file_a_device_a_terminal_and_a_closed_stdout_do_not_stop_the_typing(self):
        master, slave = pty.openpty()
        self.addCleanup(os.close, master)
        with tempfile.TemporaryFile("w") as file, open(os.devnull, "w") as null, os.fdopen(slave, "w") as terminal:
            for name, stdout in (("file", file), ("null", null), ("terminal", terminal), ("closed", None)):
                for system, poll in (("Linux", LINUX_POLL), ("macOS", MacPoll)):
                    with self.subTest(stdout=name, poll=system):
                        with mock.patch.object(machands.select, "poll", poll):
                            self.assertEqual(self.type_to(stdout), self.TEXT)

    def test_a_dropped_client_stops_the_typing_when_stdout_is_a_file(self):
        read_end, write_end = os.pipe()
        self.mac.at_time.append((self.mac.clock() + 1, lambda: os.close(read_end)))
        with open(os.devnull, "w") as null, os.fdopen(write_end, "w") as stderr:
            typed = self.type_to(null, stderr)
        self.assertGreater(len(typed), 0)
        self.assertLess(len(typed), 400)

    def test_a_closed_terminal_stops_the_typing(self):
        signal.signal(signal.SIGHUP, signal.SIG_DFL)
        self.mac.at_time.append((self.mac.clock() + 1, self.hang_up))
        with open(os.devnull, "w") as null:
            typed = self.type_to(null)
        self.assertGreater(len(typed), 0)
        self.assertLess(len(typed), 400)

    def hang_up(self):
        self.assertNotEqual(signal.getsignal(signal.SIGHUP), signal.SIG_DFL)
        os.kill(os.getpid(), signal.SIGHUP)

    def test_nohup_keeps_its_meaning(self):
        signal.signal(signal.SIGHUP, signal.SIG_IGN)
        self.mac.at_time.append((self.mac.clock() + 1, lambda: os.kill(os.getpid(), signal.SIGHUP)))
        with open(os.devnull, "w") as null:
            self.assertEqual(self.type_to(null), self.TEXT)


class SlowAppTest(MacTest):
    SECRET = "x" * 40

    def front(self):
        return self.mac.do("front")

    def landed(self, secure):
        return "".join(e.get("text") or "" for e in self.front()["landed"] if e["secure"] == secure)

    def stalling_app(self, seconds, password):
        self.mac.reload()
        self.mac.set("secure", False)
        self.mac.set("handling", seconds)
        self.mac.set("passwordNext", password)
        self.mac.do("reset_front")
        self.mac.advance(6)
        return self.hello()

    def test_no_character_reaches_a_password_field_of_an_app_that_stalls_after_the_key(self):
        for stall in (0.1, 0.2, 0.3, 0.5, 1, 2.5):
            for before, key in (("user\n", None), ("user\t", None), ("", "return"), ("", "tab")):
                with self.subTest(stall=stall, before=before, key=key):
                    session = self.stalling_app(stall, True)
                    if key:
                        self.assertTrue(self.send(session, "key", combo=key)["ok"])
                    self.assertRefused(self.type(session, before + self.SECRET))
                    self.mac.advance(5)
                    self.assertEqual(self.landed(True), "")

    def test_an_app_that_was_stalled_before_the_key_may_answer_before_it_handles_the_key(self):
        for step in range(40):
            stall = 0.2 + step * 0.01
            with self.subTest(stall=stall):
                session = self.stalling_app(0.1, True)
                self.mac.do("stall", stall)
                self.assertTrue(self.send(session, "key", combo="tab")["ok"])
                self.assertRefused(self.type(session, self.SECRET))
                self.mac.advance(5)
                self.assertEqual(self.landed(True), "")

    def test_no_character_reaches_a_password_field_of_an_app_that_was_just_opened(self):
        for op in ("launch", "spawn"):
            for appears, waits in ((0.1, 0), (0.1, 0.05), (0.5, 0.8)):
                with self.subTest(op=op, appears=appears, waits=waits):
                    session = self.stalling_app(0, False)
                    self.mac.set("opens", {"after": appears, "stall": 1})
                    self.assertTrue(self.send(session, op, app="App")["ok"])
                    self.mac.advance(waits)
                    self.assertRefused(self.type(session, self.SECRET))
                    self.mac.advance(5)
                    self.assertEqual(self.landed(True), "")

    def test_two_answers_from_two_apps_are_not_enough(self):
        for step in range(5):
            appears = 0.205 + step * 0.005
            with self.subTest(appears=appears):
                session = self.stalling_app(0, False)
                self.mac.set("opens", {"after": appears, "stall": 0.02, "answersEarly": True})
                self.assertTrue(self.send(session, "launch", app="App")["ok"])
                self.assertRefused(self.type(session, self.SECRET))
                self.assertEqual(self.landed(True) + self.landed(False), "")

    def test_the_guards_hold_after_the_last_answer(self):
        for guard, request in [(g, n) for g in ("secureAtRequest", "ownerAtRequest") for n in range(1, 11)]:
            with self.subTest(guard, request=request):
                session = self.stalling_app(0, False)
                self.mac.set(guard, request)
                self.assertTrue(self.send(session, "key", combo="tab")["ok"])
                self.assertRefused(self.type(session, self.SECRET))
                self.assertEqual(self.landed(True) + self.landed(False), "")
                self.mac.set(guard, 0)

    def test_text_with_many_waits_ends_with_a_count_before_the_client_gives_up(self):
        self.mac.set("lag", 0.005)
        for lines, width, stall in ((60, 20, 0.5), (40, 40, 0.5), (12, 40, 2.9)):
            with self.subTest(lines=lines, width=width, stall=stall):
                self.stalling_app(stall, False)
                text = ("x" * width + "\n") * lines
                before = len(self.mac.posted())
                with self.assertRaises(machands.HandsError) as stopped:
                    with machands.Session("cli") as session:
                        session("type", text=text)
                count = len(self.mac.typed(since=before))
                self.assertGreater(count, 0)
                self.assertIn("typed %d of %d characters" % (count, len(text)), str(stopped.exception))
                self.mac.advance(60)
                self.assertEqual(len(self.mac.typed(since=before)), count)

    def test_text_goes_on_whole_once_a_stalled_app_answers(self):
        text = "user\n" + self.SECRET + "\t" + self.SECRET
        for stall in (0.1, 0.5, 2):
            with self.subTest(stall=stall):
                session = self.stalling_app(stall, False)
                self.assertEqual(self.type(session, text).get("typed"), len(text))
                self.mac.advance(5)
                self.assertEqual(self.landed(False), text.replace("\n", ""))

    def test_typing_stops_with_a_count_when_the_app_never_answers(self):
        def dead(session):
            self.mac.set("handling", 600)

        def without_accessibility(session):
            self.mac.set("noAccessibility", True)

        for app, typed in ((dead, 5), (without_accessibility, 0)):
            with self.subTest(app.__name__):
                session = self.stalling_app(0, False)
                app(session)
                started = self.mac.clock()
                reply = self.type(session, "user\n" + self.SECRET)
                self.assertFalse(reply["ok"])
                self.assertIn("typed %d of 45 characters" % typed, reply["error"])
                self.assertEqual(len(self.landed(False)) + self.landed(False).count("\n"), min(typed, 4))
                self.assertLess(self.mac.clock() - started, 4)
                again = self.type(session, self.SECRET)
                self.assertIn("typed 0 of 40 characters", again["error"])
                self.mac.advance(700)
                self.assertNotIn("x", self.landed(False) + self.landed(True))

    def test_waiting_for_the_app_blocks_hammerspoon_only_briefly(self):
        session = self.stalling_app(1, False)
        self.assertTrue(self.type(session, "user\n" + self.SECRET)["ok"])
        self.assertGreater(self.front()["longestWait"], 0)
        self.assertLessEqual(self.front()["longestWait"], 0.05)

    def test_the_owner_stops_the_typing_while_the_app_is_stalled(self):
        session = self.stalling_app(1, False)
        job = self.send(session, "type", text="user\n" + self.SECRET)
        self.mac.advance(0.6)
        self.mac.do("owner", "keyDown")
        self.assertRefused(self.finish(job))
        self.mac.advance(5)
        self.assertNotIn("x", self.landed(False))

    def test_a_password_field_without_secure_input_is_refused_too(self):
        session = self.stalling_app(0, False)
        self.mac.do("subrole", "AXSecureTextField")
        self.assertTrue(self.send(session, "key", combo="tab")["ok"])
        self.assertRefused(self.type(session, self.SECRET))
        self.assertNotIn("x", self.landed(False))

    def test_an_app_that_cannot_name_its_focused_element_gets_no_text(self):
        for error in ("Function or method not implemented", "Requested value does not exist", "Messaging failed"):
            for op, args in (("key", {"combo": "tab"}), ("click", {"x": 10, "y": 10})):
                with self.subTest(error=error, op=op):
                    session = self.stalling_app(0, False)
                    self.mac.do("unnamed_element", error)
                    self.assertTrue(self.send(session, op, **args)["ok"])
                    self.assertIn("typed 0 of 40", self.type(session, self.SECRET)["error"])
                    self.assertIn("typed 5 of 45", self.type_after_a_plain_start(error)["error"])

    def type_after_a_plain_start(self, error):
        session = self.stalling_app(0, False)
        self.mac.do("unnamed_element", error)
        return self.type(session, "user\t" + self.SECRET)

    def test_an_app_that_answers_without_a_focused_element_gets_the_text(self):
        session = self.stalling_app(0, False)
        self.mac.do("focused_element", False)
        self.assertEqual(self.type(session, "user\n" + self.SECRET).get("sent"), 45)
        self.mac.advance(1)
        self.assertEqual(self.landed(False), "user" + self.SECRET)

    def test_plain_text_waits_for_a_stalled_app_and_arrives_whole(self):
        for stall, at in [(s, a) for s in (0.02, 0.5, 1, 2.8) for a in (0.5, 0.503)]:
            with self.subTest(stall=stall, at=at):
                session = self.stalling_app(0, False)
                job = self.send(session, "type", text="x" * 400)
                self.mac.advance(at)
                before = len(self.mac.posted())
                self.mac.do("stall", stall)
                self.assertEqual(self.finish(job).get("typed"), 400)
                self.assertEqual(self.landed(False), "x" * 400)
                self.assertLessEqual(sum(e["busy"] for e in self.mac.posted()[before:] if e["kind"] == "keyDown"), 1)
                self.assertLessEqual(self.front()["longestWait"], 0.05)

    def test_a_key_blocks_hammerspoon_only_a_little_while_the_app_stalls(self):
        session = self.stalling_app(0, False)
        self.mac.do("stall", 60)
        self.assertTrue(self.send(session, "key", combo="tab")["ok"])
        self.mac.advance(10)
        self.assertGreater(self.front()["asked"], 3)
        self.assertLess(self.front()["asked"], 15)
        self.assertLessEqual(self.front()["longestWait"], 0.05)

    def test_plain_text_stops_with_a_count_when_the_app_stalls_for_good(self):
        session = self.stalling_app(0, False)
        job = self.send(session, "type", text="x" * 400)
        self.mac.advance(0.5)
        self.mac.do("stall", 6)
        started = self.mac.clock()
        reply = self.finish(job)
        self.assertLess(self.mac.clock() - started, 4)
        self.mac.advance(10)
        count = len(self.landed(False))
        self.assertGreater(count, 0)
        self.assertIn("typed %d of 400 characters" % count, reply["error"])

    def test_an_app_that_answers_slowly_still_gets_the_whole_text_in_time(self):
        for answer in (0.005, 0.02, 0.04, 0.045):
            with self.subTest(answer=answer):
                session = self.stalling_app(0, False)
                self.mac.set("lag", 0.005)
                self.mac.set("answerTime", answer)
                started = self.mac.clock()
                self.assertEqual(self.type(session, "x" * 1500).get("typed"), 1500)
                self.assertLess(self.mac.clock() - started, 24)
                self.mac.set("answerTime", None)
                self.mac.set("lag", 0)


class FieldTest(MacTest):
    TEXT = "x" * 40

    def front(self):
        return self.mac.do("front")

    def landed(self):
        return "".join(e.get("text") or "" for e in self.front()["landed"])

    def fresh(self):
        self.mac.reload()
        self.mac.set("secure", False)
        self.mac.do("page", None)
        self.mac.do("role", "AXTextField", None, None)
        self.mac.set("suggests", None)
        self.mac.do("subrole", None, None)
        self.mac.do("focused_element", True)
        self.mac.do("reset_front")
        self.mac.advance(6)
        return self.hello()

    def assertUnconfirmed(self, reply, sent):
        self.assertFalse(reply["ok"], reply)
        self.assertEqual(reply.get("sent"), sent, reply)
        self.assertIn("sent %d characters, but could not confirm" % sent, reply["error"])
        self.assertIn("Look at the screen before you type again", reply["error"])
        self.assertNotIn("typed %d of" % sent, reply["error"])

    def test_a_page_that_is_late_gets_the_whole_text_or_the_reply_is_no_success(self):
        for late in (0, 0.3, 1, 1.8, 2.6, 3, 60):
            for key in (None, "cmd+h"):
                with self.subTest(late=late, key=key):
                    session = self.fresh()
                    self.mac.do("page", late, 0.1)
                    if key:
                        self.assertTrue(self.send(session, "key", combo=key)["ok"])
                    before = len(self.landed())
                    started = self.mac.clock()
                    reply = self.type(session, self.TEXT)
                    self.assertLess(self.mac.clock() - started, 3.2)
                    self.mac.advance(1)
                    if late < 2:
                        self.assertEqual(reply.get("typed"), 40, reply)
                        self.assertEqual(self.landed()[before:].count("x"), 40)
                    else:
                        self.assertUnconfirmed(reply, 40)

    def test_a_page_that_becomes_ready_partway_is_no_success(self):
        session = self.fresh()
        self.mac.do("page", 2.6, 0)
        self.assertUnconfirmed(self.type(session, "x" * 400), 400)
        self.mac.advance(1)
        self.assertGreater(len(self.landed()), 0)
        self.assertLess(len(self.landed()), 400)

    def test_a_page_that_goes_away_partway_is_no_success(self):
        for text in ("x" * 400, "x" * 399 + "\n"):
            with self.subTest(end=text[-1]):
                session = self.fresh()
                self.mac.do("page", 0, 0, 0.5)
                self.assertUnconfirmed(self.type(session, text), 400)

    def test_an_app_that_never_names_an_element_gets_the_text_without_a_wait(self):
        for role in ("AXApplication", "AXGroup", None):
            with self.subTest(role=role):
                session = self.fresh()
                self.mac.do("role", role, None)
                self.mac.do("focused_element", role is not None)
                started = self.mac.clock()
                self.assertUnconfirmed(self.type(session, "ls\n" + self.TEXT), 43)
                self.assertLess(self.mac.clock() - started, 1.5)
                self.mac.advance(1)
                self.assertEqual(self.landed(), "ls" + self.TEXT)
                self.assertEqual(self.front()["switched"], 0)

    def test_a_page_without_a_field_costs_one_wait_for_all_its_lines(self):
        session = self.fresh()
        self.mac.do("page", 600, 0)
        started = self.mac.clock()
        self.assertUnconfirmed(self.type(session, "xx\n" * 10), 30)
        self.assertLess(self.mac.clock() - started, 2 + 10 * 0.4)

    def test_a_text_that_is_accepted_can_finish_even_after_the_whole_wait(self):
        for text, lag in (("x\n" * 97, 0), ("x\n" * 97, 0.003), ("xxx\n" * 90, 0.003), ("x" * 3000, 0.005)):
            for page in (600, 0):
                with self.subTest(length=len(text), lag=lag, page=page):
                    session = self.fresh()
                    self.mac.set("lag", lag)
                    self.mac.do("page", page, 0)
                    started = self.mac.clock()
                    reply = self.type(session, text)
                    self.mac.set("lag", 0)
                    self.assertLess(self.mac.clock() - started, 27.5)
                    if page:
                        self.assertUnconfirmed(reply, len(text))
                    else:
                        self.assertEqual(reply.get("typed"), len(text), reply)

    def test_the_wait_is_shared_by_all_lines(self):
        session = self.fresh()
        self.mac.do("page", 1.5, 0)
        job = self.send(session, "type", text="x\nx")
        self.mac.advance(1.6)
        self.mac.do("page", 600, 0)
        started = self.mac.clock()
        self.assertUnconfirmed(self.finish(job), 3)
        self.assertLess(self.mac.clock() - started, 1.2)

    def test_a_field_that_becomes_a_password_field_partway_gets_no_return(self):
        session = self.fresh()
        job = self.send(session, "type", text="x" * 100 + "\n" + self.TEXT)
        self.mac.advance(0.15)
        self.mac.do("subrole", "AXSecureTextField", None)
        reply = self.finish(job)
        self.assertRefused(reply)
        self.assertIn("typed 100 of 141 characters", reply["error"])

    def test_an_unusual_element_that_takes_text_is_a_success(self):
        for role, settable, web_id in (
            ("AXWebArea", "AXSelectedText", ""), ("AXGroup", "AXSelectedText", None), ("AXTextArea", None, None),
            ("AXTextField", "AXValue", "name"),
        ):
            with self.subTest(role=role):
                session = self.fresh()
                self.mac.do("role", role, settable, web_id)
                self.assertEqual(self.type(session, self.TEXT).get("typed"), 40)

    def test_an_element_that_takes_no_text_is_no_success(self):
        for role, settable, web_id in (
            ("AXWebArea", None, ""), ("AXTextField", "AXSelectedTextRange", "readonly"), ("AXPopUpButton", "AXSelectedText", "list"),
        ):
            with self.subTest(role=role):
                session = self.fresh()
                self.mac.do("role", role, settable, web_id)
                self.assertUnconfirmed(self.type(session, self.TEXT), 40)

    def test_a_list_of_suggestions_that_takes_the_focus_is_a_success_only_if_the_field_grew(self):
        for key in (None, "tab"):
            for suggests in (True, "lost"):
                with self.subTest(key=key, suggests=suggests):
                    session = self.fresh()
                    if key:
                        self.assertTrue(self.send(session, "key", combo=key)["ok"])
                    self.mac.set("suggests", suggests)
                    reply = self.type(session, self.TEXT)
                    self.mac.set("suggests", None)
                    if suggests == "lost":
                        self.assertUnconfirmed(reply, 40)
                    else:
                        self.assertEqual(reply.get("typed"), 40, reply)

    def test_the_tree_comes_at_once_when_the_role_of_the_app_is_read(self):
        session = self.fresh()
        self.mac.do("page", 0, 2.05)
        started = self.mac.clock()
        self.assertEqual(self.type(session, self.TEXT).get("typed"), 40)
        self.assertLess(self.mac.clock() - started, 0.5)

    def test_a_browser_without_the_switch_names_its_field_once_the_role_is_read(self):
        session = self.fresh()
        self.mac.do("page", 0, 0)
        self.mac.do("no_switch")
        started = self.mac.clock()
        self.assertEqual(self.type(session, self.TEXT).get("typed"), 40)
        self.assertLess(self.mac.clock() - started, 0.5)
        self.assertEqual(self.front()["switched"], 0)

    def test_the_tree_is_switched_on_only_where_the_field_is_not_named(self):
        session = self.fresh()
        self.assertTrue(self.type(session, self.TEXT)["ok"])
        self.assertEqual(self.front()["switched"], 0)
        self.mac.do("page", 0, 0.1)
        self.assertTrue(self.send(session, "key", combo="a")["ok"])
        self.mac.advance(1)
        self.assertEqual(self.front()["switched"], 0)
        for _ in range(2):
            self.assertTrue(self.type(session, self.TEXT)["ok"])
            self.assertEqual(self.front()["switched"], 1)

    def test_a_password_field_that_only_the_tree_names_gets_nothing(self):
        for key in (None, "tab"):
            with self.subTest(key=key):
                session = self.fresh()
                self.mac.do("page", 0, 0.3)
                self.mac.do("subrole", "AXSecureTextField", None)
                if key:
                    self.assertTrue(self.send(session, "key", combo=key)["ok"])
                reply = self.type(session, self.TEXT)
                self.assertRefused(reply)
                self.assertIn("typed 0 of 40 characters", reply["error"])
                self.mac.advance(1)
                self.assertNotIn("x", self.landed())

    def test_the_guards_hold_while_the_field_is_looked_up(self):
        for guard in ("secureAtRequest", "ownerAtRequest"):
            for late in (0, 1):
                for request in range(1, 7):
                    with self.subTest(guard, late=late, request=request):
                        session = self.fresh()
                        self.mac.do("page", late, 0)
                        self.mac.set(guard, request)
                        reply = self.type(session, self.TEXT)
                        self.mac.set(guard, 0)
                        self.assertRefused(reply)
                        self.assertIn("typed 0 of 40", reply["error"])
                        self.assertNotIn("x", self.landed())

    def test_a_field_that_does_not_answer_at_first_is_a_success(self):
        for stall in (0.1, 1):
            with self.subTest(stall=stall):
                session = self.fresh()
                self.mac.do("stall", stall)
                self.assertEqual(self.type(session, self.TEXT).get("typed"), 40)
                self.assertLessEqual(self.front()["longestWait"], 0.05)

    def test_the_command_ends_with_its_own_exit_code(self):
        self.fresh()
        self.mac.do("focused_element", False)
        with tempfile.TemporaryFile("w+") as stderr, mock.patch.object(sys, "stderr", stderr):
            with self.assertRaises(SystemExit) as ended:
                machands.main(["type", self.TEXT])
            stderr.seek(0)
            self.assertIn("sent 40 characters, but could not confirm", stderr.read())
        self.assertEqual(ended.exception.code, 3)

    def test_serve_and_mcp_say_that_it_is_no_success(self):
        self.fresh()
        self.mac.do("focused_element", False)
        body = json.dumps({"op": "type", "text": self.TEXT}).encode()
        frame = self.piped(lambda: machands.serve(None), struct.pack(">I", len(body)) + body)
        self.assertUnconfirmed(json.loads(frame[4:]), 40)
        line = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "type_text", "arguments": {"text": self.TEXT},
        }})
        result = json.loads(self.piped(machands.mcp, line.encode() + b"\n"))["result"]
        self.assertTrue(result["isError"])
        self.assertTrue(result["content"][0]["text"].startswith("sent 40 characters, but could not confirm"))


class TargetTest(MacTest):
    def received(self):
        return sum(1 for e in self.mac.posted() if e["kind"] == "keyDown" and e.get("text"))

    def pid(self):
        return self.mac.do("front")["pid"]

    def opens(self, after, **more):
        self.mac.set("opens", dict({"after": after, "stall": 0, "answersEarly": True}, **more))

    def open(self, session, op="launch", **args):
        return self.finish(self.send(session, op, **dict({"app": "App"}, **args)))

    def assertTyped(self, reply, typed, length):
        self.assertFalse(reply["ok"], reply)
        self.assertRegex(reply["error"], "; typed %d of %d characters$" % (typed, length))

    def fresh(self):
        self.mac.reload()
        for flag in ("secure", "stopFile", "locked", "windowless"):
            self.mac.set(flag, False)
        self.mac.advance(6)
        return self.hello()

    def test_open_returns_once_the_app_is_in_front_and_the_text_goes_there(self):
        for op in ("launch", "spawn"):
            for appears in (0.1, 0.5, 2, 15):
                with self.subTest(op=op, appears=appears):
                    session = self.fresh()
                    self.opens(appears, stall=60)
                    old = self.pid()
                    self.assertTrue(self.open(session, op)["ok"])
                    self.assertNotEqual(self.pid(), old)
                    before = self.received()
                    self.assertTrue(self.type(session, "x" * 40)["ok"])
                    self.assertEqual(self.received() - before, 40)

    def test_every_input_is_refused_while_an_app_is_being_opened(self):
        session = self.hello()
        self.opens(2, stall=60)
        job = self.send(session, "launch", app="App")
        self.mac.advance(0.3)
        for op, args in INPUTS + [("launch", {"app": "App"}), ("bring", {"address": 77})]:
            with self.subTest(op):
                self.assertRefused(self.send(session, op, **args))
        self.assertEqual(self.mac.posted(), [])
        self.assertTrue(self.finish(job)["ok"])

    def test_open_fails_with_a_reason_and_no_text_follows(self):
        for how, reason in (
            ({"never": True}, "within 20s, and Before is in front"), ({"fails": "Unable to find application named 'App'"}, "Unable to find"),
        ):
            with self.subTest(reason):
                session = self.fresh()
                self.opens(0.1, **how)
                started, reply = self.mac.clock(), self.open(session)
                self.assertFalse(reply["ok"])
                self.assertIn(reason, reply["error"])
                self.assertLess(self.mac.clock() - started, 22)
                before = self.received()
                again = self.type(self.hello(), "x" * 40)
                self.assertRefused(again)
                self.assertTyped(again, 0, 40)
                self.assertEqual(self.received(), before)

    def running_app(self, behind=False):
        session = self.fresh()
        if not behind:
            self.mac.do("other_app", "App")
        return session

    def windows_since(self, before):
        return [e["window"] for e in self.mac.posted()[before:] if e["kind"] == "keyDown"]

    def test_a_document_in_a_running_app_gets_the_text_in_its_new_window(self):
        for behind in (False, True):
            for appears in (0.02, 0.1, 0.2, 0.3, 0.4, 0.6, 0.7, 0.9, 1.2, 1.9):
                for waits in (0, 1):
                    with self.subTest(behind=behind, appears=appears, waits=waits):
                        session = self.running_app(behind)
                        self.opens(appears, document="window", behind=behind)
                        reply = self.open(session, url="/tmp/b.txt")
                        self.assertTrue(reply["ok"], reply)
                        self.assertNotIn("note", reply)
                        self.mac.advance(waits)
                        before = len(self.mac.posted())
                        self.assertTrue(self.type(session, "x" * 40)["ok"])
                        windows = self.windows_since(before)
                        self.assertEqual(len(windows), 40)
                        self.assertEqual(len(set(windows)), 1)
                        self.assertGreater(windows[0], 1)

    def test_a_document_without_a_new_window_leaves_the_text_out_until_the_agent_clicks(self):
        for behind, document, appears in (
            (False, "tab", 0.1), (True, "tab", 0.1), (False, "window", 2.6), (True, "window", 5), (False, "window", 6),
        ):
            for waits in (0, 1, 8):
                with self.subTest(behind=behind, document=document, appears=appears, waits=waits):
                    session = self.running_app(behind)
                    self.opens(appears, document=document, behind=behind)
                    started = self.mac.clock()
                    reply = self.open(session, url="http://localhost/")
                    self.assertIn("App showed no new window within 2s", reply["note"])
                    self.assertLess(self.mac.clock() - started, 5)
                    self.mac.advance(waits)
                    before = len(self.mac.posted())
                    refused = self.type(session, "x" * 40)
                    self.assertRefused(refused)
                    self.assertTyped(refused, 0, 40)
                    self.assertEqual(self.windows_since(before), [])
                    self.assertTrue(self.send(session, "click", x=10, y=10)["ok"])
                    self.mac.advance(7)
                    self.assertTrue(self.type(session, "x" * 40)["ok"] or appears > waits + 2)

    def test_an_older_window_of_hammerspoon_never_stands_in_for_a_late_helper(self):
        for helper, document, noted in (
            (0.3, "tab", True), (1.5, "tab", True), (60, "tab", True), (0.3, "window", False), (1.5, "window", False),
        ):
            for behind in (False, True):
                with self.subTest(helper=helper, document=document, behind=behind):
                    session = self.running_app(behind)
                    self.mac.set("olderOwnWindows", [[1440, 900], [44, 44], [1, 900]])
                    self.mac.set("helperAfter", helper)
                    self.opens(0.3, document=document, behind=behind)
                    started = self.mac.clock()
                    reply = self.open(session, url="/tmp/b.txt")
                    self.assertTrue(reply["ok"], reply)
                    self.assertEqual("note" in reply, noted, reply)
                    self.assertLess(self.mac.clock() - started, 5)
                    before = len(self.mac.posted())
                    text = self.type(session, "x" * 40)
                    self.assertEqual(text["ok"], not noted, text)
                    self.assertEqual(len(self.windows_since(before)), 0 if noted else 40)
                    self.assertNotIn(1, self.windows_since(before))

    def test_a_document_that_was_open_in_another_window_gets_the_text(self):
        session = self.running_app()
        self.opens(0.3, document="raised")
        self.assertNotIn("note", self.open(session, url="/tmp/b.txt"))
        before = len(self.mac.posted())
        self.assertTrue(self.type(session, "x" * 40)["ok"])
        self.assertEqual(self.windows_since(before), [0] * 40)

    def test_a_running_app_without_a_document_is_ready_at_once(self):
        session = self.running_app()
        self.opens(0.1, document="tab")
        started = self.mac.clock()
        self.assertNotIn("note", self.open(session))
        self.assertLess(self.mac.clock() - started, 0.5)
        self.assertTrue(self.type(session, "x" * 40)["ok"])

    def test_a_new_app_with_a_document_is_ready_with_its_first_window(self):
        session = self.fresh()
        self.opens(0.5, stall=60)
        self.assertNotIn("note", self.open(session, url="/tmp/b.txt"))
        self.assertTrue(self.type(session, "x" * 40)["ok"])

    def test_open_waits_for_the_open_command_to_succeed(self):
        for args in ({}, {"url": "/tmp/none.txt"}):
            with self.subTest(args):
                session = self.running_app()
                self.opens(0, fails="The file does not exist.", exitsAfter=1)
                reply = self.open(session, **args)
                self.assertFalse(reply["ok"], reply)
                self.assertIn("does not exist", reply["error"])

    def test_open_ends_with_its_client_and_with_the_owner(self):
        for trip in (lambda s: self.send(s, "bye"), lambda s: self.mac.do("owner", "keyDown"), lambda s: None):
            session = self.fresh()
            self.opens(8, stall=60)
            job = self.send(session, "launch", app="App")
            self.mac.advance(0.2)
            trip(session)
            self.mac.advance(6)
            self.assertFalse(self.finish(job)["ok"])
            before = self.received()
            self.assertTyped(self.type(self.hello(), "x" * 40), 0, 40)
            self.assertEqual(self.received(), before)

    def test_the_target_outlives_the_session_and_a_stale_one_is_refused(self):
        self.opens(0.1, stall=60)
        self.assertTrue(self.open(self.hello())["ok"])
        self.assertTrue(self.type(self.hello(), "x" * 5)["ok"])
        for switch in (lambda: self.mac.do("other_app", "Other"), lambda: self.mac.do("new_window")):
            self.assertTrue(self.open(self.hello())["ok"])
            switch()
            self.mac.do("owner", "leftMouseDown", 300, 300)
            self.mac.advance(6)
            before, front = self.received(), self.pid()
            for _ in range(2):
                reply = self.type(self.hello(), "x" * 40)
                self.assertRefused(reply)
                self.assertTyped(reply, 0, 40)
                self.assertNotIn("last characters", reply["error"])
            self.assertEqual((self.received(), self.pid()), (before, front))

    def test_the_text_stops_when_another_window_takes_the_focus(self):
        for name, args, strays in (("other_app", ("Other",), 0), ("new_window", (), 1)):
            for at in (0.3, 0.303, 0.7, 0.703, 1.5, 1.503):
                with self.subTest(name, at=at):
                    session = self.fresh()
                    old, before = self.pid(), len(self.mac.posted())
                    job = self.send(session, "type", text="x" * 600)
                    self.mac.advance(at)
                    self.mac.do(name, *args)
                    window = self.mac.posted()[-1]["window"]
                    reply = self.finish(job)
                    events = [e for e in self.mac.posted()[before:] if e["kind"] == "keyDown"]
                    self.assertRefused(reply)
                    self.assertGreater(len(events), 0)
                    self.assertTyped(reply, len(events), 600)
                    self.assertIn("may have got the last characters", reply["error"])
                    self.assertLessEqual(sum((e["pid"], e["window"]) != (old, window) for e in events), strays)

    def test_every_refusal_says_how_much_was_typed(self):
        trips = {
            "stop file": lambda s: self.mac.set("stopFile", True),
            "secure input": lambda s: self.mac.set("secure", True),
            "the owner pressed a key": lambda s: self.mac.do("owner", "keyDown"),
            "the screen is locked": lambda s: self.mac.set("locked", True),
            "takeover watch": lambda s: self.mac.do("tap_off"),
            "its session ended": lambda s: self.send(s, "bye"),
            "its client gave up": None,
        }
        for reason, trip in trips.items():
            for at in (0, 0.4):
                with self.subTest(reason, at=at):
                    session = self.fresh()
                    before = self.received()
                    job = self.send(session, "type", text="x" * 400)
                    self.mac.advance(at)
                    if trip:
                        trip(session)
                        reply = self.finish(job)
                        self.assertIn(reason, reply["error"])
                    else:
                        reply = {"ok": False, "error": "; " + self.mac.raw({"op": "cancel", "job": job["pending"]})["count"]}
                    self.assertTyped(reply, self.received() - before, 400)
                    self.assertEqual(self.received() == before, at == 0)

    def test_a_refusal_before_the_first_character_says_zero(self):
        self.assertTyped(self.type("gone", "abc"), 0, 3)
        self.assertTyped(self.type(self.hello(), "x" * 8000), 0, 8000)
        self.mac.set("stopFile", True)
        self.assertTyped(self.type(self.hello(), "abc"), 0, 3)

    def test_the_agents_own_input_moves_the_target(self):
        for op, args in (("key", {"combo": "cmd+tab"}), ("click", {"x": 10, "y": 10})):
            for waits in (0, 3):
                with self.subTest(op, waits=waits):
                    session = self.fresh()
                    self.assertTrue(self.type(session, "abc")["ok"])
                    self.assertTrue(self.send(session, op, **args)["ok"])
                    self.mac.do("other_app_after", 0.05, "Other")
                    self.mac.advance(waits)
                    before = len(self.mac.posted())
                    self.assertTrue(self.type(session, "x" * 40)["ok"])
                    pids = [e["pid"] for e in self.mac.posted()[before:] if e["kind"] == "keyDown"]
                    self.assertEqual(pids, [self.pid()] * 40)

    def test_a_window_that_came_after_the_agents_input_settled_is_refused(self):
        session = self.fresh()
        self.assertTrue(self.send(session, "key", combo="tab")["ok"])
        self.mac.advance(1)
        self.mac.do("other_app", "Other")
        self.assertTyped(self.type(session, "x" * 40), 0, 40)

    def test_an_owner_event_before_the_input_settled_leaves_no_target(self):
        session = self.fresh()
        self.assertTrue(self.send(session, "key", combo="tab")["ok"])
        self.mac.advance(0.1)
        self.mac.do("owner", "keyDown")
        self.mac.advance(6)
        self.assertTyped(self.type(self.hello(), "x" * 40), 0, 40)
        self.assertTrue(self.send(self.hello(), "click", x=10, y=10)["ok"])
        self.assertTrue(self.type(self.hello(), "x" * 40)["ok"])

    def test_two_answers_from_two_windows_are_not_enough(self):
        for step in range(8):
            with self.subTest(step):
                session = self.fresh()
                self.assertTrue(self.send(session, "key", combo="cmd+tab")["ok"])
                self.mac.do("other_app_after", 0.2 + step * 0.005, "Other")
                before = len(self.mac.posted())
                self.type(session, "x" * 40)
                pids = {e["pid"] for e in self.mac.posted()[before:]}
                self.assertLessEqual(len(pids), 1)

    def test_bring_waits_for_its_window(self):
        for delay in (0, 1, 5):
            with self.subTest(delay):
                session = self.fresh()
                self.mac.set("bringAfter", delay)
                self.assertTrue(self.open(session, "bring", address=77)["ok"])
                self.assertTrue(self.type(session, "x" * 40)["ok"])
                self.assertEqual({e["window"] for e in self.mac.posted()[-80:]}, {77})

    def test_an_app_without_windows_is_held_by_the_app_alone(self):
        session = self.fresh()
        self.mac.set("windowless", True)
        self.opens(0.1, stall=60)
        self.assertTrue(self.open(session)["ok"])
        self.assertTrue(self.type(session, "x" * 40)["ok"])
        job = self.send(session, "type", text="x" * 400)
        self.mac.advance(0.4)
        before = self.received()
        self.mac.do("other_app", "Other")
        self.assertRefused(self.finish(job))
        self.assertEqual(self.received(), before)

    def test_a_panel_that_takes_the_keyboard_without_its_app_in_front(self):
        for at in (0.3, 0.303, 0.7, 0.703):
            with self.subTest(at=at):
                session = self.fresh()
                before = len(self.mac.posted())
                job = self.send(session, "type", text="x" * 400)
                self.mac.advance(at)
                self.mac.set("panel", 77)
                reply = self.finish(job)
                self.assertRefused(reply)
                self.assertIn("Panel has the keyboard", reply["error"])
                events = [e for e in self.mac.posted()[before:] if e["kind"] == "keyDown"]
                self.assertTyped(reply, len(events), 400)
                self.assertLessEqual(sum(e.get("panel") == 77 for e in events), 1)
                self.assertTyped(self.type(session, "x" * 40), 0, 40)
                self.assertTrue(self.send(session, "key", combo="cmd+space")["ok"])
                self.assertTrue(self.type(session, "x" * 40)["ok"])
                self.mac.set("panel", None)

    def test_open_does_not_take_an_app_whose_keyboard_a_panel_holds(self):
        session = self.fresh()
        self.opens(0.1, stall=60)
        self.mac.set("panel", 77)
        job = self.send(session, "launch", app="App")
        for _ in range(20):
            self.mac.advance(0.1)
            self.assertIn("pending", self.mac.raw({"op": "result", "job": job["pending"]}))
        self.mac.set("panel", None)
        self.assertTrue(self.finish(job)["ok"])

    def test_bring_works_for_an_app_without_windows(self):
        session = self.fresh()
        self.mac.set("windowless", True)
        self.assertTrue(self.open(session, "bring", address=77)["ok"])
        self.assertTrue(self.type(session, "x" * 40)["ok"])

    def test_a_text_cancelled_before_its_first_character_does_not_lose_the_target(self):
        session = self.fresh()
        self.assertTrue(self.send(session, "click", x=10, y=10)["ok"])
        job = self.send(session, "type", text="x" * 40)
        self.assertIn("typed 0 of 40", self.mac.raw({"op": "cancel", "job": job["pending"]})["count"])
        self.mac.advance(5)
        self.mac.do("other_app", "Other")
        self.assertTyped(self.type(session, "x" * 20), 0, 20)

    def test_an_app_that_comes_right_after_a_slow_answer_gets_nothing(self):
        for step in range(40):
            with self.subTest(step):
                session = self.fresh()
                self.mac.set("answerTime", 0.02)
                old, before = self.pid(), len(self.mac.posted())
                job = self.send(session, "type", text="x" * 200)
                self.mac.do("other_app_after", 0.2 + step * 0.001, "Other")
                reply = self.finish(job)
                self.mac.set("answerTime", None)
                self.assertRefused(reply)
                self.assertEqual({e["pid"] for e in self.mac.posted()[before:]}, {old})

    def test_ctrl_c_prints_the_count_and_ends_by_sigint(self):
        read_end, write_end = os.pipe()
        self.mac.at_time.append((self.mac.clock() + 1, lambda: os.kill(os.getpid(), signal.SIGINT)))
        child = os.fork()
        if child == 0:
            try:
                signal.signal(signal.SIGINT, signal.default_int_handler)
                sys.stderr = os.fdopen(write_end, "w")
                machands.main(["type", "x" * 1000])
            finally:
                os._exit(99)
        self.mac.at_time.clear()
        os.close(write_end)
        with os.fdopen(read_end) as stderr:
            printed = stderr.read()
        _, status = os.waitpid(child, 0)
        self.assertTrue(os.WIFSIGNALED(status), status)
        self.assertEqual(os.WTERMSIG(status), signal.SIGINT)
        received = self.received()
        self.assertGreater(received, 0)
        self.assertEqual(printed, "machands: interrupted; typed %d of 1000 characters\n" % received)
        self.mac.advance(5)
        self.assertEqual(self.received(), received)

    def test_ctrl_c_ends_a_bash_loop_before_its_second_text(self):
        with tempfile.TemporaryDirectory() as folder:
            log, stand_in = Path(folder, "log"), Path(folder, "hs")
            log.touch()
            stand_in.write_text(STAND_IN_FOR_HS % (sys.executable, str(log), machands.VERSION))
            stand_in.chmod(0o755)
            env = dict(os.environ, MACHANDS_HS=str(stand_in), PYTHONDONTWRITEBYTECODE="1")
            loop = 'for text in one two three; do "%s" "%s" type $text; done' % (sys.executable, MACOS / "machands")
            child, terminal = pty.fork()
            if child == 0:
                try:
                    signal.signal(signal.SIGINT, signal.SIG_DFL)
                    os.execvpe("bash", ["bash", "-c", loop], env)
                finally:
                    os._exit(99)
            self.addCleanup(os.close, terminal)
            deadline = time.monotonic() + 20
            while "result" not in log.read_text() and time.monotonic() < deadline:
                time.sleep(0.02)
            os.write(terminal, b"\x03")
            printed = b""
            while time.monotonic() < deadline and "type two" not in log.read_text():
                if not select.select([terminal], [], [], 0.05)[0]:
                    continue
                try:
                    chunk = os.read(terminal, 4096)
                except OSError:
                    break
                if not chunk:
                    break
                printed += chunk
            else:
                os.killpg(child, signal.SIGKILL)
            _, status = os.waitpid(child, 0)
            requests = log.read_text().split("\n")
        self.assertEqual([r for r in requests if r.startswith("type")], ["type one"])
        self.assertIn("cancel ", requests)
        self.assertIn(b"machands: interrupted; typed 1 of 3 characters", printed)
        self.assertTrue(os.WIFSIGNALED(status), status)
        self.assertEqual(os.WTERMSIG(status), signal.SIGINT)

    def test_the_client_adds_the_count_to_its_own_stop(self):
        self.mac.set("lag", 0.1)
        with mock.patch.object(machands, "JOB_TIMEOUT", 5):
            with machands.Session("cli") as session:
                with self.assertRaises(machands.HandsError) as stopped:
                    session("type", text="x" * 1000)
        self.assertIn("did not finish in time; typed %d of 1000 characters" % self.received(), str(stopped.exception))


class LatchTest(MacTest):
    def test_the_frame_of_an_idle_latched_session_goes_away(self):
        session = self.hello()
        self.mac.do("owner", "keyDown")
        self.assertEqual(self.mac.do("look")["frames"], 1)
        self.mac.advance(400)
        self.assertEqual(self.mac.do("look")["frames"], 0)
        self.assertRefused(self.send(session, "click", x=10, y=10))


class ProcessTimeoutTest(MacTest):
    ACTIONS = [
        ("click", {"x": 10, "y": 10}),
        ("key", {"combo": "return"}),
        ("ax_press", {"id": 1}),
        ("type", {"text": "a\nb" * 20}),
        ("launch", {"app": "App"}),
        ("launch", {"app": "App", "url": "/tmp/b.txt"}),
        ("bring", {"address": 77}),
    ]

    def begin(self):
        self.mac.reload()
        for flag in ("secure", "stopFile"):
            self.mac.set(flag, False)
        self.mac.advance(6)
        self.mac.set("opens", {"after": 0.1, "stall": 60, "answersEarly": True})
        session = self.hello()
        self.assertTrue(self.finish(self.send(session, "tree"))["ok"])
        self.mac.set("processTimeout", 1)
        return session

    def assertKept(self):
        self.assertEqual(self.mac.do("look")["processTimeout"], 1)
        self.mac.advance(6)
        self.assertEqual(self.mac.do("look")["processTimeout"], 1)

    def test_an_action_leaves_the_timeout_of_the_whole_process_alone(self):
        for op, args in self.ACTIONS:
            with self.subTest(op, **args):
                reply = self.finish(self.send(self.begin(), op, **args))
                self.assertTrue(reply["ok"], reply)
                self.assertKept()

    def test_an_action_that_ends_in_an_error_leaves_it_alone_too(self):
        for op, args in self.ACTIONS:
            with self.subTest(op, **args):
                session = self.begin()
                self.mac.set("stopFile", True)
                self.assertRefused(self.finish(self.send(session, op, **args)))
                self.assertKept()

    def long_waits(self):
        return [w for w in self.mac.do("front")["panelWaits"] if w > 0.05]

    def in_panel(self):
        self.addCleanup(self.mac.set, "panel", None)
        self.mac.set("panel", 77)

    def test_a_stall_of_the_panel_that_gets_the_text_never_blocks_for_long(self):
        for stall, whole in ((2, True), (60, False)):
            with self.subTest(stall=stall):
                self.mac.set("panel", None)
                session = self.begin()
                self.in_panel()
                self.assertTrue(self.finish(self.send(session, "key", combo="cmd+space"))["ok"])
                before = len(self.mac.typed())
                job = self.send(session, "type", text="x" * 400)
                self.mac.advance(0.5)
                self.mac.do("stall_panel", stall)
                reply = self.finish(job)
                typed = len(self.mac.typed()) - before
                self.assertEqual(reply["ok"], whole, reply)
                self.assertGreater(typed, 0)
                if not whole:
                    self.assertIn("did not answer for 3s", reply["error"])
                    self.assertIn("typed %d of 400" % typed, reply["error"])
                self.assertGreater(max(self.mac.do("front")["panelWaits"]), 0)
                self.assertEqual(self.long_waits(), [])
                self.assertKept()
                self.mac.do("stall_panel", 0)

    def test_a_stalled_panel_that_appears_blocks_once_and_not_on_each_try(self):
        session = self.begin()
        job = self.send(session, "type", text="x" * 200)
        self.mac.advance(0.5)
        self.in_panel()
        self.mac.do("stall_panel", 60)
        reply = self.finish(job)
        self.assertIn("did not answer for 3s", reply["error"])
        self.assertEqual(self.long_waits(), [1])

    def test_open_waits_for_a_stalled_panel_without_blocking_most_of_the_time(self):
        session = self.begin()
        self.in_panel()
        self.mac.do("stall_panel", 60)
        self.assertFalse(self.finish(self.send(session, "launch", app="App"))["ok"])
        self.assertLessEqual(len(self.long_waits()), 6)
        self.mac.do("stall_panel", 0)
        self.mac.set("panel", None)
        self.mac.advance(6)
        self.assertTrue(self.finish(self.send(session, "launch", app="App"))["ok"])

    def test_a_text_or_an_open_that_fails_partway_leaves_it_alone_too(self):
        for name, op, args, fault in (
            ("app stalls", "type", {"text": "x" * 200}, lambda: self.mac.do("stall", 60)),
            ("other app", "type", {"text": "x" * 200}, lambda: self.mac.do("other_app_after", 0.3, "Other")),
            ("stopped", "type", {"text": "x" * 200}, lambda: self.mac.at_time.append((self.mac.clock() + 0.5, lambda: self.mac.set("stopFile", True)))),
            ("not found", "launch", {"app": "App"}, lambda: self.mac.set("opens", {"after": 0.1, "stall": 0, "fails": "Unable to find"})),
            ("never in front", "launch", {"app": "App"}, lambda: self.mac.set("opens", {"after": 0.1, "stall": 0, "never": True})),
        ):
            with self.subTest(name):
                session = self.begin()
                fault()
                self.assertFalse(self.finish(self.send(session, op, **args))["ok"])
                self.assertKept()


class ScrollTest(MacTest):
    def scrolled(self, since=0):
        return [(e["offsets"], e["unit"]) for e in self.mac.posted()[since:] if e["kind"] == "scrollWheel"]

    def scroll(self, session, **args):
        before = len(self.mac.posted())
        self.assertTrue(self.finish(self.send(session, "scroll", **args))["ok"])
        return self.scrolled(since=before)

    def test_a_plain_scroll_stays_as_it_was(self):
        session = self.hello()
        for args, lines in (
            ({"notches": 3}, -9), ({"notches": -3}, 9), ({"notches": 2000}, -6000), ({"notches": 2.5}, -6), ({"notches": "3"}, -9),
            ({"notches": "many"}, 0), ({}, 0), ({"lines": 4}, 4), ({"lines": -4}, -4), ({"lines": 2.5}, 2),
            ({"notches": 1, "axis": None, "pixels": None, "flick": None, "duration": None, "lines": None, "x": None, "y": None}, -3),
        ):
            with self.subTest(args):
                self.assertEqual(self.scroll(session, **args), [([0, lines], "line")])
        self.assertEqual({e["kind"] for e in self.mac.posted()}, {"scrollWheel"})

    def test_every_amount_goes_along_its_axis_in_its_direction(self):
        session = self.hello()
        for amount, unit, size in (
            ({"notches": 2}, "line", -6), ({"notches": -2}, "line", 6), ({"pixels": 40}, "pixel", -40), ({"pixels": -40.0}, "pixel", 40),
            ({"lines": 2}, "line", 2), ({"lines": -2}, "line", -2), ({"notches": 1000}, "line", -3000), ({"notches": -1000}, "line", 3000),
            ({"pixels": 100000}, "pixel", -100000), ({"pixels": -100000}, "pixel", 100000), ({"notches": 2, "flick": False}, "line", -6),
        ):
            with self.subTest(amount):
                self.assertEqual(self.scroll(session, axis="vertical", **amount), [([0, size], unit)])
                self.assertEqual(self.scroll(session, axis="horizontal", **amount), [([size, 0], unit)])
        self.assertEqual(self.scroll(session, pixels=40), [([0, -40], "pixel")])

    def test_a_scroll_over_a_point_moves_the_pointer_there_first(self):
        self.assertTrue(self.send(self.hello(), "scroll", pixels=40, x=10, y=20.5)["ok"])
        self.assertEqual([(e["kind"], e.get("point")) for e in self.mac.posted()], [("mouseMoved", [10, 20.5]), ("scrollWheel", None)])

    def test_a_wrong_scroll_is_an_error_that_posts_nothing(self):
        session = self.hello()
        for wrong in (
            {"axis": "sideways", "notches": 1}, {"axis": "Vertical", "notches": 1}, {"axis": 1, "notches": 1}, {"axis": "horizontal"},
            {"axis": "horizontal", "notches": 1001}, {"axis": "horizontal", "notches": -1001}, {"axis": "horizontal", "notches": 2.5},
            {"axis": "horizontal", "notches": "2"}, {"pixels": 100000.5}, {"pixels": -100001}, {"pixels": "40"}, {"pixels": [40]},
            {"pixels": 40, "notches": 1}, {"pixels": 40, "notches": 0}, {"pixels": 40, "flick": 1}, {"pixels": 40, "flick": "true"},
            {"flick": True}, {"flick": False}, {"flick": True, "notches": 3}, {"flick": True, "notches": 3, "pixels": 40},
            {"duration": 100}, {"notches": 3, "duration": 100}, {"pixels": 40, "duration": 100},
            {"pixels": 40, "duration": 100, "flick": False}, {"pixels": 40, "flick": True, "duration": 10001},
            {"pixels": 40, "flick": True, "duration": -1}, {"pixels": 40, "flick": True, "duration": 0.5},
            {"pixels": 40, "flick": True, "duration": "100"},
            {"pixels": 0.5}, {"pixels": -7.25, "axis": "horizontal"}, {"pixels": 40.5, "flick": True},
            {"notches": 1, "lines": 1}, {"pixels": 40, "lines": 1}, {"lines": 1, "flick": True}, {"lines": 1, "duration": 100},
            {"axis": "horizontal", "lines": 2.5}, {"axis": "horizontal", "lines": "2"}, {"axis": "horizontal", "lines": 3001}, {"lines": "many"},
        ):
            with self.subTest(wrong):
                reply = self.finish(self.send(session, "scroll", x=5, y=6, **wrong))
                self.assertFalse(reply["ok"], reply)
                self.assertEqual(self.mac.posted(), [])

    def test_one_coordinate_alone_is_an_error_that_posts_nothing(self):
        session = self.hello()
        for amount in ({"notches": 1}, {"pixels": 40}, {"pixels": 40, "flick": True}):
            for alone, missing in (({"x": 5}, "y"), ({"y": 5}, "x")):
                with self.subTest(amount=amount, alone=alone):
                    self.assertIn(missing + " must be a number", self.finish(self.send(session, "scroll", **amount, **alone))["error"])
                    self.assertEqual(self.mac.posted(), [])

    def test_a_wrong_value_is_named_with_what_it_should_be(self):
        session = self.hello()
        for args, text in (
            ({"axis": "sideways", "notches": 1}, '"axis" is "sideways", not "vertical" or "horizontal"'),
            ({"axis": "vertical", "notches": 2.5}, '"notches" is 2.5, not a whole number from -1000 to 1000'),
            ({"pixels": 100001}, '"pixels" is 100001, not a number from -100000 to 100000'),
            ({"pixels": 0.5}, '"pixels" is 0.5, and the Mac scrolls whole px only'),
            ({"pixels": 1, "flick": 1}, '"flick" is 1, not true or false'),
            ({"pixels": 1, "flick": True, "duration": 10001}, '"duration" is 10001, not a whole number from 0 to 10000'),
            ({"pixels": 1, "duration": 5}, '"duration" needs "flick": true'),
            ({"flick": True, "notches": 3}, '"flick" needs "pixels", not "notches"'),
            ({"flick": True}, 'a scroll needs "notches" or "pixels"'),
            ({"notches": 1, "pixels": 1}, 'a scroll takes "notches" or "pixels", not both'),
            ({"notches": 1, "lines": 1}, 'a scroll takes "notches" or "lines", not both'),
        ):
            with self.subTest(args):
                self.assertEqual(self.send(session, "scroll", **args)["error"], text)

    def test_the_owner_reads_the_direction_and_the_amount(self):
        session = self.hello()
        for args, caption in (
            ({"notches": 3}, "scroll down 3"), ({"notches": -3}, "scroll up 3"), ({}, "scroll down 0"),
            ({"axis": "horizontal", "notches": 2}, "scroll right 2"), ({"axis": "horizontal", "notches": -2}, "scroll left 2"),
            ({"pixels": 40}, "scroll down 40 px"), ({"lines": 2}, "scroll up 2 lines"),
            ({"axis": "horizontal", "pixels": -1200, "flick": True, "duration": 0}, "flick left 1200 px"),
            ({"pixels": 40, "notches": 1}, "scroll"), ({"axis": ["x"], "pixels": {"a": 1}}, "scroll"),
        ):
            with self.subTest(args):
                self.finish(self.send(session, "scroll", **args))
                self.assertEqual(self.mac.do("look")["captions"], ["machands: " + caption])


class FlickTest(MacTest):
    def flick(self, session, **args):
        self.began, self.before = self.mac.clock(), len(self.mac.posted())
        return self.send(session, "scroll", **dict({"pixels": 6000, "flick": True}, **args))

    def events(self):
        return [e for e in self.mac.posted()[self.before:] if e["kind"] == "scrollWheel"]

    def scrolled(self, slot=1):
        return -sum(e["offsets"][slot] for e in self.events())

    def test_a_flick_adds_up_and_follows_the_decay(self):
        session = self.hello()
        for pixels, axis, slot, milliseconds in ((6000, "vertical", 1, 500), (-6000, "horizontal", 0, 500), (100000, "horizontal", 0, 10000), (3, "vertical", 1, 300)):
            with self.subTest(pixels=pixels, axis=axis):
                self.assertTrue(self.finish(self.flick(session, pixels=pixels, axis=axis, duration=milliseconds))["ok"])
                done, seconds = 0, milliseconds / 1000
                for event in self.events():
                    self.assertEqual((event["unit"], event["offsets"][1 - slot]), ("pixel", 0))
                    self.assertLess(event["offsets"][slot] * pixels, 0)
                    done -= event["offsets"][slot]
                    passed = (event["at"] - self.began) / seconds
                    share = (1 - math.exp(-5 * min(1, passed))) / (1 - math.exp(-5))
                    self.assertAlmostEqual(done, pixels * share, delta=0.51)
                self.assertEqual(done, pixels)

    def test_a_short_flick_is_the_known_series(self):
        self.assertTrue(self.finish(self.flick(self.hello(), pixels=1000, duration=50))["ok"])
        self.assertEqual([e["offsets"] for e in self.events()], [[0, -636], [0, -235], [0, -86], [0, -31], [0, -12]])

    def test_a_flick_takes_its_duration_and_a_second_by_default(self):
        session = self.hello()
        for lag in (0, 0.007):
            self.mac.set("lag", lag)
            for args, seconds in (({}, 1), ({"duration": None}, 1), ({"duration": 200}, 0.2), ({"duration": 10000}, 10)):
                with self.subTest(args=args, lag=lag):
                    reply = self.flick(session, pixels=100000, **args)
                    self.assertIn("pending", reply)
                    self.assertTrue(self.finish(reply)["ok"])
                    self.assertAlmostEqual(self.events()[-1]["at"] - self.began, seconds, delta=0.02)
                    self.assertEqual(self.scrolled(), 100000)

    def test_a_flick_without_a_duration_to_fill_is_one_event(self):
        for pixels in (300, -300):
            with self.subTest(pixels):
                self.assertTrue(self.finish(self.flick(self.hello(), pixels=pixels, duration=0))["ok"])
                self.assertEqual([e["offsets"] for e in self.events()], [[0, -pixels]])

    def test_a_clock_that_is_set_back_does_not_turn_a_flick_around(self):
        self.mac.advance(10)
        job = self.flick(self.hello())
        self.mac.advance(0.3)
        self.mac.do("set_clock_back", 2)
        self.assertTrue(self.finish(job)["ok"])
        self.assertTrue(all(e["offsets"][1] < 0 for e in self.events()))
        self.assertEqual(self.scrolled(), 6000)

    def assertStopped(self, error, reason):
        self.assertIn(reason, error)
        done = self.scrolled()
        self.assertTrue(0 < done < 6000, done)
        self.assertTrue(error.endswith("; scrolled %d of 6000 px" % done), (done, error))

    def test_every_guard_stops_a_flick_at_once_and_says_how_far_it_came(self):
        for name, trip, reason in (
            ("owner mouse", lambda: self.mac.do("owner", "mouseMoved", 300, 300), "refused: the owner"),
            ("owner scroll", lambda: self.mac.do("owner", "scrollWheel"), "refused: the owner"),
            ("owner key", lambda: self.mac.do("owner", "keyDown"), "refused: the owner"),
            ("stop file", lambda: self.mac.set("stopFile", True), "refused: the stop file"),
            ("locked screen", lambda: self.mac.set("locked", True), "refused: the screen is locked"),
            ("secure input", lambda: self.mac.set("secure", True), "refused: secure input"),
            ("watch off", lambda: self.mac.do("tap_off"), "refused: the takeover watch"),
        ):
            with self.subTest(name):
                for flag in ("secure", "stopFile", "locked"):
                    self.mac.set(flag, False)
                self.mac.advance(6)
                job = self.flick(self.hello())
                self.mac.advance(0.101)
                trip()
                before = self.scrolled()
                self.assertStopped(self.finish(job)["error"], reason)
                self.mac.advance(5)
                self.assertEqual(self.scrolled(), before)

    def test_a_flick_ends_with_its_session(self):
        session = self.hello()
        job = self.flick(session)
        self.mac.advance(0.1)
        self.send(session, "bye")
        before = self.scrolled()
        self.assertStopped(self.finish(job)["error"], "the flick stopped: its session ended")
        self.mac.advance(5)
        self.assertEqual(self.scrolled(), before)

    def test_a_flick_ends_when_its_client_gives_up(self):
        job = self.flick(self.hello())
        self.mac.advance(0.1)
        self.assertEqual(self.mac.raw({"op": "cancel", "job": job["pending"]})["count"], "scrolled %d of 6000 px" % self.scrolled())
        before = self.scrolled()
        self.mac.advance(5)
        self.assertEqual(self.scrolled(), before)

    def test_a_flick_ends_when_its_client_vanishes(self):
        job = self.flick(self.hello(), duration=10000)
        self.mac.advance(3.1)
        before = self.scrolled()
        self.mac.advance(20)
        self.assertEqual(self.scrolled(), before)
        self.assertStopped(self.finish(job)["error"], "the flick stopped: its client went away")

    def test_the_count_of_a_flick_up_or_left_has_no_sign(self):
        job = self.flick(self.hello(), pixels=-6000)
        self.mac.advance(0.1)
        self.assertEqual(self.mac.raw({"op": "cancel", "job": job["pending"]})["count"], "scrolled %d of 6000 px" % -self.scrolled())

    def test_no_other_input_starts_while_a_flick_runs(self):
        first, second = self.hello(), self.hello()
        job = self.flick(first)
        self.mac.advance(0.1)
        for session in (first, second):
            for op, args in INPUTS + [("scroll", {"pixels": 9, "flick": True}), ("launch", {"app": "App"}), ("bring", {"address": 77})]:
                with self.subTest(op=op, same=session == first):
                    self.assertRefused(self.finish(self.send(session, op, **args)))
        self.assertTrue(self.send(second, "state")["ok"])
        self.assertTrue(self.finish(job)["ok"])
        self.assertEqual(self.scrolled(), 6000)
        self.assertEqual({e["kind"] for e in self.mac.posted()}, {"scrollWheel"})
        self.assertTrue(self.send(second, "click", x=10, y=10)["ok"])

    def test_input_is_free_again_once_the_client_of_a_flick_is_gone(self):
        session = self.hello()
        self.flick(session)
        self.send(session, "bye")
        self.assertTrue(self.send(self.hello(), "click", x=10, y=10)["ok"])
        self.flick(self.hello(), duration=10000)
        self.mac.advance(3.1)
        self.assertTrue(self.send(self.hello(), "click", x=10, y=10)["ok"])

    def test_no_flick_starts_while_a_text_is_typed(self):
        session = self.hello()
        job = self.send(session, "type", text="x" * 100)
        self.mac.advance(0.1)
        self.assertRefused(self.finish(self.flick(session)))
        self.assertTrue(self.finish(job)["ok"])
        self.assertEqual(self.events(), [])


class OriginTest(MacTest):
    POINTERS = [("click", {}), ("move", {}), ("scroll", {"notches": 1}), ("scroll", {"pixels": 9, "flick": True, "duration": 20})]

    def on(self, screen=None):
        return self.mac.raw({"op": "hello", "monitor": screen})["session"]

    def landed(self, session, op, **args):
        before = len(self.mac.posted())
        reply = self.finish(self.send(session, op, **args))
        self.assertTrue(reply["ok"], reply)
        points = [e["point"] for e in self.mac.posted()[before:] if "point" in e]
        self.assertTrue(all(point == points[0] for point in points), points)
        return points[0]

    def refusal(self, session, op, **args):
        before = self.mac.posted()
        reply = self.finish(self.send(session, op, **args))
        self.assertFalse(reply["ok"], reply)
        self.assertEqual(self.mac.posted(), before)
        return reply["error"]

    def test_a_point_counts_from_the_window_with_the_address(self):
        first, second = self.on(), self.on("Second")
        for op, args in self.POINTERS:
            with self.subTest(op=op, **args):
                for session, address, x, y, point in (
                    (first, "501", 10, 20.5, [110, 220.5]), (first, 501, 0, 0, [100, 200]), (first, "501", 799.5, 599.5, [899.5, 799.5]),
                    (first, "502", 100.5, 0.5, [0, 650]), (first, "502", 500, 250, [399.5, 899.5]), (second, "503", 10, 20, [1550, 20]),
                ):
                    self.assertEqual(self.landed(session, op, origin="window", address=address, x=x, y=y, **args), point)

    def test_a_point_counts_from_the_front_window_without_an_address(self):
        session = self.on()
        self.mac.set("focused", 501)
        address = self.send(session, "state")["window"]["address"]
        for op, args in self.POINTERS:
            with self.subTest(op=op, **args):
                self.assertEqual(self.landed(session, op, origin="window", x=10, y=20, **args), [110, 220])
                self.assertEqual(self.landed(session, op, origin="window", address=address, x=10, y=20, **args), [110, 220])

    def test_a_point_counts_from_the_screen_unless_the_request_says_window(self):
        first, second = self.on(), self.on("Second")
        for op, args in self.POINTERS:
            with self.subTest(op=op, **args):
                for origin in ({}, {"origin": None, "address": None}, {"origin": "monitor"}):
                    self.assertEqual(self.landed(first, op, x=10, y=20, **origin, **args), [10, 20])
                    self.assertEqual(self.landed(second, op, x=10, y=20, **origin, **args), [1450, -80])

    def test_a_point_outside_the_visible_part_is_refused_with_the_window_size(self):
        session = self.on()
        for op, args in self.POINTERS:
            with self.subTest(op=op, **args):
                for address, x, y, text in (
                    ("501", -1, 20, "-1, 20 is outside the visible part of the 800x600 window"),
                    ("501", 800, 20, "800, 20 is outside the visible part of the 800x600 window"),
                    ("501", 10, -0.5, "10, -0.5 is outside the visible part of the 800x600 window"),
                    ("501", 10, 600, "10, 600 is outside the visible part of the 800x600 window"),
                    ("502", 99, 20, "99, 20 is outside the visible part of the 501x400 window"),
                    ("502", 200, 251, "200, 251 is outside the visible part of the 501x400 window"),
                ):
                    self.assertEqual(self.refusal(session, op, origin="window", address=address, x=x, y=y, **args), text)

    def test_a_window_that_cannot_be_pointed_into_is_refused_with_the_reason(self):
        first, second = self.on(), self.on("Second")
        for op, args in self.POINTERS:
            with self.subTest(op=op, **args):
                for session, address, text in (
                    (first, "999", "no window 999"), (first, "Whole", "no window Whole"), (first, "", "no window "),
                    (first, "504", "window 504 is minimized, hidden or on another Space"),
                    (first, "503", "no part of window 503 is on Screen"), (second, "501", "no part of window 501 is on Second"),
                ):
                    self.assertEqual(self.refusal(session, op, origin="window", address=address, x=10, y=20, **args), text)
                self.assertIn("no front window", self.refusal(first, op, origin="window", x=10, y=20, **args))

    def test_an_origin_or_an_address_that_would_be_ignored_is_an_error(self):
        session = self.on()
        for op, args in self.POINTERS:
            with self.subTest(op=op, **args):
                for wrong, text in (
                    ({"origin": "screen"}, '"origin" is "screen", not "monitor" or "window"'), ({"origin": 1}, '"origin" is 1, not "monitor" or "window"'),
                    ({"address": "501"}, 'needs "origin": "window"'), ({"origin": "monitor", "address": "501"}, 'needs "origin": "window"'),
                ):
                    self.assertIn(text, self.refusal(session, op, x=10, y=20, **wrong, **args))
                    if op == "scroll":
                        self.assertIn(text, self.refusal(session, op, **wrong, **args))

    def test_a_scroll_without_a_point_leaves_the_pointer_where_it_is(self):
        self.assertTrue(self.send(self.on(), "scroll", notches=1, origin="window", address="501")["ok"])
        self.assertEqual([(e["kind"], e["offsets"]) for e in self.mac.posted()], [("scrollWheel", [0, -3])])

    def test_a_scroll_without_a_point_is_refused_too_when_its_window_cannot_be_used(self):
        for address, text in (("999", "no window 999"), ("504", "minimized"), ("503", "no part of window 503"), (None, "no front window")):
            with self.subTest(address):
                self.assertIn(text, self.refusal(self.on(), "scroll", notches=1, origin="window", address=address))

    def test_the_owner_reads_that_a_point_is_in_the_window(self):
        session = self.on()
        for op, args, caption in (
            ("click", {"origin": "window", "address": "501"}, "click 10, 20 in the window"), ("click", {}, "click 10, 20"),
            ("move", {"origin": "window", "address": "501"}, "move to 10, 20 in the window"), ("move", {"origin": "monitor"}, "move to 10, 20"),
        ):
            with self.subTest(op=op, **args):
                self.assertTrue(self.send(session, op, x=10, y=20, **args)["ok"])
                self.assertEqual(self.mac.do("look")["captions"], ["machands: " + caption])

    def test_a_button_the_mac_does_not_have_is_not_a_left_click(self):
        session = self.on()
        for button, text in (("middle", '"middle"'), ("Right", '"Right"'), (2, "2"), (False, "false")):
            with self.subTest(button):
                self.assertEqual(self.refusal(session, "click", x=10, y=20, button=button), '"button" is %s, not "left" or "right"' % text)
        for button, kind in ((None, "leftMouseDown"), ("left", "leftMouseDown"), ("right", "rightMouseDown")):
            with self.subTest(button):
                before = len(self.mac.posted())
                self.assertTrue(self.send(session, "click", x=10, y=20, button=button)["ok"])
                self.assertEqual([e["kind"] for e in self.mac.posted()[before:] if e["kind"].endswith("Down")], [kind])

    def test_a_move_that_should_travel_is_refused(self):
        session = self.on()
        for travel in ({"steps": 5}, {"duration": 100}, {"steps": 5, "duration": 100}):
            with self.subTest(travel):
                self.assertIn("jumps", self.refusal(session, "move", x=10, y=20, **travel))
        self.assertEqual(self.landed(session, "move", x=10, y=20, steps=None, duration=None), [10, 20])


class ScreenshotTest(MacTest):
    def hides(self):
        return self.mac.do("look")["hides"]

    def capture(self, screen=None, **args):
        session = self.mac.raw({"op": "hello", "monitor": screen})["session"]
        reply = self.finish(self.send(session, "screenshot", **args))
        self.assertTrue(reply["ok"], reply)
        image = Path(reply["path"]).read_text()
        self.assertTrue(image.startswith("%s %dx%d of " % (reply["format"], reply["width"], reply["height"])), (reply, image))
        return reply, image.split(" of ")[1]

    def test_a_plain_capture_is_the_whole_screen(self):
        for args, size, scale in (({"logical": True}, (1440, 900), 1), ({}, (2880, 1800), 2), ({"region": None, "address": None, "format": None}, (2880, 1800), 2)):
            with self.subTest(args):
                reply, shows = self.capture(**args)
                self.assertEqual(((reply["width"], reply["height"]), reply["scale"], reply["format"]), (size, scale, "png"))
                self.assertEqual(shows, "Screen 0,0 1440x900")
                self.assertFalse({"address", "frame", "region"} & set(reply), reply)

    def test_a_region_is_captured_in_points_of_the_driven_screen(self):
        for screen, native in (("Screen", 2), ("Second", 1)):
            for region, whole in (
                ([10, 20, 300, 200], [10, 20, 300, 200]), ([10.4, 19.5, 299.6, 200.2], [10, 20, 300, 200]), ([0, 0, 1, 1], [0, 0, 1, 1]),
                ([1180, 420, 100, 200], [1180, 420, 100, 200]),
            ):
                for logical, scale in ((True, 1), (False, native)):
                    with self.subTest(screen=screen, region=region, logical=logical):
                        reply, shows = self.capture(screen, region=region, logical=logical, format="jpeg")
                        self.assertEqual(shows, "%s %d,%d %dx%d" % (screen, *whole))
                        self.assertEqual((reply["width"], reply["height"], reply["scale"]), (whole[2] * scale, whole[3] * scale, scale))
                        self.assertEqual((reply["region"], reply["format"]), (whole, "jpeg"))
                        self.assertNotIn("address", reply)

    def test_the_whole_screen_can_be_a_region(self):
        self.assertEqual(self.capture(region=[0, 0, 1440, 900])[1], "Screen 0,0 1440x900")

    def test_a_window_is_captured_where_it_is_visible(self):
        for screen, address, frame, visible, native in (
            ("Screen", "501", [100, 200, 800, 600], [100, 200, 800, 600], 2), ("Screen", 502, [-100.5, 649.5, 501, 400], [0, 650, 400, 250], 2),
            ("Second", "503", [100, 100, 600, 400], [100, 100, 600, 400], 1),
        ):
            for logical, scale in ((True, 1), (False, native)):
                with self.subTest(address=address, logical=logical):
                    reply, shows = self.capture(screen, address=address, logical=logical)
                    self.assertEqual(shows, "%s %d,%d %dx%d" % (screen, *visible))
                    self.assertEqual((reply["width"], reply["height"], reply["scale"]), (visible[2] * scale, visible[3] * scale, scale))
                    self.assertEqual((reply["address"], reply["frame"], reply["region"]), (str(address), frame, visible))

    def test_a_pixel_of_a_window_capture_is_the_same_point_in_the_window(self):
        session = self.hello()
        reply, _ = self.capture(address="502")
        px, py = 300, 120
        x, y = (at / reply["scale"] + reply["region"][i] for i, at in enumerate((px, py)))
        self.assertTrue(self.send(session, "move", x=x, y=y)["ok"])
        self.assertTrue(self.send(session, "move", x=x - reply["frame"][0], y=y - reply["frame"][1], origin="window", address="502")["ok"])
        self.assertEqual([e["point"] for e in self.mac.posted()], [[150, 710]] * 2)

    def test_a_wrong_capture_is_an_error_before_the_overlay_is_hidden(self):
        session = self.hello()
        for args, text in (
            ({"format": "qoi"}, '"format" is "qoi", not "jpeg" or "png"'), ({"format": "PNG"}, '"format" is "PNG", not "jpeg" or "png"'),
            ({"format": "jpg"}, "not"), ({"format": ""}, "not"), ({"format": 1}, "not"), ({"format": ["png"]}, "not"), ({"format": False}, "not"),
            ({"region": [0, 0, 10, 10], "address": "501"}, 'an "address" or a "region", not both'),
            ({"region": [1400, 0, 100, 100]}, '"region" is [1400,0,100,100], not the [x, y, width, height] of a part of the 1440x900 screen'),
            *(({"region": region}, '"region" is ') for region in (
                [], [1, 2, 3], [1, 2, 3, 4, 5], [0, 0, 0, 10], [0, 0, 10, 0.4], [0, 0, -10, 10], [-1, 0, 10, 10], [0, -5, 10, 10], [0, 801, 10, 100],
                [0, 0, 1441, 900], [0, 0, "10", 10], [0, 0, None, 10], [0, 0, 1e300, 10], "0,0,10,10", "1234", 7, {"x": 0, "y": 0, "w": 10, "h": 10}, False,
            )),
            ({"address": "999"}, "no window 999"), ({"address": "504"}, "window 504 is minimized, hidden or on another Space"),
            ({"address": "503"}, "no part of window 503 is on Screen"),
        ):
            with self.subTest(args):
                reply = self.send(session, "screenshot", **args)
                self.assertFalse(reply["ok"], reply)
                self.assertIn(text, reply["error"])
                self.mac.advance(1)
                self.assertEqual((self.hides(), list(self.mac.state_dir.iterdir())), (0, []))

    def test_the_overlay_is_hidden_for_a_part_too_and_comes_back(self):
        for args in ({}, {"region": [0, 0, 10, 10]}, {"address": "501"}):
            with self.subTest(args):
                before = self.hides()
                self.assertNotIn("overlay", self.capture(**args)[1])
                self.assertEqual(self.hides(), before + 1)

    def test_a_screen_that_cannot_be_captured_is_an_error(self):
        self.mac.set("asleep", True)
        for args in ({}, {"region": [0, 0, 10, 10]}, {"address": "501"}):
            with self.subTest(args):
                self.assertIn("could not be captured", self.finish(self.send(self.hello(), "screenshot", **args))["error"])


def wheel(events):
    return [(e["offsets"], e["unit"]) for e in events if e["kind"] == "scrollWheel"]


class ServeOptionsTest(ServeFrames):
    def test_a_capture_arrives_with_what_turns_a_pixel_into_a_point(self):
        _, whole, null, region, window = self.serve(
            {"op": "hello"}, {"op": "screenshot", "logical": True}, {"op": "screenshot", "format": None, "region": None},
            {"op": "screenshot", "format": "png", "region": [10, 20, 30, 40]}, {"op": "screenshot", "address": "502", "logical": True},
        )
        self.assertEqual(whole["image"], "jpeg 1440x900 of Screen 0,0 1440x900")
        self.assertEqual(null["image"], "jpeg 2880x1800 of Screen 0,0 1440x900")
        self.assertEqual(region["image"], "png 60x80 of Screen 10,20 30x40")
        self.assertEqual((region["width"], region["height"], region["scale"], region["region"]), (60, 80, 2, [10, 20, 30, 40]))
        self.assertEqual(window["image"], "jpeg 400x250 of Screen 0,650 400x250")
        self.assertEqual((window["address"], window["frame"], window["region"]), ("502", [-100.5, 649.5, 501, 400], [0, 650, 400, 250]))
        self.assertEqual(list(self.mac.state_dir.iterdir()), [])

    def test_what_the_mac_cannot_do_is_an_error_and_the_next_request_is_served(self):
        wrong = [
            {"op": "screenshot", "format": "qoi"}, {"op": "screenshot", "region": [0, 0, 0, 0]}, {"op": "screenshot", "address": "504"},
            {"op": "click", "x": 1, "y": 2, "button": "middle"}, {"op": "move", "x": 1, "y": 2, "steps": 5},
            {"op": "scroll", "pixels": 0.5}, {"op": "click", "x": 900, "y": 2, "origin": "window", "address": "501"},
        ]
        replies = self.serve({"op": "hello"}, *wrong, {"op": "click", "x": 1, "y": 2, "origin": "window", "address": "501"})
        self.assertEqual([r["ok"] for r in replies], [True] + [False] * len(wrong) + [True])
        self.assertEqual({tuple(e["point"]) for e in self.mac.posted()}, {(101, 202)})

    def test_a_flick_is_answered_when_it_is_over(self):
        began = self.mac.clock()
        _, flick = self.serve({"op": "hello"}, {"op": "scroll", "pixels": -900, "axis": "horizontal", "flick": True, "duration": 400})
        self.assertEqual(flick, {"ok": True})
        self.assertEqual(sum(offsets[0] for offsets, _ in wheel(self.mac.posted())), 900)
        self.assertGreater(self.mac.clock() - began, 0.4)

    def test_a_flick_stops_when_nobody_reads_the_replies(self):
        self.when("scroll", lambda: self.mac.at_time.append((self.mac.clock() + 1, self.reader_goes)))
        with self.assertRaises((BrokenPipeError, ValueError)):
            self.serve({"op": "hello"}, {"op": "scroll", "pixels": 100000, "flick": True, "duration": 10000})
        before = wheel(self.mac.posted())
        self.assertLess(0, -sum(offsets[1] for offsets, _ in before))
        self.assertLess(-sum(offsets[1] for offsets, _ in before), 60000)
        self.mac.advance(10)
        self.assertEqual(wheel(self.mac.posted()), before)

    def reader_goes(self):
        self.reader.close()


class CommandTest(MacTest):
    def setUp(self):
        super().setUp()
        self.addCleanup(signal.signal, signal.SIGHUP, signal.getsignal(signal.SIGHUP))
        self.out = str(self.mac.state_dir / "out.png")

    def run_command(self, *argv):
        before = len(self.mac.posted())
        with tempfile.TemporaryFile("w+") as stdout, mock.patch.object(sys, "stdout", stdout):
            machands.main([str(arg) for arg in argv])
            stdout.seek(0)
            return stdout.read(), self.mac.posted()[before:]

    def refusal(self, *argv):
        before = self.mac.posted()
        with self.assertRaises(SystemExit) as stopped:
            self.run_command(*argv)
        self.assertEqual(self.mac.posted(), before)
        return str(stopped.exception)

    def test_scroll_says_every_option(self):
        for argv, offsets, unit, point in (
            (["3"], [0, -9], "line", None), (["-3"], [0, 9], "line", None), (["2000"], [0, -6000], "line", None),
            (["--at", 10, 20, "3"], [0, -9], "line", [10, 20]), (["3", "--at", 10, 20], [0, -9], "line", [10, 20]),
            (["--horizontal", "-3"], [9, 0], "line", None), (["3", "--horizontal"], [-9, 0], "line", None),
            (["--pixels", "40"], [0, -40], "pixel", None), (["--pixels", "-40", "--horizontal"], [40, 0], "pixel", None),
            (["--pixels", "40", "--flick", "--duration", "0"], [0, -40], "pixel", None),
            (["3", "--at", 10, 20, "--window", "501"], [0, -9], "line", [110, 220]), (["--window", "501", "3", "--at", 10, 20], [0, -9], "line", [110, 220]),
        ):
            with self.subTest(argv):
                _, events = self.run_command("scroll", *argv)
                self.assertEqual(wheel(events), [(offsets, unit)])
                self.assertEqual([e["point"] for e in events if "point" in e], [point] if point else [])

    def test_a_flick_command_ends_with_the_flick(self):
        began = self.mac.clock()
        _, events = self.run_command("scroll", "--pixels", 6000, "--flick", "--duration", 300)
        self.assertEqual(sum(offsets[1] for offsets, _ in wheel(events)), -6000)
        self.assertGreater(self.mac.clock() - began, 0.3)

    def test_a_flick_command_that_is_stopped_says_how_far_it_came(self):
        self.mac.at_time.append((self.mac.clock() + 0.3, lambda: self.mac.do("owner", "keyDown")))
        with self.assertRaises(SystemExit) as stopped:
            self.run_command("scroll", "--pixels", 6000, "--flick")
        done = -sum(offsets[1] for offsets, _ in wheel(self.mac.posted()))
        self.assertTrue(0 < done < 6000, done)
        self.assertRegex(str(stopped.exception), "^machands: refused: the owner .*; scrolled %d of 6000 px$" % done)

    def test_click_and_move_point_into_a_window(self):
        self.mac.set("focused", 502)
        for command in ("click", "move"):
            for argv, point in (([10, 20], [10, 20]), ([10, 20, "--window", "501"], [110, 220]), (["--window", "501", 10, 20], [110, 220]), ([200, 20, "--window"], [99.5, 669.5])):
                with self.subTest(command=command, argv=argv):
                    self.assertEqual({tuple(e["point"]) for e in self.run_command(command, *argv)[1]}, {tuple(point)})

    def test_shot_says_where_a_part_of_the_screen_is(self):
        for argv, image, where in (
            ([], "jpeg 1440x900 of Screen 0,0 1440x900", ""), (["--native", "--png"], "png 2880x1800 of Screen 0,0 1440x900", ""),
            (["--region", 10, 20, 30, 40], "jpeg 30x40 of Screen 10,20 30x40", " at 10,20"),
            (["--window", 502, "--native"], "jpeg 800x500 of Screen 0,650 400x250", " at 0,650"),
        ):
            with self.subTest(argv):
                printed, _ = self.run_command("shot", "--out", self.out, *argv)
                self.assertEqual(Path(self.out).read_text(), image)
                self.assertEqual(printed, "%s %s%s\n" % (self.out, image.split()[1], where))

    def test_a_wrong_command_is_an_error(self):
        for argv, text in (
            (["scroll"], "needs notches or pixels"), (["scroll", "--window", "3"], "needs notches or pixels"), (["scroll", "--horizontal"], "needs"),
            (["scroll", "3", "--pixels", "40"], "not both"), (["scroll", "3", "--flick"], 'needs "pixels"'), (["scroll", "3", "--duration", "5"], 'needs "flick"'),
            (["scroll", "--pixels", "0.5"], "whole px"), (["click", 900, 20, "--window", "501"], "outside"), (["move", 10, 20, "--window", "999"], "no window 999"),
            (["click", 10, 20, "--window"], "no front window"), (["shot", "--out", self.out, "--region", 0, 0, 10, 10, "--window", "501"], "not both"),
            (["shot", "--out", self.out, "--window", "504"], "minimized"),
        ):
            with self.subTest(argv):
                self.assertIn(text, self.refusal(*argv))

    def test_windows_lists_what_can_be_pointed_into(self):
        self.assertEqual(self.run_command("windows")[0].splitlines(), [
            '501 Notes "Whole" [100, 200, 800, 600]', '502 Maps "Cut" [-100.5, 649.5, 501, 400]', '503 Mail "Elsewhere" [1540, 0, 600, 400]',
        ])


class VersionTest(ServeFrames):
    CLICK = {"op": "click", "x": 10, "y": 20, "origin": "window", "address": "501"}

    def load(self, version):
        lua = (MACOS / "machands.lua").read_text()
        stated = 'M.VERSION = "%s"' % machands.VERSION
        self.assertIn(stated, lua)
        other = self.mac.state_dir / "other.lua"
        other.write_text(lua.replace(stated, 'M.VERSION = "%s"' % version if version else "M.VERSION = nil"))
        self.mac.do("load", str(other))
        self.mac.advance(6)

    def assertOldLuaNamed(self, error, version):
        self.assertIn("version " + version, error)
        self.assertIn("reload the Hammerspoon config", error)

    def assertNothingHappened(self):
        look = self.mac.do("look")
        self.assertEqual((look["posted"], look["hides"]), ([], 0))
        self.mac.advance(3)
        self.assertEqual(self.mac.do("look")["frames"], 0)

    def test_serve_does_nothing_with_another_lua_version(self):
        for version in ("0.2.0", None):
            with self.subTest(version):
                self.load(version)
                for reply in self.serve({"op": "hello"}, self.CLICK, {"op": "screenshot"}, {"op": "scroll", "pixels": 40, "axis": "horizontal"}):
                    self.assertFalse(reply["ok"])
                    self.assertOldLuaNamed(reply["error"], version or "unknown")
                self.assertNothingHappened()

    def test_the_command_and_the_tools_do_nothing_with_another_lua_version(self):
        self.addCleanup(signal.signal, signal.SIGHUP, signal.getsignal(signal.SIGHUP))
        self.load("0.2.0")
        with self.assertRaises(SystemExit) as stopped:
            machands.main(["click", "10", "20", "--window", "501"])
        self.assertOldLuaNamed(str(stopped.exception), "0.2.0")
        for tool, args in (("click", {"x": 10, "y": 20, "window": "501"}), ("scroll", {"pixels": 40}), ("screenshot", {})):
            with self.subTest(tool):
                with self.assertRaises(machands.HandsError) as refused:
                    machands.run_tool(tool, args)
                self.assertOldLuaNamed(str(refused.exception), "0.2.0")
        self.assertNothingHappened()

    def test_a_running_client_stops_when_another_version_is_loaded_and_goes_on_latched_when_its_own_is_back(self):
        session = machands.Session("test")
        self.load("0.2.0")
        for _ in range(2):
            with self.assertRaises(machands.HandsError) as refused:
                session("click", x=10, y=20)
            self.assertOldLuaNamed(str(refused.exception), "0.2.0")
        self.mac.reload()
        self.mac.advance(6)
        with self.assertRaises(machands.HandsError) as latched:
            session("click", x=10, y=20)
        self.assertIn("lost this session", str(latched.exception))
        self.assertTrue(session("state")["takeover"])
        self.assertEqual(self.mac.posted(), [])


class PasswordFieldTest(MacTest):
    PASSWORD = "AXSecureTextField"

    def setUp(self):
        super().setUp()
        self.session = self.hello()
        self.field = next(n["id"] for n in self.tree() if n["role"] == "AXTextField")

    def tree(self):
        return self.finish(self.send(self.session, "tree"))["nodes"]

    def test_a_plain_field_is_read_and_written(self):
        for subrole, error in ((None, None), (None, "Attribute is not supported by target"), ("AXSearchField", None)):
            with self.subTest(subrole=subrole, error=error):
                self.mac.do("subrole", subrole, error)
                self.assertTrue(self.send(self.session, "ax_set_value", id=self.field, text="new")["ok"])
                self.assertEqual(self.send(self.session, "ax_value", id=self.field).get("value"), "new")

    def test_a_field_that_became_a_password_field_is_neither_read_nor_written(self):
        self.mac.do("subrole", self.PASSWORD)
        self.assertRefused(self.send(self.session, "ax_set_value", id=self.field, text="new"))
        self.assertNotIn("value", self.send(self.session, "ax_value", id=self.field))
        self.assertEqual(self.mac.do("look")["field"], "hunter2")

    def test_a_field_that_cannot_be_checked_is_neither_read_nor_written(self):
        self.mac.do("subrole", None, "Messaging failed")
        self.assertRefused(self.send(self.session, "ax_set_value", id=self.field, text="new"))
        self.assertRefused(self.send(self.session, "ax_value", id=self.field))
        self.assertEqual(self.mac.do("look")["field"], "hunter2")
        self.assertNotIn("hunter2", json.dumps(self.tree()))
        self.assertNotIn("hunter2", json.dumps(self.send(self.session, "focused")))


class McpTest(MacTest):
    def talk(self, *lines):
        out = self.piped(machands.mcp, b"".join(line + b"\n" for line in lines))
        return [json.loads(line) for line in out.splitlines()]

    def test_a_bad_message_does_not_end_the_server(self):
        ping = b'{"jsonrpc":"2.0","id":9,"method":"ping"}'
        for bad in (
            b"[]", b"7", b"null", b"not json", b"\xff\xfe", b"[" * 200000,
            b'{"id":1,"method":"initialize","params":[1]}', b'{"id":1,"method":"tools/call","params":[1]}',
            b'{"id":1,"method":"tools/call","params":{"name":"click","arguments":[1]}}',
        ):
            with self.subTest(bad[:60]):
                self.assertEqual(self.talk(bad, ping)[-1], {"jsonrpc": "2.0", "id": 9, "result": {}})

    def test_both_halves_state_one_version(self):
        reply = self.talk(b'{"id":1,"method":"initialize"}')[0]
        self.assertEqual(reply["result"]["serverInfo"]["version"], self.mac.raw({"op": "doctor"})["version"])

    def use(self, name, **arguments):
        line = json.dumps({"id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}}).encode()
        before = len(self.mac.posted())
        result = self.talk(line)[0]["result"]
        return result["content"], result.get("isError", False), self.mac.posted()[before:]

    def test_every_capture_names_the_point_of_its_first_pixel(self):
        for arguments, image, note in (
            ({}, "jpeg 1440x900 of Screen 0,0 1440x900", "image 1440x900, 1 px per point, the top left pixel is the screen point 0,0"),
            ({"native": True}, "jpeg 2880x1800 of Screen 0,0 1440x900", "image 2880x1800, 2 px per point, the top left pixel is the screen point 0,0"),
            ({"region": [10, 20, 30, 40]}, "jpeg 30x40 of Screen 10,20 30x40", "image 30x40, 1 px per point, the top left pixel is the screen point 10,20"),
            ({"window": "502", "native": True}, "jpeg 800x500 of Screen 0,650 400x250", "image 800x500, 2 px per point, the top left pixel is the screen point 0,650"),
        ):
            with self.subTest(arguments):
                (picture, text), failed, _ = self.use("screenshot", **arguments)
                self.assertFalse(failed)
                self.assertEqual(base64.b64decode(picture["data"]).decode(), image)
                self.assertEqual(text["text"], "screen Screen, 1440x900 points, " + note)

    def test_click_and_scroll_reach_into_a_window(self):
        self.mac.set("focused", 502)
        for tool, arguments in (("click", {}), ("scroll", {"notches": 1}), ("scroll", {"pixels": 9, "flick": True, "duration": 20})):
            for window, x, point in (("501", 10, (110, 220)), ("front", 200, (99.5, 669.5)), (None, 10, (10, 20))):
                with self.subTest(tool=tool, window=window):
                    _, failed, events = self.use(tool, x=x, y=20, window=window, **arguments)
                    self.assertFalse(failed)
                    self.assertEqual({tuple(e["point"]) for e in events if "point" in e}, {point})

    def test_scroll_takes_every_option(self):
        for arguments, events, text in (
            ({"notches": 3}, [([0, -9], "line")], "scrolled 3"), ({"notches": -3, "axis": "horizontal"}, [([9, 0], "line")], "scrolled -3"),
            ({"pixels": 40}, [([0, -40], "pixel")], "scrolled 40 px"),
            ({"pixels": -40, "axis": "horizontal", "flick": True, "duration": 0}, [([40, 0], "pixel")], "scrolled -40 px"),
        ):
            with self.subTest(arguments):
                content, failed, posted = self.use("scroll", **arguments)
                self.assertEqual((content[0]["text"], failed, wheel(posted)), (text, False, events))

    def test_a_wrong_option_is_an_error(self):
        for tool, arguments, text in (
            ("scroll", {}, "needs notches or pixels"), ("scroll", {"x": 10, "y": 20, "window": "501"}, "needs notches or pixels"),
            ("scroll", {"notches": 1, "pixels": 1}, "not both"), ("scroll", {"notches": 1, "x": 10}, "y must be a number"),
            ("click", {"x": 10, "y": 20, "window": "504"}, "minimized"), ("click", {"x": 10, "y": 20, "window": "front"}, "no front window"),
            ("click", {"x": 10, "y": 20, "button": "middle"}, "button"), ("screenshot", {"region": [0, 0, 10, 10], "window": "501"}, "not both"),
            ("screenshot", {"region": [0, 0, 0, 0]}, "region"),
        ):
            with self.subTest(tool=tool, **arguments):
                content, failed, events = self.use(tool, **arguments)
                self.assertTrue(failed)
                self.assertIn(text, content[0]["text"])
                self.assertEqual(events, [])

    def test_the_windows_tool_gives_the_ids_that_the_other_tools_take(self):
        content, failed, _ = self.use("windows")
        self.assertFalse(failed)
        self.assertEqual(content[0]["text"].splitlines()[0], '501 Notes "Whole" [100, 200, 800, 600]')
        self.assertFalse(self.use("click", x=10, y=20, window=content[0]["text"].split()[0])[1])

    def test_the_tools_can_be_called_as_they_are_listed(self):
        tools = {t["name"]: t["inputSchema"] for t in self.talk(b'{"id":1,"method":"tools/list"}')[0]["result"]["tools"]}
        self.assertNotIn("required", tools["scroll"])
        self.assertLessEqual({"notches", "pixels", "axis", "flick", "duration", "x", "y", "window"}, set(tools["scroll"]["properties"]))
        self.assertLessEqual({"native", "region", "window"}, set(tools["screenshot"]["properties"]))
        self.assertIn("window", tools["click"]["properties"])
        self.assertIn("windows", tools)


if __name__ == "__main__":
    unittest.main()
