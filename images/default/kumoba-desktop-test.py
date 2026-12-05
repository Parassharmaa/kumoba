import importlib.machinery
import importlib.util
import io
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

HELPER = Path(__file__).resolve().parent / "rootfs" / "usr" / "local" / "bin" / "kumoba-desktop"
LISTENING = "0A"


def load(home):
    os.environ["HOME"] = str(home)
    loader = importlib.machinery.SourceFileLoader("kumoba_desktop", str(HELPER))
    spec = importlib.util.spec_from_loader("kumoba_desktop", loader)
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


def row(local, state, inode):
    return f"   0: {local} 00000000:0000 {state} 00000000:00000000 00:00000000 00000000  1000        0 {inode} 1 0 100 0 0 10 0"


class Finished:
    def __init__(self, stdout=""):
        self.stdout = stdout
        self.returncode = 0 if stdout else 1


class Helper(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.root)
        self.addCleanup(setattr, sys, "stdin", sys.stdin)
        self.addCleanup(setattr, sys, "stdout", sys.stdout)
        self.addCleanup(os.environ.pop, "KUMOBA_DESKTOP_VIEW_TOKENS", None)
        self.helper = load(self.root / "home")
        self.helper.PROC = self.root / "proc"
        (self.helper.PROC / "net").mkdir(parents=True)
        os.environ.pop(self.helper.HANDED_OVER, None)
        self.pids = ""
        self.patch(subprocess, "run", lambda *args, **kwargs: Finished(self.pids))

    def patch(self, target, name, value):
        patcher = mock.patch.object(target, name, value)
        patcher.start()
        self.addCleanup(patcher.stop)

    def table(self, *rows):
        header = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode"
        (self.helper.PROC / "net" / "tcp").write_text("\n".join([header, *rows]) + "\n")

    def process(self, pid, *targets):
        fds = self.helper.PROC / pid / "fd"
        fds.mkdir(parents=True)
        for number, target in enumerate(targets):
            os.symlink(target, fds / str(number))

    def tokens(self):
        self.helper.STATE.mkdir(parents=True, exist_ok=True)
        self.helper.VIEW_TOKEN.write_text("c\n")
        self.helper.WATCH_TOKEN.write_text("w\n")

    def hand(self, text):
        os.environ[self.helper.HANDED_OVER] = "stdin"
        self.helper.TOKENS = None
        sys.stdin = io.StringIO(text)

    def test_only_a_listening_socket_on_the_view_port_counts(self):
        self.table(
            row("0100007F:17CA", LISTENING, 555),
            row("0100007F:17CA", "01", 556),
            row("00000000:17CA", LISTENING, 557),
            row("0100007F:1F90", LISTENING, 558),
        )
        self.assertEqual(self.helper.listening_sockets(), {"socket:[555]"})

    def test_no_socket_table_means_no_listener(self):
        self.assertEqual(self.helper.listening_sockets(), set())

    def test_watching_needs_the_tokened_engine_to_hold_the_port(self):
        self.table(row("0100007F:17CA", LISTENING, 555))
        self.process("41", "/dev/null", "socket:[555]")
        self.process("42", "/dev/null", "socket:[999]")
        self.assertFalse(self.helper.watching())
        self.tokens()
        self.pids = "41\n"
        self.assertTrue(self.helper.watching())
        self.pids = "42\n"
        self.assertFalse(self.helper.watching())
        self.pids = "43\n"
        self.assertFalse(self.helper.watching())
        self.pids = ""
        self.assertFalse(self.helper.watching())

    def test_tokens_come_only_with_the_marker_and_as_two_lines(self):
        self.helper.TOKENS = None
        sys.stdin = io.StringIO("c1\nw1\n")
        self.assertEqual(self.helper.handed(), {})
        self.hand("c1\nw1\n")
        self.assertEqual(self.helper.handed(), {self.helper.VIEW_TOKEN: "c1", self.helper.WATCH_TOKEN: "w1"})
        for text in ["", "c1\n", "c1\nw1\nx\n"]:
            self.hand(text)
            self.assertEqual(self.helper.handed(), {}, text)

    def test_children_never_see_a_token_or_the_marker(self):
        names = ["KUMOBA_VIEW_TOKEN", "KUMOBA_VIEW_WATCH_TOKEN", "KUMOBA_DESKTOP_VIEW_TOKEN", "KUMOBA_DESKTOP_WATCH_TOKEN", "KUMOBA_DESKTOP_VIEW_TOKENS"]
        for name in names:
            os.environ[name] = "secret"
        try:
            self.assertFalse(set(names) & set(self.helper.env()))
        finally:
            for name in names:
                os.environ.pop(name, None)

    def test_the_engine_restarts_only_when_its_tokens_change(self):
        stopped = []
        engine = {"tokened": False}
        self.patch(os, "access", lambda path, mode: True)
        self.helper.running = lambda name: True
        self.helper.start_process = lambda name: None
        self.helper.wait_for = lambda check, seconds=15: check()
        self.helper.stop_process = lambda name: stopped.append(name)
        self.helper.watching = lambda: engine["tokened"]
        sys.stdout = io.StringIO()

        def start(text=None):
            stopped.clear()
            if text is None:
                os.environ.pop(self.helper.HANDED_OVER, None)
                self.helper.TOKENS = None
            else:
                self.hand(text)
            self.helper.start()
            return "view" in stopped

        self.assertFalse(start())
        self.assertTrue(start("c1\nw1\n"))
        engine["tokened"] = True
        self.assertFalse(start("c1\nw1\n"))
        self.assertTrue(start("c1\nw2\n"))
        self.assertFalse(start())
        self.assertTrue((self.helper.STATE / "start.lock").is_file())

    def test_a_letter_with_modifiers_is_the_same_key_in_either_case(self):
        for written in ["ctrl+a", "ctrl+A", "CTRL+A", "Control+A"]:
            self.assertEqual(self.helper.chord(written.split("+")), "ctrl+a", written)
        self.assertEqual(self.helper.chord(["ctrl", "shift", "T"]), "ctrl+shift+t")
        self.assertEqual(self.helper.chord(["shift", "A"]), "shift+a")
        self.assertEqual(self.helper.chord(["Meta", "Q"]), "super+q")

    def test_a_letter_on_its_own_keeps_its_case(self):
        self.assertEqual(self.helper.chord(["A"]), "A")
        self.assertEqual(self.helper.chord(["a"]), "a")

    def test_common_key_names_are_accepted_in_any_case(self):
        names = {
            "Up": ["ArrowUp", "ARROWUP", "arrowup", "Up", "UP"],
            "Down": ["ArrowDown", "ARROWDOWN", "down"],
            "Left": ["ArrowLeft", "ARROWLEFT", "LEFT"],
            "Right": ["ArrowRight", "arrowright", "Right"],
            "Return": ["Enter", "ENTER", "Return", "RETURN"],
            "Escape": ["Escape", "ESCAPE", "Esc"],
            "Tab": ["Tab", "TAB"],
            "BackSpace": ["Backspace", "BACKSPACE", "BackSpace"],
            "Delete": ["Delete", "DELETE", "Del"],
            "Home": ["Home", "HOME"],
            "End": ["End", "END"],
            "Prior": ["PageUp", "PAGEUP", "Page_Up"],
            "Next": ["PageDown", "pagedown", "PAGE_DOWN"],
        }
        for keysym, written in names.items():
            for name in written:
                self.assertEqual(self.helper.chord([name]), keysym, name)
        for number in range(1, 13):
            for name in [f"F{number}", f"f{number}"]:
                self.assertEqual(self.helper.chord([name]), f"F{number}", name)

    def test_names_combine_with_modifiers(self):
        self.assertEqual(self.helper.chord("ctrl+shift+ArrowLeft".split("+")), "ctrl+shift+Left")
        self.assertEqual(self.helper.chord("alt+F4".split("+")), "alt+F4")
        self.assertEqual(self.helper.chord("SHIFT+TAB".split("+")), "shift+Tab")

    def test_other_key_names_pass_through_unchanged(self):
        self.assertEqual(self.helper.chord(["XF86AudioPlay"]), "XF86AudioPlay")
        self.assertEqual(self.helper.chord(["ctrl", "XF86AudioPlay"]), "ctrl+XF86AudioPlay")

    def test_press_and_hotkey_send_the_same_chord(self):
        sent = []
        self.helper.xdotool = lambda *args: sent.append(args)
        for argv in (["hotkey", "ctrl+A"], ["press", "A", "ctrl"], ["hotkey", "ArrowLeft"], ["press", "arrowleft"]):
            self.patch(sys, "argv", ["kumoba-desktop", *argv])
            self.helper.main()
        self.assertEqual(sent, [("key", "--", "ctrl+a")] * 2 + [("key", "--", "Left")] * 2)


if __name__ == "__main__":
    unittest.main()
