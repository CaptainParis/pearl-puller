"""Admin screen tests that need no terminal.

Run: python3 -m unittest discover -s vps/tests
"""

import json
import os
import shutil
import sys
import tempfile
import threading
import unittest
from unittest import mock
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import dripleaf_tui as tui  # noqa: E402


class Answer(BaseHTTPRequestHandler):
    body = b"[1, 2]"

    def log_message(self, *a):
        pass

    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Length", str(len(Answer.body)))
        self.end_headers()
        self.wfile.write(Answer.body)


class TuiTest(unittest.TestCase):
    def setUp(self):
        self.srv = ThreadingHTTPServer(("127.0.0.1", 0), Answer)
        threading.Thread(target=self.srv.serve_forever, daemon=True).start()
        self.tmp = tempfile.mkdtemp(prefix="dripleaf-tui-test-")
        self.config = os.path.join(self.tmp, "config.json")
        with open(self.config, "w") as f:
            json.dump({"api": {"enabled": True, "admin_password": "pw",
                               "bind": "127.0.0.1:%d" % self.srv.server_address[1]}}, f)

    def tearDown(self):
        self.srv.shutdown()
        self.srv.server_close()
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_an_answer_that_isnt_an_object_shows_as_an_error(self):
        for body in (b"[1, 2]", b"null", b"5", b"\xff not json"):
            Answer.body = body
            bot = tui.Bot("b", self.config, log=os.path.join(self.tmp, "missing.log"))
            bot.poll()
            state, _, fields, line, _ = bot.view()
            self.assertEqual(state, "offline", body)
            self.assertEqual(fields["chambers"], "-")
            self.assertTrue(line, body)

    def test_wrap_ends_at_any_width(self):
        for width in (-5, 0, 1, 2, 3, 10):
            rows = tui.wrap("héllo 漢字 " * 30, width)
            self.assertTrue(rows)
        self.assertEqual(tui.wrap("abcdef", 4), ["abcd", "  ef"])

    def test_bots_only_root_can_read_say_sudo(self):
        home = os.path.join(self.tmp, "home")
        bot = os.path.join(home, "bots", "one")
        os.makedirs(bot)
        if os.geteuid() == 0:
            self.skipTest("root can read everything")
        with mock.patch.object(tui.os, "geteuid", lambda: 1000):
            self.assertFalse(tui.needs_sudo(home, []))
            os.chmod(bot, 0)  # like 0750 dripleaf:dripleaf for someone else
            try:
                self.assertEqual(tui.find_bots(home, []), [])  # its config looks missing
                self.assertTrue(tui.needs_sudo(home, []))
            finally:
                os.chmod(bot, 0o755)
        with mock.patch.object(tui.os, "geteuid", lambda: 0):
            self.assertFalse(tui.needs_sudo(home, []))


if __name__ == "__main__":
    unittest.main()
