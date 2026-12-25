#!/usr/bin/env python3
"""Offline regressions: python3 -m unittest discover -s scripts/harbor -p 'test_*.py'."""
import copy
import contextlib
import io
from collections import defaultdict
import importlib.util
import json
import sqlite3
from pathlib import Path
import tempfile
import unittest
from types import SimpleNamespace

spec = importlib.util.spec_from_file_location("cache_diff", Path(__file__).with_name("cache-loss-diff.py"))
cache = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cache)
bench = cache.bench()


def body(text="original", system="stable", **extra):
    return {"messages": [{"role": "user", "content": text}], "system": system, **extra}


def classify(a, b, ia=None, ib=None):
    return cache.classify_change(json.dumps(a), json.dumps(b),
                                 json.dumps(ia) if ia is not None else None,
                                 json.dumps(ib) if ib is not None else None)[0]


class AttributionTests(unittest.TestCase):
    def test_keepwarm_body_identity_requires_a_ping_row(self):
        row = dict(request_id="request.keepwarm3", keep_warm=1)
        self.assertEqual(cache.captured_request_id(row), "request")
        row["keep_warm"] = 0
        self.assertEqual(cache.captured_request_id(row), "request.keepwarm3")

    def run_with(self, rows, records, loss):
        """`analyse` over a run directory holding just these rows and bodies."""
        with tempfile.TemporaryDirectory() as directory:
            run = Path(directory)
            with contextlib.closing(sqlite3.connect(run / "kompressor-stats.db")) as db, db:
                db.execute("CREATE TABLE proxy_requests (request_id TEXT, time_ms INT, keep_warm INT)")
                db.execute("CREATE TABLE optimization_events (request_id TEXT, messages_total INT)")
                db.executemany("INSERT INTO proxy_requests VALUES (?, ?, ?)", rows)
            lines = [json.dumps(dict(request_id=rid, dir=direction, body=json.dumps(value)))
                     for rid, direction, value in records]
            # What a ping leaves in the capture: its outcome, and no body.
            lines.append(json.dumps(dict(request_id="a.keepwarm1", dir="keep-warm",
                                         status=200, read=1000)))
            (run / "kompressor-bodies.jsonl").write_text("\n".join(lines))
            module = SimpleNamespace(cache_losses=lambda _: [loss])
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                code = cache.analyse(run, module)
            return code, output.getvalue()

    LOSS_AFTER_PING = dict(before_request_id="a.keepwarm1", request_id="b", was=1000,
                           now=0, lost=1000, gap_ms=400000)

    def test_a_loss_after_a_ping_is_diffed_against_the_request_the_ping_repeated(self):
        # The run of 2026-11-22 06:14: the last cache observation before the
        # loss was a ping, and the tool said "no body pair captured" although
        # the request the ping repeated was captured in full.
        code, output = self.run_with(
            [("a", 1, 0), ("a.keepwarm1", 2, 1), ("b", 3, 0)],
            [("a", "client->proxy", body("unchanged")),
             ("a", "proxy->upstream", body("unchanged")),
             ("b", "client->proxy", body("unchanged")),
             ("b", "proxy->upstream", body("unchanged"))],
            self.LOSS_AFTER_PING)
        self.assertEqual(code, 0)
        self.assertNotIn("no body pair", output)
        self.assertIn("PROVIDER_CANDIDATE", output)

    def test_a_rewrite_between_a_ping_and_the_next_request_is_still_ours(self):
        # The point of following the ping to its body: a prefix this proxy
        # changed after the ping must not hide behind "cannot say".
        code, output = self.run_with(
            [("a", 1, 0), ("a.keepwarm1", 2, 1), ("b", 3, 0)],
            [("a", "client->proxy", body("what the client sent")),
             ("a", "proxy->upstream", body("what the client sent")),
             ("b", "client->proxy", body("what the client sent")),
             ("b", "proxy->upstream", body("what the proxy made of it"))],
            self.LOSS_AFTER_PING)
        self.assertEqual(code, 1, output)
        self.assertNotIn("no body pair", output)

    def test_a_ping_is_read_from_the_body_prepare_produced(self):
        # One `proxy->upstream` body per request is what the proxy captures,
        # and it is the body a ping re-sends. Should a capture ever hold a
        # second under the same id, the first is still the one.
        code, output = self.run_with(
            [("a", 1, 0), ("a.keepwarm1", 2, 1), ("b", 3, 0)],
            [("a", "client->proxy", body("unchanged")),
             ("a", "proxy->upstream", body("unchanged")),
             ("a", "proxy->upstream", body("a later record under the same id")),
             ("b", "client->proxy", body("unchanged")),
             ("b", "proxy->upstream", body("unchanged"))],
            self.LOSS_AFTER_PING)
        self.assertEqual(code, 0, output)
        self.assertIn("PROVIDER_CANDIDATE", output)

    def test_a_ping_whose_request_was_not_captured_is_said_to_be_unknown(self):
        code, output = self.run_with(
            [("a", 1, 0), ("a.keepwarm1", 2, 1), ("b", 3, 0)],
            [("b", "client->proxy", body("unchanged")),
             ("b", "proxy->upstream", body("unchanged"))],
            self.LOSS_AFTER_PING)
        self.assertEqual(code, 0)
        self.assertIn("no body pair", output)

    def test_moving_cache_marker_is_not_content_damage(self):
        a, b = body(), body()
        a["messages"][0]["content"] = [{"type": "text", "text": "original",
                                         "cache_control": {"type": "ephemeral"}}]
        b["messages"].append({"role": "assistant", "content": "next"})
        self.assertEqual(classify(a, b, a, b), "METADATA")

    def test_client_system_change_is_not_proxy_owned(self):
        a, b = body(), body(system="new client instruction")
        self.assertEqual(classify(a, b, a, b), "CLIENT")
        self.assertEqual(classify(a, b), "UNKNOWN")

    def test_client_message_edit_and_proxy_promotion_are_distinct(self):
        a, b = body("ref:k_example"), body("restored fragment")
        original = body("restored fragment")
        self.assertEqual(classify(a, b, original, original), "PROXY")
        self.assertEqual(classify(a, b, a, b), "CLIENT")
        self.assertEqual(classify(b, a, original, original), "PROXY")

    def test_client_change_does_not_hide_proxy_change(self):
        a, b = body("ref:k_example"), body("restored", system="client changed")
        self.assertEqual(classify(a, b, body("restored"), b), "PROXY")

    def test_missing_or_mixed_ingress_does_not_prove_ownership(self):
        a, b = body("old summary"), body("new summary")
        self.assertEqual(classify(a, b, body("old raw"), body("new raw")), "UNKNOWN")
        self.assertEqual(classify(a, b, {"messages": []}, {"messages": []}), "UNKNOWN")

    def test_own_tool_change_and_history_truncation(self):
        a = body(tools=[{"name": cache.OUR_TOOL, "description": "a"}])
        b = copy.deepcopy(a)
        b["tools"][0]["description"] = "b"
        self.assertEqual(classify(a, b), "PROXY")
        self.assertEqual(classify(body(), {"messages": [], "system": "stable"}), "UNKNOWN")

    def test_tool_arguments_are_not_normalized_as_cache_metadata(self):
        a = body()
        a["messages"][0]["content"] = [{"type": "tool_use", "name": "write",
                                         "input": {"cache_control": "old"}}]
        b = copy.deepcopy(a)
        b["messages"][0]["content"][0]["input"]["cache_control"] = "new"
        self.assertEqual(classify(a, b, a, b), "CLIENT")

    def test_agent_tools_and_string_input(self):
        a, b = body(tools=[]), body(tools=[{"name": "new_client_tool"}])
        self.assertEqual(classify(a, b, a, b), "CLIENT")
        a, b = {"input": "old"}, {"input": "new"}
        self.assertEqual(classify(a, b, a, b), "CLIENT")
        self.assertEqual(classify(a, a), "PROVIDER_CANDIDATE")


class AccountingTests(unittest.TestCase):
    def test_anthropic_cache_warming_does_not_start_new_session(self):
        rows = [dict(conversation="a", time_ms=1, prompt_tokens=1000,
                     cache_read_tokens=0, cache_write_tokens=0, tokens_in=100),
                dict(conversation="a", time_ms=2, prompt_tokens=2,
                     cache_read_tokens=1000, cache_write_tokens=100, tokens_in=200)]
        self.assertEqual(bench.billed_tokens(rows, "tokens_in", "anthropic"), (210, 300, 200))
        # The same remainder drop with reliable message counts is also continuous.
        rows[0]["messages_total"], rows[1]["messages_total"] = 5, 7
        self.assertEqual(bench.billed_tokens(rows, "tokens_in"), (210, 300, 200))
        rows[1]["messages_total"] = 2
        self.assertEqual(bench.billed_tokens(rows, "tokens_in", "anthropic"), (300, 300, 300))

    def test_full_cost_prices_each_model_and_includes_pings(self):
        rows = [dict(model="claude-opus-5-5", prompt_tokens=1_000_000, completion_tokens=1_000_000,
                     cache_write_tokens=1_000_000, cache_write_1h_tokens=400_000),
                dict(model="claude-opus-5-5", keep_warm=1, cache_read_tokens=1_000_000),
                dict(model="claude-opus-4-8", cache_read_tokens=1_000_000)]
        cost = bench.full_cost(rows)
        # 4 in + 20 out + 0.6 * 5 + 0.4 * 8: the 1h share is part of the write.
        self.assertAlmostEqual(cost["by_model"]["claude-opus-5-5"], 30.2 + 0.2)
        self.assertAlmostEqual(cost["usd"], 30.9)
        self.assertAlmostEqual(cost["keepwarm_usd"], 0.2)
        self.assertEqual(cost["unpriced"], {})
        self.assertIn("$30.9000", bench.full_cost_line(cost))

    def test_full_cost_names_what_it_could_not_price(self):
        unknown = dict(model="some-model", prompt_tokens=10)
        cost = bench.full_cost([unknown, dict(model="other", status=500)])
        self.assertIsNone(cost["usd"])
        self.assertEqual(cost["unpriced"], {"some-model": 1})
        line = bench.full_cost_line(cost)
        self.assertIn("n/a", line)
        self.assertIn("NOT PRICED: 1 some-model request(s)", line)
        mixed = bench.full_cost([unknown, dict(model="claude-opus-5-5", prompt_tokens=1_000_000)])
        self.assertAlmostEqual(mixed["usd"], 4.0)
        self.assertIn("NOT PRICED", bench.full_cost_line(mixed))

    def test_engine_participation_is_not_compression(self):
        # The 2026-11-11 review: smoke runs reported 8-17 "requests_compressed"
        # with tokens_in == tokens_out on every row.
        # every column a proxy_requests row carries, as the self-test's rows do
        keys = ['time_ms', 'request_id', 'model', 'status', 'stream', 'prompt_tokens', 'completion_tokens', 'cache_read_tokens', 'cache_write_tokens', 'retrieve_rounds', 'retrieve_tokens_injected', 'upstream_ms', 'total_ms', 'error', 'mode', 'tokens_in', 'tokens_out', 'chars_in', 'chars_out', 'messages_total', 'messages_compressed', 'messages_skipped', 'frozen_messages', 'skipped_by_reason', 'outcome', 'skipped_tokens_by_reason', 'conversation', 'refs_emitted', 'ref_bytes_emitted', 'content_types']
        def row(tokens_in, tokens_out, outcome=None, **extra):
            return dict(dict.fromkeys(keys), status=200, stream=1, prompt_tokens=1000, completion_tokens=10,
                        cache_read_tokens=0, retrieve_rounds=0, model="m",
                        tokens_in=tokens_in, tokens_out=tokens_out,
                        chars_in=tokens_in * 4, chars_out=tokens_out * 4,
                        outcome=outcome, **extra)
        eff = bench.efficiency([row(500, 500), row(500, 500)], [])
        self.assertEqual((eff["requests_processed"], eff["requests_changed"],
                          eff["requests_token_reduced"]), (2, 0, 0))
        self.assertEqual(eff["requests_compressed"], eff["requests_processed"])
        flags = bench.validity_flags(eff, {"counts": (1, 1)}, {}, "recoverable")
        self.assertTrue(any("none came out smaller" in f for f in flags), flags)
        self.assertFalse(any("TRAFFIC" in f for f in flags), flags)
        # A row with no engine row at all is not "relayed unparsed" by fiat.
        none = bench.efficiency([dict(row(0, 0), tokens_in=None)], [])
        flags = bench.validity_flags(none, {"counts": (1, 1)}, {}, "recoverable")
        self.assertTrue(any("never got past setup" in f for f in flags), flags)

    def test_range_status_is_counted_when_present(self):
        retrievals = [dict(found=1, ranged=1, returned_tokens=10, range_status="normalized"),
                      dict(found=1, ranged=0, returned_tokens=90, range_status="unusable"),
                      dict(found=1, ranged=0, returned_tokens=90, range_status=None)]
        eff = bench.efficiency([], retrievals)
        self.assertEqual(eff["retrieval_range_status"], {"normalized": 1, "unusable": 1})

    def test_discarded_rewrite_has_no_weighted_or_unique_savings(self):
        rows = [dict(conversation="a", time_ms=1, prompt_tokens=1000,
                     tokens_in=1000, tokens_out=500, outcome="discarded")]
        self.assertEqual(bench.billed_tokens(rows, "tokens_in"),
                         bench.billed_tokens(rows, "tokens_out"))

    def test_loss_retains_exact_pair_when_token_counts_repeat(self):
        rows = [dict(conversation="a", request_id=str(i), time_ms=i * 1000,
                     cache_read_tokens=n, retrieve_rounds=0)
                for i, n in enumerate([100, 50, 100, 50])]
        self.assertEqual([(x['before_request_id'], x['request_id'])
                         for x in bench.cache_losses(rows)], [("0", "1"), ("2", "3")])

    def test_injection_overhead_is_not_reported_as_saved(self):
        row = defaultdict(lambda: None, tokens_in=1000, tokens_out=400,
                          prompt_tokens=100, completion_tokens=10, status=200,
                          retrieve_rounds=1, retrieve_tokens_injected=353)
        events = [dict(found=1, expired=0, ranged=0, withheld=0,
                       returned_tokens=300)]
        result = bench.efficiency([row], events, provider="anthropic")
        self.assertEqual(result["saved_net"], 300)  # legacy field preserved
        self.assertEqual(result["saved_after_injection"], 247)

    def test_truncated_stream_is_not_reported_as_an_unexplained_refusal(self):
        row = defaultdict(lambda: None, status=200, stream=1, model="test-model",
                          error="upstream stream ended early")
        result = bench.efficiency([row], [], provider="anthropic")
        self.assertEqual(result["requests_failed"], 1)
        self.assertEqual(result["requests_answered_nothing"], 0)
        row["error"] = None
        self.assertEqual(bench.efficiency([row], [], provider="anthropic")
                         ["requests_answered_nothing"], 1)

    def test_binary_identity_tracks_bytes(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "binary"
            path.write_bytes(b"abc")
            self.assertEqual(bench.file_sha256(path),
                             "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
            original = bench.file_sha256(path)
            path.write_bytes(b"abcd")
            self.assertNotEqual(bench.file_sha256(path), original)
            self.assertIsNone(bench.file_sha256(Path(directory) / "missing"))


if __name__ == "__main__":
    unittest.main()
