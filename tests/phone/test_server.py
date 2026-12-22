"""Unit tests of the phone line's MCP server, images/phone-server.py.

The Rust tests in src/phone.rs run the server as a process against the
switchboard; these run it in-process, so its coverage can be measured
(coverage/phone.xml for SonarQube Cloud, coverage/phone.lcov for the ratchet).
Standard library only: python3 -m unittest discover -s tests/phone
"""

import contextlib
import importlib.util
import io
import json
import os
import pathlib
import runpy
import sys
import tempfile
import threading
import unittest
from unittest import mock

SERVER = pathlib.Path(__file__).resolve().parents[2] / "images" / "phone-server.py"
NUMBER = "987-223323-2323"
CALLER = "123-456789-0123"


def load():
    spec = importlib.util.spec_from_file_location("phone_server", SERVER)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class PhoneServerTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        root = pathlib.Path(self.tmp.name)
        self.inbox = root / "inbox"
        self.outbox = root / "outbox"
        self.inbox.mkdir()
        self.outbox.mkdir()
        self.server = load()
        self.server.NUMBER = NUMBER
        self.server.INBOX = str(self.inbox)
        self.server.OUTBOX = str(self.outbox)
        self.server.RESULT_WAIT = 0.3

    def ring(self, name, body):
        path = self.inbox / name
        path.write_text(body if isinstance(body, str) else json.dumps(body), encoding="utf-8")
        return path

    def rpc(self, *messages):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            for message in messages:
                self.server.handle(message)
        return [json.loads(line) for line in out.getvalue().splitlines()]

    def tool(self, name, **arguments):
        (reply,) = self.rpc(
            {"id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}}
        )
        return reply

    def test_a_number_has_three_groups_of_digits(self):
        self.assertTrue(self.server.is_number(NUMBER))
        self.assertFalse(self.server.is_number("987-223323"))
        self.assertFalse(self.server.is_number("987-22332x-2323"))

    def shown(self):
        got = []
        self.server.hand_over(got.extend)
        return got

    def test_a_call_is_shown_once_and_then_moved_to_seen(self):
        self.ring("a.json", {"from": CALLER, "message": "which port?"})
        self.assertEqual(self.shown(), [{"from": CALLER, "message": "which port?"}])
        self.assertTrue((self.inbox / "seen" / "a.json").exists())
        self.assertEqual(self.shown(), [])

    def test_a_call_whose_hand_over_fails_stays_waiting(self):
        self.ring("a.json", {"from": CALLER, "message": "which port?"})

        def broken(calls):
            raise BrokenPipeError("nobody reads")

        with self.assertRaises(BrokenPipeError):
            self.server.hand_over(broken)
        self.assertTrue((self.inbox / "a.json").exists())
        self.assertFalse((self.inbox / "seen" / "a.json").exists())
        self.assertEqual(self.shown(), [{"from": CALLER, "message": "which port?"}])

    def test_a_claimed_call_is_not_shown_twice(self):
        self.ring("a.json", {"from": CALLER, "message": "once"})
        calls, claims = self.server.claim()
        self.assertEqual(len(calls), 1)
        self.assertEqual(self.shown(), [], "another reader does not see a claimed call")
        self.server.settle(claims, True)
        self.assertTrue((self.inbox / "seen" / "a.json").exists())

    def test_unreadable_and_forged_calls_are_not_shown(self):
        broken = self.ring("broken.json", "{not json")
        self.ring("forged.json", {"from": "nobody", "message": "x"})
        self.ring(".partial.json", {"from": CALLER, "message": "half"})
        self.assertEqual(self.shown(), [])
        self.assertTrue(broken.exists(), "a call that cannot be read stays waiting")
        self.assertTrue((self.inbox / "seen" / "forged.json").exists())
        self.assertTrue((self.inbox / ".partial.json").exists())

    def test_settling_a_vanished_claim_is_harmless(self):
        self.server.settle(["gone.json"], True)
        self.assertFalse((self.inbox / "seen" / "gone.json").exists())

    def test_an_inbox_that_cannot_be_read_has_no_calls(self):
        self.server.INBOX = str(self.inbox / "missing" / "deeper")
        with mock.patch.object(os, "listdir", side_effect=OSError("gone")):
            self.assertEqual(self.shown(), [])

    def test_a_call_is_refused_before_it_reaches_the_outbox(self):
        self.assertEqual(self.server.call("nobody", "hi"), "refused: not a phone number")
        too_long = "x" * (self.server.MAX_MESSAGE + 1)
        self.assertEqual(self.server.call(NUMBER, too_long), "refused: message longer than 60 KiB")
        self.assertEqual(list(self.outbox.iterdir()), [])

    def test_a_call_returns_the_switchboards_answer(self):
        def switchboard():
            while True:
                calls = list(self.outbox.glob("*.json"))
                if calls:
                    calls[0].with_suffix(".result").write_text("delivered\n", encoding="utf-8")
                    return

        thread = threading.Thread(target=switchboard)
        thread.start()
        self.assertEqual(self.server.call(CALLER, "hello"), "delivered")
        thread.join()
        (sent,) = self.outbox.glob("*.json")
        self.assertEqual(json.loads(sent.read_text(encoding="utf-8")), {"to": CALLER, "message": "hello"})
        self.assertEqual(list(self.outbox.glob("*.result")), [])

    def test_a_call_without_a_switchboard_gets_no_answer(self):
        self.server.RESULT_WAIT = 0.15
        self.assertEqual(self.server.call(CALLER, "hello"), "no answer from the switchboard")

    def hook(self, event):
        out = io.StringIO()
        with mock.patch.object(sys, "stdin", io.StringIO("{}")), contextlib.redirect_stdout(out):
            self.server.hook(event)
        return out.getvalue()

    def test_the_prompt_hook_adds_the_waiting_calls(self):
        self.assertEqual(self.hook("prompt"), "")
        self.ring("a.json", {"from": CALLER, "message": "which port?"})
        out = json.loads(self.hook("prompt"))["hookSpecificOutput"]
        self.assertEqual(out["hookEventName"], "UserPromptSubmit")
        self.assertIn("Call from " + CALLER + ":\nwhich port?", out["additionalContext"])
        self.assertIn(self.server.CALL_RULES, out["additionalContext"])
        self.assertEqual(self.hook("prompt"), "")

    def test_the_stop_hook_blocks_only_while_calls_wait(self):
        self.assertEqual(self.hook("stop"), "")
        self.ring("a.json", {"from": CALLER, "message": "answer me"})
        out = json.loads(self.hook("stop"))
        self.assertEqual(out["decision"], "block")
        self.assertIn("answer me", out["reason"])
        self.assertEqual(self.hook("stop"), "")

    def test_a_hook_without_a_line_shows_nothing(self):
        self.server.NUMBER = ""
        self.ring("a.json", {"from": CALLER, "message": "x"})
        self.assertEqual(self.hook("prompt"), "")
        self.assertTrue((self.inbox / "a.json").exists())

    def test_a_hook_whose_output_fails_keeps_the_call(self):
        self.ring("a.json", {"from": CALLER, "message": "x"})
        stdout = mock.Mock()
        stdout.flush.side_effect = BrokenPipeError("closed")
        with mock.patch.object(sys, "stdin", io.StringIO("{}")), mock.patch.object(sys, "stdout", stdout):
            with self.assertRaises(BrokenPipeError):
                self.server.hook("prompt")
        self.assertTrue((self.inbox / "a.json").exists())

    def test_a_hook_whose_stdin_fails_still_runs(self):
        stdin = mock.Mock()
        stdin.read.side_effect = OSError("closed")
        self.ring("a.json", {"from": CALLER, "message": "x"})
        out = io.StringIO()
        with mock.patch.object(sys, "stdin", stdin), contextlib.redirect_stdout(out):
            self.server.hook("stop")
        self.assertEqual(json.loads(out.getvalue())["decision"], "block")

    def wait(self, sleep=None):
        err = io.StringIO()
        with (
            mock.patch.object(sys, "stdin", io.StringIO("{}")),
            mock.patch.object(sys, "stderr", err),
            mock.patch.object(self.server.time, "sleep", side_effect=sleep),
        ):
            code = self.server.hook("wait")
        return code, err.getvalue()

    def test_the_waiter_wakes_the_bot_with_a_call(self):
        self.ring("a.json", {"from": CALLER, "message": "which port?"})
        code, err = self.wait()
        self.assertEqual(code, 2)
        self.assertIn("Call from " + CALLER + ":\nwhich port?", err)
        self.assertIn(self.server.CALL_RULES, err)
        self.assertTrue((self.inbox / "seen" / "a.json").exists())

    def test_the_waiter_waits_until_a_call_comes(self):
        rounds = []

        def sleep(_):
            rounds.append(1)
            if len(rounds) == 2:
                self.ring("a.json", {"from": CALLER, "message": "late"})

        code, err = self.wait(sleep)
        self.assertEqual((code, len(rounds)), (2, 2))
        self.assertIn("late", err)

    def test_a_replaced_waiter_stops_without_waking(self):
        def sleep(_):
            (self.inbox / ".waiter").write_text("newer", encoding="utf-8")
            self.ring("a.json", {"from": CALLER, "message": "for the newer one"})

        code, err = self.wait(sleep)
        self.assertEqual((code, err), (0, ""))
        self.assertTrue((self.inbox / "a.json").exists())

    def test_a_waiter_without_an_inbox_stops(self):
        self.server.INBOX = str(self.inbox / "gone")
        self.assertEqual(self.wait(), (0, ""))

    def test_a_waiter_whose_output_fails_keeps_the_call(self):
        self.ring("a.json", {"from": CALLER, "message": "x"})
        stderr = mock.Mock()
        stderr.flush.side_effect = BrokenPipeError("closed")
        with mock.patch.object(sys, "stdin", io.StringIO("{}")), mock.patch.object(sys, "stderr", stderr):
            self.assertEqual(self.server.hook("wait"), 0)
        self.assertTrue((self.inbox / "a.json").exists())

    def test_a_waiter_without_a_line_stops(self):
        self.server.NUMBER = ""
        self.assertEqual(self.wait(), (0, ""))

    def test_initialize_ping_and_the_tool_list(self):
        init, ping, tools = self.rpc(
            {"id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}},
            {"id": 2, "method": "ping"},
            {"id": 3, "method": "tools/list"},
        )
        self.assertEqual(init["result"]["protocolVersion"], "2025-03-26")
        self.assertEqual(init["result"]["capabilities"], {"tools": {}})
        self.assertEqual(ping["result"], {})
        self.assertEqual(
            [t["name"] for t in tools["result"]["tools"]],
            ["phone_number", "phone_call", "phone_inbox"],
        )

    def test_notifications_and_unknown_methods(self):
        self.assertEqual(self.rpc({"method": "notifications/initialized"}), [])
        (reply,) = self.rpc({"id": 4, "method": "resources/list"})
        self.assertEqual(reply["error"]["code"], -32601)

    def test_the_tools(self):
        self.assertEqual(self.tool("phone_number")["result"]["content"][0]["text"], NUMBER)
        refused = self.tool("phone_call", number="x", message="hi")["result"]
        self.assertTrue(refused["isError"])
        self.assertEqual(self.tool("phone_inbox")["result"]["content"][0]["text"], "no new calls")
        self.ring("a.json", {"from": CALLER, "message": "hi"})
        shown = json.loads(self.tool("phone_inbox")["result"]["content"][0]["text"])
        self.assertEqual(shown, [{"from": CALLER, "message": "hi"}])
        self.assertEqual(self.tool("phone_dial")["error"]["code"], -32601)

    def test_the_tools_without_a_line(self):
        self.server.NUMBER = ""
        result = self.tool("phone_number")["result"]
        self.assertTrue(result["isError"])
        self.assertEqual(result["content"][0]["text"], "this session has no phone line")

    def test_main_skips_what_is_not_a_request(self):
        lines = "\n".join(["", "{broken", "[1]", json.dumps({"id": 1, "method": "ping"})]) + "\n"
        out = io.StringIO()
        with mock.patch.object(sys, "stdin", io.StringIO(lines)), contextlib.redirect_stdout(out):
            self.server.main()
        self.assertEqual([json.loads(line)["id"] for line in out.getvalue().splitlines()], [1])

    def run_script(self, argv, stdin):
        env = {
            "MISTRAL_HERE_PHONE": NUMBER,
            "MISTRAL_HERE_PHONE_INBOX": str(self.inbox),
            "MISTRAL_HERE_PHONE_OUTBOX": str(self.outbox),
        }
        out = io.StringIO()
        with (
            mock.patch.dict(os.environ, env),
            mock.patch.object(sys, "argv", [str(SERVER), *argv]),
            mock.patch.object(sys, "stdin", io.StringIO(stdin)),
            contextlib.redirect_stdout(out),
        ):
            runpy.run_path(str(SERVER), run_name="__main__")
        return out.getvalue()

    def test_the_script_runs_the_server_or_a_hook(self):
        served = self.run_script([], json.dumps({"id": 7, "method": "ping"}) + "\n")
        self.assertEqual(json.loads(served)["id"], 7)
        self.ring("a.json", {"from": CALLER, "message": "hi"})
        hooked = self.run_script(["hook", "stop"], "{}")
        self.assertEqual(json.loads(hooked)["decision"], "block")
        self.assertEqual(self.run_script(["hook"], "{}"), "")
        self.ring("b.json", {"from": CALLER, "message": "wake up"})
        with mock.patch.object(sys, "stderr", io.StringIO()), self.assertRaises(SystemExit) as woke:
            self.run_script(["hook", "wait"], "{}")
        self.assertEqual(woke.exception.code, 2)


    def test_without_ringing_there_is_no_channel(self):
        (init,) = self.rpc({"id": 1, "method": "initialize", "params": {}})
        self.assertNotIn("experimental", init["result"]["capabilities"])
        self.assertNotIn("<channel>", init["result"]["instructions"])

    def test_a_ringing_server_announces_the_channel(self):
        self.server.RING = True
        (init,) = self.rpc({"id": 1, "method": "initialize", "params": {}})
        self.assertEqual(init["result"]["capabilities"]["experimental"], {"vibe/channel": {}})
        self.assertIn("<channel>", init["result"]["instructions"])

    def test_a_rung_call_is_pushed_once_and_counts_as_shown(self):
        self.ring("a.json", {"from": CALLER, "message": "which port?"})
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.server.hand_over(self.server.ring)
            self.server.hand_over(self.server.ring)
        (pushed,) = [json.loads(line) for line in out.getvalue().splitlines()]
        self.assertEqual(pushed["method"], "notifications/vibe/channel")
        self.assertEqual(pushed["params"], {"content": "which port?", "meta": {"from": CALLER}})
        self.assertTrue((self.inbox / "seen" / "a.json").exists())
        self.assertEqual(self.hook("prompt"), "", "the hooks do not deliver it again")

    def test_the_ring_loop_keeps_going_after_an_error(self):
        self.ring("a.json", {"from": CALLER, "message": "hi"})
        rounds = []

        def sleep(_):
            rounds.append(1)
            if len(rounds) == 2:
                raise KeyboardInterrupt

        out = io.StringIO()
        with (
            mock.patch.object(self.server, "hand_over", side_effect=[OSError("busy"), True]),
            mock.patch.object(self.server.time, "sleep", side_effect=sleep),
            contextlib.redirect_stdout(out),
            self.assertRaises(KeyboardInterrupt),
        ):
            self.server.ring_loop()
        self.assertEqual(len(rounds), 2)

    def test_ringing_starts_once_the_client_is_initialized(self):
        started = []
        with mock.patch.object(self.server.threading, "Thread") as thread:
            thread.return_value.start.side_effect = lambda: started.append(1)
            self.rpc({"method": "notifications/initialized"})
            self.server.RING = True
            self.rpc({"method": "notifications/initialized"})
        self.assertEqual(started, [1])
        self.assertIs(thread.call_args.kwargs["target"], self.server.ring_loop)

    def test_the_script_rings_with_ring(self):
        served = self.run_script(["--ring"], json.dumps({"id": 1, "method": "initialize", "params": {}}) + "\n")
        self.assertIn("experimental", json.loads(served)["result"]["capabilities"])


if __name__ == "__main__":
    unittest.main()
