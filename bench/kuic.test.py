#!/usr/bin/env python3
import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import kuic
import kuic_landing as landing


def report(rows):
    """A swole `--report` of `{name: (base, head)}`, either side None when only one has the row."""
    benchmarks = {}
    for name, (base, head) in rows.items():
        entry = {}
        if base is not None:
            entry["base"] = {"instructions": {"value": base, "unit": "instructions"}}
        if head is not None:
            entry["head"] = {"instructions": {"value": head, "unit": "instructions"}}
        benchmarks[name] = entry
    return {"benchmarks": benchmarks}


STREAMS = "rs/kuic/benches/streams.rs::send_write_size[window_64k/bytes_64]"
RECEIVE = "rs/kuic/benches/receive.rs::receive_lease[read/streams_256/packets_16]"
HANDSHAKE = "rs/kuic/benches/endpoint.rs::endpoint_handshake::plaintext"
SENT = "rs/kuic/benches/sent_packets.rs::typical_connection"
SCHEDULE = "rs/kuic/benches/streams.rs::schedule::pop[groups_1_queued_1]"


class Landing(unittest.TestCase):
    def test_quest_report(self):
        sha = "a" * 40
        ordinary = {"name": "other", "base": 1, "head": 2, "miss": False}
        moved = dict(ordinary, name="control", miss=True)
        for rows, limits, outcome in (
            ([ordinary], {}, "pass"),
            ([moved], {"control": 1}, "accepted"),
            ([ordinary] * 100 + [moved], {}, "regression"),
            (None, {}, "measurement_failure"),
        ):
            with self.subTest(outcome), tempfile.TemporaryDirectory() as directory:
                path = Path(directory) / "count.json"
                result = Path(directory) / "result.json"
                subject = "Direct push"
                if rows:
                    subject = "Change (#42)"
                    functions = [["Instructions by function", [[1, "moved_function"], [2, "x" * 1100]]]]
                    report = {"base": "parent", "head": sha, "rows": rows, "functions": functions}
                    path.write_text(json.dumps(report))
                with (
                    mock.patch("sys.argv", ["landing", "report", str(path), "--quest-report", str(result)]),
                    mock.patch("subprocess.check_output", return_value=f"{sha}\nparent\n{subject}\n"),
                    mock.patch.dict("os.environ", GITHUB_STEP_SUMMARY=str(Path(directory) / "summary")),
                    mock.patch.object(landing, "allowances", return_value=limits),
                    mock.patch.object(landing, "post"),
                    mock.patch("builtins.print"),
                ):
                    self.assertEqual(landing.main(), outcome in ("regression", "measurement_failure"))
                data = json.loads(result.read_text())
                details = data.pop("details")
                self.assertEqual(data, {"version": 1, "sha": sha, "pull": 42 if rows else None, "outcome": outcome})
                self.assertLessEqual(len(details), 100)
                self.assertTrue(all(0 < len(line) <= 1000 for line in details))
                if outcome == "regression":
                    self.assertIn("control moved", details[0])
                    self.assertIn("moved_function", "\n".join(details))

    def test_only_explicit_writer_allowances_from_comments_and_reviews(self):
        def response(path, *args):
            if path.startswith("collaborators/"):
                return json.dumps({"user": {"permissions": {"push": path == "collaborators/writer/permission"}}})
            self.assertIn(path, ("issues/1/comments", "pulls/1/reviews", "pulls/1/comments"))
            return json.dumps(
                [
                    [],
                    [
                        {"body": "kuic-accept: row +90", "user": {"login": "reader", "type": "User"}},
                        {
                            "body": "kuic-accept: row +80",
                            "user": {"login": "writer", "type": "User"},
                            "state": "DISMISSED",
                        },
                        {"body": "> kuic-accept: row +70", "user": {"login": "writer", "type": "User"}},
                        {"body": "kuic-accept: row +60", "user": {"login": "writer", "type": "Bot"}},
                        {"body": f"kuic-accept: {path} +5", "user": {"login": "writer", "type": "User"}},
                    ],
                ]
            )

        with mock.patch.object(landing, "api", side_effect=response):
            self.assertEqual(
                landing.allowances(1), {"issues/1/comments": 5, "pulls/1/reviews": 5, "pulls/1/comments": 5}
            )

    def test_untrusted_counts(self):
        row = {"name": "a`\nkuic-accept: a +9", "base": 1, "head": 2, "miss": True}
        good = {
            "head": "head",
            "base": "parent",
            "rows": [row],
            "functions": [["Instructions by function", [[1, "f\n\ng"]]]],
        }
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "count.json"
            self.assertIsNone(landing.load(path, "head", "parent"))
            path.write_text(json.dumps(good))
            _, lines = landing.judge(landing.load(path, "head", "parent"), {})
            self.assertTrue(all("\n" not in line for line in lines))
            self.assertIn("- `a kuic-accept: a +9` 1", lines[0])
            self.assertIsNone(landing.load(path, "other", "parent"))
            for bad in (
                "{",
                "[]",
                json.dumps(dict(good, rows=[{}])),
                json.dumps(dict(good, rows=[dict(row, base=float("inf"))])),
                json.dumps(dict(good, functions=[1])),
            ):
                path.write_text(bad)
                self.assertIsNone(landing.load(path, "head", "parent"), bad)

    def test_affected_landings(self):
        with tempfile.TemporaryDirectory() as directory:

            def git(*args):
                identity = ("-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false")
                return subprocess.check_output(["git", "-C", directory, *identity, *args], text=True).strip()

            def commit(file):
                path = Path(directory) / file
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(file)
                git("add", "-A")
                git("commit", "-q", "--no-verify", "-m", file)
                return git("rev-parse", "HEAD")

            git("init", "-q")
            before = commit("rs/kuic/src/old.rs")
            nested = commit("rs/kuic/src/connection/mod.rs")
            commit("rs/kuic-other/src/lib.rs")
            glob = commit("bench/kuic.py")
            commit("doc/bench/kuic.md")
            check_output = subprocess.check_output
            with mock.patch(
                "subprocess.check_output", side_effect=lambda args, **kw: check_output(args, cwd=directory, **kw)
            ):
                self.assertEqual(landing.affected(before, "HEAD").split(), [nested, glob])
                with self.assertRaises(subprocess.CalledProcessError):
                    landing.affected("0" * 40, "HEAD")

    def test_trigger_matches_affected_paths(self):
        workflow = (Path(__file__).parent.parent / ".github/workflows/kuic-landing.yml").read_text()
        trigger = workflow.split("    paths:\n", 1)[1].split("\n\n", 1)[0]
        self.assertEqual([line.strip().removeprefix("- ") for line in trigger.splitlines()], list(landing.PATHS))

    def test_judge_each_control_independently(self):
        first = {"name": "first", "base": 10, "head": 15, "miss": True}
        second = dict(first, name="second")
        ordinary = dict(first, name="ordinary_negotiated", miss=False)

        def result(rows, limits):
            return landing.judge({"rows": rows, "functions": []}, limits)[0]

        self.assertEqual(result([ordinary], {}), "passed")
        self.assertEqual(result([ordinary, first], {"first": 5}), "accepted")
        self.assertEqual(result([first], {"first": 4}), "regression")
        self.assertEqual(result([second, first], {"first": 5}), "regression")
        self.assertEqual(result([dict(first, head=9)], {"first": 5}), "regression")

    def test_count_to_comment(self):
        sides = kuic.Sides("parent", "parent", "head", False)
        counted = kuic.rows(report({SENT: (10, 15), RECEIVE: (1, 2), STREAMS: (5, 4)}), set())
        with (
            tempfile.TemporaryDirectory() as directory,
            mock.patch.object(kuic, "resolve", return_value=sides),
            mock.patch.object(kuic, "environment", return_value={}),
            mock.patch.object(kuic, "count", return_value=counted),
            mock.patch.object(kuic, "build", return_value={"sent_packets": "binary"}),
            mock.patch.object(kuic, "inspect", return_value=[(5, "moved_function")]),
            mock.patch.object(kuic, "bloat", return_value=[]),
            mock.patch.object(kuic, "host", return_value="test"),
            mock.patch("builtins.print"),
        ):
            path = Path(directory) / "count.json"
            self.assertEqual(kuic.main(["count", "--base", "parent", "--landing-report", str(path)]), 1)
            with (
                mock.patch("sys.argv", ["landing", "report", str(path)]),
                mock.patch("subprocess.check_output", return_value="head\nparent\nTitle (#42)\n"),
                mock.patch.dict("os.environ", GITHUB_STEP_SUMMARY=str(Path(directory) / "summary")),
                mock.patch.object(landing, "allowances", return_value={}),
                mock.patch.object(landing, "post") as post,
            ):
                self.assertTrue(landing.main())
                self.assertEqual(post.call_args.args[0], "issues/42/comments")
                body = post.call_args.args[-1]
                for entry in ("head regression", "moved_function", kuic.local(SENT), kuic.local(RECEIVE)):
                    self.assertIn(entry, body)
                self.assertNotIn(kuic.local(STREAMS), body)
                path.unlink()
                self.assertTrue(landing.main())
                self.assertIn("head failed", post.call_args.args[-1])


class Names(unittest.TestCase):
    def test_row_id_from_swole_name(self):
        self.assertEqual(kuic.row_id(STREAMS), "send_write_size[window_64k/bytes_64]")
        self.assertEqual(kuic.row_id(HANDSHAKE), "endpoint_handshake::plaintext")
        self.assertEqual(kuic.row_id(SENT), "typical_connection")

    def test_local_name_keeps_the_file(self):
        self.assertEqual(kuic.local(SCHEDULE), "streams.rs::schedule::pop[groups_1_queued_1]")
        self.assertEqual(kuic.local(SENT), "sent_packets.rs::typical_connection")

    def test_timing_rows_name_counted_targets(self):
        for name in kuic.TIMING_ROWS:
            self.assertIn(kuic.target(name), kuic.TARGETS)

    def test_target_from_swole_name(self):
        self.assertEqual(kuic.target(RECEIVE), "receive")


class FuzzFeature(unittest.TestCase):
    def test_each_tree_gets_its_own_spelling(self):
        for features, spelling in (('_fuzz = ["sim"]', "_fuzz"), ('fuzz = ["sim"]', "fuzz")):
            with tempfile.TemporaryDirectory() as directory:
                manifest = Path(directory) / "rs" / "kuic" / "Cargo.toml"
                manifest.parent.mkdir(parents=True)
                manifest.write_text(f'[package]\nname = "kuic"\n\n[features]\nsim = []\n{features}\n')
                self.assertEqual(kuic.fuzz_feature(Path(directory)), spelling)

    def test_this_tree_uses_the_private_spelling(self):
        self.assertEqual(kuic.fuzz_feature(Path(__file__).resolve().parent.parent), "_fuzz")


class Bounds(unittest.TestCase):
    def judge(self, rows, touched=frozenset()):
        return {kuic.row_id(r.name): r for r in kuic.rows(report(rows), set(touched))}

    def test_a_row_that_rose_is_reported_not_missed(self):
        result = self.judge({STREAMS: (1000, 1100), RECEIVE: (1000, 1000)})
        rose = result["send_write_size[window_64k/bytes_64]"]
        self.assertEqual(rose.bound, "reported")
        self.assertFalse(rose.miss)
        self.assertEqual(kuic.row_verdict(rose), "rose")
        self.assertEqual(kuic.row_verdict(result["receive_lease[read/streams_256/packets_16]"]), "ok")

    def test_a_faster_row_passes(self):
        row = self.judge({STREAMS: (1000, 500)})["send_write_size[window_64k/bytes_64]"]
        self.assertFalse(row.miss)
        self.assertEqual(kuic.row_verdict(row), "ok")

    def test_a_control_row_moves_only_with_its_code(self):
        untouched = self.judge({SENT: (1000, 1001), SCHEDULE: (1000, 1000)})
        self.assertTrue(untouched["typical_connection"].miss)
        self.assertEqual(kuic.row_verdict(untouched["typical_connection"]), "**miss**")
        self.assertFalse(untouched["schedule::pop[groups_1_queued_1]"].miss)
        touched = self.judge({SENT: (1000, 1005)}, {"sent_packets.rs::"})
        self.assertFalse(touched["typical_connection"].miss)
        self.assertEqual(touched["typical_connection"].bound, "reported")

    def test_rows_one_side_lacks_are_not_judged(self):
        result = self.judge({STREAMS: (None, 1000), RECEIVE: (1000, None)})
        self.assertEqual(result["send_write_size[window_64k/bytes_64]"].bound, "head only")
        self.assertEqual(result["receive_lease[read/streams_256/packets_16]"].bound, "removed")
        self.assertFalse(any(r.miss for r in result.values()))

    def test_no_rows_is_refused(self):
        with self.assertRaises(kuic.Refused):
            kuic.rows({"benchmarks": {}}, set())

    def test_touched_controls(self):
        self.assertEqual(kuic.touched_controls(["rs/kuic/src/connection/sent_packets.rs"]), {"sent_packets.rs::"})
        self.assertEqual(kuic.touched_controls(["rs/kuic/src/connection/slots.rs"]), {"sent_packets.rs::"})
        self.assertEqual(kuic.touched_controls(["rs/kuic/src/frame.rs"]), {"sent_packets.rs::"})
        self.assertEqual(kuic.touched_controls(["rs/kuic/benches/streams.rs"]), {"streams.rs::schedule::"})
        self.assertEqual(
            kuic.touched_controls(["rs/kuic/src/connection/sent_packets.rs", "rs/kuic/benches/streams.rs"]),
            {"sent_packets.rs::", "streams.rs::schedule::"},
        )
        self.assertEqual(kuic.touched_controls(["Cargo.lock"]), set(kuic.CONTROLS))
        self.assertEqual(kuic.touched_controls(["Cargo.toml"]), set(kuic.CONTROLS))
        for path in (
            ".cargo/config.toml",
            "flake.nix",
            "rs/kio/src/clock/instant.rs",
            "rs/kongest/src/rate.rs",
            "rs/moq-crypto/Cargo.toml",
            "rs/workspace-hack/Cargo.toml",
        ):
            self.assertEqual(kuic.touched_controls([path]), set(kuic.CONTROLS))
        self.assertEqual(kuic.touched_controls(["rs/kio-other/src/lib.rs"]), set())
        self.assertEqual(kuic.touched_controls(["rs/kuic/src/connection/mod.rs"]), set())

    def test_bench_only_commits(self):
        self.assertTrue(kuic.bench_only(["rs/kuic/benches/receive.rs", "rs/kuic/benches/common/mod.rs"]))
        self.assertFalse(kuic.bench_only(["rs/kuic/benches/receive.rs", "rs/kuic/src/lib.rs"]))
        self.assertFalse(kuic.bench_only([]))


NEGOTIATED4 = "rs/kuic/benches/endpoint.rs::endpoint_handshake::plaintext_negotiated4"
LEASE = "rs/kuic/benches/receive.rs::receive_lease_counted[read/streams_1/packets_2]"
LEASE_BACKUP = "rs/kuic/benches/receive.rs::receive_lease_counted_negotiated4_backup[read/streams_1/packets_2]"


class Negotiated(unittest.TestCase):
    def judge(self, rows):
        return {kuic.row_id(r.name): r for r in kuic.rows(report(rows), set())}

    def test_a_negotiated_row_that_rose_is_reported_against_its_base(self):
        # Far over the one-path row it once had to stay within, and still only reported
        result = self.judge({HANDSHAKE: (1000, 950), NEGOTIATED4: (1000, 2000), LEASE_BACKUP: (1000, 1200)})
        for name in map(kuic.row_id, (NEGOTIATED4, LEASE_BACKUP)):
            self.assertEqual(result[name].bound, "reported")
            self.assertFalse(result[name].miss)
            self.assertEqual(kuic.row_verdict(result[name]), "rose")

    def test_a_negotiated_row_without_a_one_path_row_counts(self):
        result = self.judge({NEGOTIATED4: (None, 1100)})
        self.assertEqual(result["endpoint_handshake::plaintext_negotiated4"].bound, "head only")
        self.assertIsNone(result["endpoint_handshake::plaintext_negotiated4"].paired)

    def test_a_cheaper_one_path_row_widens_the_ratio_without_a_miss(self):
        # moq-dev/moq#12293: the one-path row fell and the negotiated row held, so the ratio rose
        # past the old 8% budget, which read as a miss
        counted = kuic.rows(report({LEASE: (1000, 972), LEASE_BACKUP: (1050, 1050)}), set())
        self.assertEqual([r.moved for r in counted], [True, False])
        self.assertFalse(any(r.miss for r in counted))
        self.assertEqual(kuic.pct(kuic.change(counted[1].paired.head, counted[1].head)), "+8.02%")

    def test_one_path_names(self):
        self.assertEqual(kuic.one_path(NEGOTIATED4), HANDSHAKE)
        self.assertEqual(kuic.one_path(LEASE_BACKUP), LEASE)
        self.assertIsNone(kuic.one_path(HANDSHAKE))
        self.assertIsNone(kuic.one_path(LEASE))

    def test_the_ratio_table_is_information_only(self):
        counted = kuic.rows(report({HANDSHAKE: (1000, 1000), NEGOTIATED4: (1000, 2000)}), set())
        self.assertEqual(kuic.row_id(counted[1].name), "endpoint_handshake::plaintext_negotiated4")
        self.assertEqual(counted[1].paired, counted[0])
        sides = kuic.Sides(base="a" * 40, counted="a" * 40, head="b" * 40, dirty=False)
        with mock.patch.object(kuic, "host", return_value="host"):
            text = kuic.markdown(sides, counted, {}, None, [], [], "bench/kuic.py count")
        self.assertIn("| endpoint: endpoint_handshake::plaintext_negotiated4 | 1000 | 2000 | +100.00% |\n", text)
        self.assertNotIn("miss", text)


class Table(unittest.TestCase):
    def test_the_table_flags_a_row_that_rose(self):
        counted = kuic.rows(report({STREAMS: (1000, 1100)}), set())
        sides = kuic.Sides(base="a" * 40, counted="a" * 40, head="b" * 40, dirty=False)
        with mock.patch.object(kuic, "host", return_value="host"):
            text = kuic.markdown(sides, counted, {}, None, [], [], "bench/kuic.py count")
        self.assertIn(
            "| streams: send_write_size[window_64k/bytes_64] | 1000 | 1100 | +10.00% | reported | rose |", text
        )


class Environment(unittest.TestCase):
    def environment(self, paths):
        """`environment()` in an environment holding only `paths`, so nothing a developer exported (a
        wrapper, encoded flags) is refused first."""
        env = {"HOME": kuic.os.environ.get("HOME", "/")}
        if paths is not None:
            env["KUIC_BENCH_MAX_PATHS"] = paths
        with mock.patch.dict(kuic.os.environ, env, clear=True):
            return kuic.environment()

    def test_a_limit_on_both_ends_is_refused(self):
        with self.assertRaisesRegex(kuic.Refused, "negotiates multipath on every row"):
            self.environment("1")

    def test_a_limit_on_one_end_or_none_counts(self):
        for paths in ("server:1", "client:1", "server:255", None):
            self.assertEqual(self.environment(paths).get("KUIC_BENCH_MAX_PATHS"), paths)

    def test_a_count_the_benches_cannot_read_is_refused_before_building(self):
        for paths in ("server:0", "client:256", "server:x", "client:", "server:-1"):
            with self.assertRaisesRegex(kuic.Refused, "from 1 to 255", msg=paths):
                self.environment(paths)
        with self.assertRaisesRegex(kuic.Refused, "neither"):
            self.environment("peer:1")


class Hardware(unittest.TestCase):
    def test_perf_counts(self):
        text = "# started\n\n100,,instructions:u,10,100.00,,\n150,,cycles:u,10,100.00,,\n"
        self.assertEqual(
            kuic.parse_perf(text, ("instructions:u", "cycles:u")), {"instructions:u": 100.0, "cycles:u": 150.0}
        )

    def test_a_multiplexed_event_is_refused(self):
        with self.assertRaisesRegex(kuic.Refused, "multiplexed"):
            kuic.parse_perf("100,,instructions:u,10,83.33,,\n", ("instructions:u",))

    def test_an_uncounted_event_is_refused(self):
        with self.assertRaisesRegex(kuic.Refused, "could not count"):
            kuic.parse_perf("<not counted>,,ic_cache_fill_l2:u,0,0.00,,\n", ("ic_cache_fill_l2:u",))
        with self.assertRaisesRegex(kuic.Refused, "no count"):
            kuic.parse_perf("", ("cycles:u",))

    def test_a_figure_misses_only_outside_its_aa(self):
        inside = kuic.Figure("row", "cpi", base=[1.00, 1.04], head=[1.02, 1.03])
        self.assertAlmostEqual(inside.noise, 0.04)
        self.assertFalse(inside.miss)
        outside = kuic.Figure("row", "cpi", base=[1.00, 1.01], head=[1.10, 1.11])
        self.assertTrue(outside.miss)
        self.assertFalse(kuic.Figure("row", "reported", base=[1.0, 1.0], head=[2.0, 2.0], judged=False).miss)

    def test_cpu_lists(self):
        self.assertEqual(kuic.cpus("0-3,8,10-11\n"), {0, 1, 2, 3, 8, 10, 11})
        self.assertEqual(kuic.cpus("\n"), set())

    def test_relay_cases(self):
        metric = lambda low, high, status: {  # noqa: E731
            "metrics": {"cpu_us_per_frame": {"delta_pct": (low + high) / 2, "range_pct": [low, high], "status": status}}
        }
        output = "\n".join(
            [
                "Relay workloads: paired base/current",
                "chat-quic: " + json.dumps(metric(1.0, 3.0, "consistent sign")),
                "fanout-quic: " + json.dumps(metric(-1.0, 2.0, "sign varies across pairs")),
            ]
        )
        cases = kuic.relay_cases(output)
        self.assertEqual(cases, {"chat-quic": (2.0, 1.0, 3.0, True), "fanout-quic": (0.5, -1.0, 2.0, False)})
        with self.assertRaises(kuic.Refused):
            kuic.relay_cases("nothing\n")
        unavailable = {"metrics": {"cpu_us_per_frame": {"delta_pct": None, "status": "unavailable: no host samples"}}}
        with self.assertRaisesRegex(kuic.Refused, "unavailable"):
            kuic.relay_cases("chat-quic: " + json.dumps(unavailable))

    def test_timed_rows_accept_v4_windows_and_unresolved(self):
        def benchmark(verdict, reason=None):
            side = {"time": {"value": 100.0, "unit": "ns"}}
            change = {"value": 1.0, "lower": 0.99, "upper": 1.01, "verdict": verdict}
            if reason:
                change["reason"] = reason
            return {
                "base": side,
                "head": side,
                "change": change,
                "windows": {"base": {"window": "call"}, "head": {"window": "call"}},
            }

        verdicts = ["slower", "unresolved", "unresolved", "faster", "unchanged"]
        reasons = [None, "mixed_window", "short_per_call_window", None, None]
        report = {
            "schema_version": 4,
            "clock_resolution_ns": 100,
            "benchmarks": {name: benchmark(v, r) for name, v, r in zip(kuic.TIMING_ROWS, verdicts, reasons)},
        }
        timed = kuic.timed(report)
        self.assertEqual([t.miss for t in timed], [v == "slower" for v in verdicts])
        self.assertEqual(timed[1].reason, "mixed_window")
        self.assertEqual(timed[1].windows, {"base": {"window": "call"}, "head": {"window": "call"}})
        with mock.patch.object(kuic, "host", return_value="host"):
            text = kuic.markdown(
                kuic.Sides(base="a" * 40, counted="a" * 40, head="b" * 40, dirty=False),
                [],
                {},
                {"cpu": 0, "copies": 2, "repetitions": 3, "figures": [], "timed": timed},
                [],
                [],
                "test",
            )
        self.assertIn("unresolved (mixed_window) [base: call, head: call]", text)

    def test_timed_refuses_unknown_verdict(self):
        def benchmark(verdict):
            side = {"time": {"value": 100.0, "unit": "ns"}}
            change = {"value": 1.0, "lower": 0.99, "upper": 1.01, "verdict": verdict}
            return {"base": side, "head": side, "change": change}

        report = {"benchmarks": {name: benchmark("mystery") for name in kuic.TIMING_ROWS}}
        with self.assertRaisesRegex(kuic.Refused, "unknown verdict"):
            kuic.timed(report)

    def test_timed_rows_miss_only_when_swole_finds_them_slower(self):
        side = {"time": {"value": 100.0, "unit": "ns"}}

        def benchmark(verdict):
            return {
                "base": side,
                "head": side,
                "change": {"value": 1.0, "lower": 0.99, "upper": 1.01, "verdict": verdict},
            }

        verdicts = ["slower"] + ["unchanged"] * (len(kuic.TIMING_ROWS) - 1)
        report = {"benchmarks": {name: benchmark(v) for name, v in zip(kuic.TIMING_ROWS, verdicts)}}
        self.assertEqual([t.miss for t in kuic.timed(report)], [v == "slower" for v in verdicts])
        del report["benchmarks"][kuic.TIMING_ROWS[0]]["change"]["verdict"]
        with self.assertRaisesRegex(kuic.Refused, "no change with a verdict"):
            kuic.timed(report)

    def test_a_relay_case_misses_only_past_its_aa(self):
        rounds = {"chat-quic": (2.0, 1.0, 3.0, True), "fanout-quic": (6.0, 5.0, 7.0, True)}
        aa = {"chat-quic": (0.0, -2.5, 1.0, False), "fanout-quic": (0.0, -1.0, 2.0, False)}
        judged = {c[0]: (c[4], c[5]) for c in kuic.judge_relay(rounds, aa)}
        self.assertEqual(judged, {"chat-quic": (2.5, False), "fanout-quic": (2.0, True)})
        with self.assertRaisesRegex(kuic.Refused, "A/A has no"):
            kuic.judge_relay(rounds, {"chat-quic": aa["chat-quic"]})


class Attribution(unittest.TestCase):
    TABLE = """\
rs/kuic/benches/streams.rs::row: 1 → 2 (+100.0%) cycles, simulated by one run under SwoleSim

Hottest functions by self cost, and their code size in the benchmark's executable:

| function | cycles | instructions | code bytes |
|---|---:|---:|---:|
| <kuic::Stream>::poll_write::<&[u8]> | 9,000 → 9,900 (+10.0%) | 1,234,567 → 1,234,600 (+0.0%) | 656 → 656 (+0.0%) |
| kuic::held | 5 → 5 (+0.0%) | 5 → 5 (+0.0%) | n/a |
| kuic::a \\| b | 0 → 7 | 0 → 7 | n/a → 12 |
| kuic::added | 80 (head, new) | 48,048 (head, new) | 90 (head, new) |
| kuic::removed (base copy 2) | 70 (base, unpaired) | 442 (base, unpaired) | n/a |

Whole executable `.text`: 383,521 → 383,521 (+0.0%) bytes.
"""

    def test_inspected_functions(self):
        self.assertEqual(
            kuic.functions(self.TABLE),
            [
                (33, "<kuic::Stream>::poll_write::<&[u8]>"),
                (0, "kuic::held"),
                (7, "kuic::a \\| b"),
                (48048, "kuic::added"),
                (-442, "kuic::removed (base copy 2)"),
            ],
        )

    def test_only_moved_functions_largest_first(self):
        result = mock.Mock(stdout=self.TABLE)
        with mock.patch.object(kuic, "run", return_value=result), mock.patch.object(kuic, "log"):
            self.assertEqual([d for d, _ in kuic.inspect(STREAMS, "base", {})], [48048, -442, 33, 7])

    def test_unreadable_output_is_refused(self):
        for text in ("", self.TABLE.replace("48,048 (head, new)", "unknown")):
            with self.assertRaises(kuic.Refused):
                kuic.functions(text)


if __name__ == "__main__":
    unittest.main()
