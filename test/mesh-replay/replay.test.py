#!/usr/bin/env python3
"""Tests for the mesh replay's parsing and accounting, which need no relay."""

import importlib.util
import json
import sys
import tempfile
import threading
import unittest
import unittest.mock
from pathlib import Path
from types import SimpleNamespace

import tomllib

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("replay", HERE / "replay.py")
assert spec and spec.loader
replay = importlib.util.module_from_spec(spec)
sys.modules["replay"] = replay
spec.loader.exec_module(replay)

# Removed when the tests exit, pass or fail.
SCRATCH = tempfile.TemporaryDirectory()


def mesh_file(body: str) -> Path:
    f = tempfile.NamedTemporaryFile("w", suffix=".toml", dir=SCRATCH.name, delete=False)
    f.write(body)
    f.close()
    return Path(f.name)


RING = """
relays = ["a", "b", "c", "d"]
[[links]]
dial = "a"
accept = "b"
[[links]]
dial = "b"
accept = "c"
[[links]]
dial = "c"
accept = "d"
[[links]]
dial = "d"
accept = "a"
cost = 2
"""


class MeshTest(unittest.TestCase):
    def test_nightly_mesh_crosses_three_links(self):
        mesh = replay.load_mesh(HERE / "ring6.toml")
        self.assertEqual(mesh.diameter(), 3)
        script = replay.load_script(HERE / "script.toml", mesh)
        self.assertEqual(script.start, "old")
        # Every relay both dials and accepts, so a roll reaches both kinds of link.
        for relay in mesh.relays:
            self.assertTrue(any(link.dial == relay for link in mesh.links), relay)
            self.assertTrue(any(link.accept == relay for link in mesh.links), relay)

    def test_nightly_sweep_meshes(self):
        self.assertEqual(replay.load_mesh(HERE / "ring4.toml").diameter(), 2)

    def test_reopen_runs_the_faults_without_a_roll(self):
        mesh = replay.load_mesh(HERE / "ring4.toml")
        script = replay.load_script(HERE / "reopen.toml", mesh)
        self.assertEqual(script.start, "new")
        self.assertEqual([event["kind"] for event in script.events], ["reopen-link", "reopen-relay", "kill"])
        self.assertEqual(script.known, [])

    def test_half_roll_stops_mid_roll(self):
        mesh = replay.load_mesh(HERE / "ring6.toml")
        script = replay.load_script(HERE / "half-roll.toml", mesh)
        self.assertEqual([event["relays"] for event in script.events], [["a", "b"]])
        self.assertEqual(script.known, [])

    def test_ring(self):
        mesh = replay.load_mesh(mesh_file(RING))
        self.assertEqual(mesh.diameter(), 2)
        self.assertEqual(sorted(mesh.neighbours("a")), ["b", "d"])
        self.assertEqual(mesh.links[3].cost, 2)
        self.assertEqual(replay.ports_needed(mesh), 2 * 4 + 4 + 1)

    def test_refuses(self):
        for body, error in [
            ('relays = ["a"]', "at least two"),
            ('relays = ["a", "A"]', "lowercase"),
            ('relays = ["a", "b-c"]', "dial-accept"),
            ('relays = ["a", "b"]\n[[links]]\ndial = "a"\naccept = "c"', "two listed relays"),
            ('relays = ["a", "b"]\n[[links]]\ndial = "a"\naccept = "b"\n[[links]]\ndial = "b"\naccept = "a"', "twice"),
            ('relays = ["a", "b", "c"]\n[[links]]\ndial = "a"\naccept = "b"', "not connected"),
            ('relays = ["a", "b"]\n[[links]]\ndial = "a"\naccept = "b"\ncost = 0', "at least 1"),
            ('relays = ["a", "b"]\nlinks = []\nextra = 1', "unknown keys"),
            (
                'relays = ["a", "b"]\n[[links]]\ndial = "a"\naccept = "b"\ncost = 2\ncost_build = "mid"',
                "`old` or `new`",
            ),
            ('relays = ["a", "b"]\n[[links]]\ndial = "a"\naccept = "b"\ncost_build = "new"', "no cost"),
            (
                'relays = ["a", "b"]\n[[links]]\ndial = "a"\naccept = "b"\ncost = 2\ncost_build = "new"\nbuild = "old"',
                "does not dial it",
            ),
            ('relays = ["a", "b"]\n[[links]]\ndial = "a"\naccept = "b"\nbuild = "mid"', "`old` or `new`"),
            ('relays = ["a", "b"]\n[[links]]\ndial = "a"\naccept = "b"\nbuild = "old"\nupstream = true', "upstream"),
            (
                'relays = ["a", "b", "c"]\n[[links]]\ndial = "a"\naccept = "b"\n'
                '[[links]]\ndial = "b"\naccept = "c"\nbuild = "old"',
                "not connected on the new build",
            ),
        ]:
            with self.subTest(body=body), self.assertRaisesRegex(ValueError, error):
                replay.load_mesh(mesh_file(body))

    def test_a_roll_can_change_the_graph(self):
        # The old build dials the a-c shortcut, the new one does not.
        body = (
            'relays = ["a", "b", "c"]\n[[links]]\ndial = "a"\naccept = "c"\nbuild = "old"\n'
            '[[links]]\ndial = "a"\naccept = "b"\n[[links]]\ndial = "b"\naccept = "c"\n'
        )
        mesh = replay.load_mesh(mesh_file(body))
        self.assertEqual(mesh.builds(), ["old", "new"])
        self.assertEqual((mesh.diameter("old"), mesh.diameter("new")), (1, 2))
        self.assertEqual(sorted(mesh.neighbours("a")), ["b", "c"])
        self.assertEqual(mesh.neighbours("a", "new"), ["b"])
        self.assertEqual(replay.load_mesh(HERE / "ring4.toml").builds(), [None])
        # A link fault names a link every build dials unless the script names one.
        script = replay.load_script(mesh_file('[[events]]\nkind = "reopen-link"\nrelay = "a"\n'), mesh)
        self.assertEqual(script.events[0]["link"], "a-b")
        only = replay.load_mesh(mesh_file(body.replace('accept = "b"\n', 'accept = "b"\nbuild = "new"\n', 1)))
        with self.assertRaisesRegex(ValueError, "name the `link`"):
            replay.load_script(mesh_file('[[events]]\nkind = "reopen-link"\nrelay = "a"\n'), only)
        # A named link fault needs its dialer's build at that point to dial it.
        reopen = '[[events]]\nkind = "reopen-link"\nrelay = "a"\nlink = "a-c"\n'
        self.assertEqual(replay.load_script(mesh_file('start = "old"\n' + reopen), mesh).events[0]["link"], "a-c")
        with self.assertRaisesRegex(ValueError, "a does not dial on its build then"):
            replay.load_script(mesh_file(reopen), mesh)
        # Each build's graph is whole, but rolling a before c leaves a alone mid-roll.
        split = replay.load_mesh(
            mesh_file(
                'relays = ["a", "b", "c"]\n[[links]]\ndial = "a"\naccept = "b"\nbuild = "old"\n'
                '[[links]]\ndial = "c"\naccept = "a"\nbuild = "new"\n[[links]]\ndial = "b"\naccept = "c"\n'
            )
        )
        roll = 'start = "old"\n[[events]]\nkind = "roll"\nto = "new"\nrelays = [{}]\n'
        replay.load_script(mesh_file(roll.format('"c", "a", "b"')), split)
        with self.assertRaisesRegex(ValueError, r"once a rolls to new, \['b', 'c'\] are cut off"):
            replay.load_script(mesh_file(roll.format('"a", "c", "b"')), split)

    def test_script_defaults_to_the_busiest_relay(self):
        mesh = replay.load_mesh(mesh_file(RING + '[[links]]\ndial = "a"\naccept = "c"\n'))
        script = replay.load_script(mesh_file('[[events]]\nkind = "kill"\n[[events]]\nkind = "reopen-link"\n'), mesh)
        self.assertEqual(script.events[0]["relay"], "a")
        self.assertEqual(script.events[1]["link"], "a-b")
        with self.assertRaisesRegex(ValueError, "not in the mesh"):
            replay.load_script(mesh_file('[[events]]\nkind = "kill"\nrelay = "z"\n'), mesh)
        with self.assertRaisesRegex(ValueError, "duration"):
            replay.load_script(mesh_file('down = "soon"\n'), mesh)
        with self.assertRaisesRegex(ValueError, "`times` is at least 1"):
            replay.load_script(mesh_file('[[events]]\nkind = "roll"\nto = "old"\ntimes = 0\n'), mesh)


METRICS = """# HELP moq_relay_route_changes_total route changes
moq_relay_route_changes_total{tier=""} 3
moq_relay_route_changes_total{tier="edge"} 2
moq_relay_route_withdrawals_total{tier="",direction="sent",kind="dead"} 1
moq_relay_control_tx_messages_total{tier="",class="announce"} 10
moq_relay_control_tx_messages_total{tier="",class="subscribe"} 7
moq_relay_bytes_total{tier="",role="publisher"} 99
"""


class MetricsTest(unittest.TestCase):
    def test_sums_over_tiers_keeping_the_labels_that_matter(self):
        counts = replay.parse_metrics(METRICS)
        self.assertEqual(replay.pick(counts, "moq_relay_route_changes_total"), 5)
        self.assertEqual(replay.pick(counts, "moq_relay_route_withdrawals_total", direction="sent", kind="dead"), 1)
        self.assertEqual(replay.pick(counts, "moq_relay_control_tx_messages_total", **{"class": "announce"}), 10)
        self.assertNotIn("moq_relay_bytes_total", "".join(counts))

    def test_a_restart_counts_from_zero(self):
        totals = replay.Totals()
        totals.observe({"moq_relay_route_changes_total": 5.0}, now=1.0)
        totals.observe({"moq_relay_route_changes_total": 7.0}, now=2.0)
        # The process restarted: its counter fell, so everything it shows is new.
        totals.observe({"moq_relay_route_changes_total": 3.0}, now=3.0)
        self.assertEqual(totals.total["moq_relay_route_changes_total"], 10.0)
        self.assertEqual(totals.changed, 3.0)

    def test_only_route_and_announce_messages_break_the_quiet(self):
        totals = replay.Totals()
        totals.observe({"moq_relay_control_tx_messages_total|class=subscribe": 4.0}, now=1.0)
        self.assertEqual(totals.changed, 0.0)
        totals.observe({"moq_relay_control_tx_messages_total|class=announce": 1.0}, now=2.0)
        self.assertEqual(totals.changed, 2.0)
        # A release counts announce bytes but no messages.
        totals.observe({"moq_relay_control_tx_bytes_total|class=announce": 9.0}, now=3.0)
        self.assertEqual(totals.changed, 3.0)


class ShaperBytesTest(unittest.TestCase):
    def test_reads_both_ways_of_the_newest_counter_line(self):
        log = mesh_file("")
        self.assertEqual(replay.shaper_bytes(log), 0)
        line = '{"profile":"a-b","seed":1,"up":{"bytes":%d},"down":{"bytes":%d}}\n'
        log.write_text("==== start moq-shaper\nshaper: 127.0.0.1:1 -> 127.0.0.1:2\n" + line % (5, 7) + line % (50, 70))
        self.assertEqual(replay.shaper_bytes(log), 120)
        # A long log is read from its tail, whose first line the window may cut in two.
        log.write_text(line % (1, 1) * 1000 + line % (100, 1))
        self.assertEqual(replay.shaper_bytes(log), 101)


class ReaderTest(unittest.TestCase):
    def log(self, lines):
        reader = replay.ReaderLog(Path("/nonexistent"))
        for line in lines:
            reader.apply(line)
        return reader

    def test_interruption_counts_gaps_and_a_pause_still_going(self):
        reader = self.log(
            [
                {"ms": 1000, "event": "online", "path": "replay/a/0"},
                {"ms": 5000, "event": "gap", "path": "replay/a/0", "from": 2000, "missed": 3},
                {
                    "ms": 6000,
                    "event": "status",
                    "paths": {"replay/a/0": {"online": True, "groups": 9, "last": 6000, "last_produced": 5990}},
                },
            ]
        )
        path = reader.paths["replay/a/0"]
        self.assertEqual(replay.interruption(path, 1.0, 6.2, 0.5), (3.0, 3))
        # Outside the window, the gap does not count, but a pause running to its end does.
        self.assertEqual(replay.interruption(path, 5.5, 9.0, 0.5), (3.0, 0))
        never = replay.Follow()
        self.assertEqual(replay.interruption(never, 1.0, 4.0, 0.5), (3.0, 0))

    def test_a_withdrawal_stepping_through_end_start_end(self):
        reader = self.log(
            [
                {"ms": 1000, "event": "online", "path": "p"},
                {"ms": 2000, "event": "offline", "path": "p"},
                {"ms": 2100, "event": "online", "path": "p"},
                {"ms": 2200, "event": "offline", "path": "p"},
            ]
        )
        path = reader.paths["p"]
        self.assertTrue(replay.withdrawn_twice(path, 1.5, 3.0))
        # Ending once, or coming back for good, is not.
        self.assertFalse(replay.withdrawn_twice(path, 2.15, 3.0))
        self.assertFalse(replay.withdrawn_twice(path, 0.0, 2.15))

    def test_a_follow_holding_an_ended_track_is_stuck_until_it_changes(self):
        reader = self.log(
            [
                {"ms": 1000, "event": "online", "path": "p"},
                {"ms": 2000, "event": "ended", "path": "p", "error": "no error"},
            ]
        )
        self.assertEqual(reader.paths["p"].ended, "no error")
        reader.apply({"ms": 3000, "event": "offline", "path": "p"})
        self.assertIsNone(reader.paths["p"].ended)


class ReaderReportTest(unittest.TestCase):
    def test_a_status_line_a_second_old_is_no_pause(self):
        readout = replay.ReaderLog(Path("/nonexistent"))
        readout.apply(
            {
                "ms": 6000,
                "event": "status",
                "paths": {"replay/b/0": {"online": True, "groups": 50, "last": 5950, "last_produced": 5940}},
            }
        )
        relay = SimpleNamespace(name="a", readout=readout)
        run = SimpleNamespace(relays={"a": relay, "b": SimpleNamespace(readout=replay.ReaderLog(Path("/nonexistent")))})
        # The window ends almost a second after the reader last reported, as every window may.
        report = replay.Run.reader_report(run, 1.0, 6.9, {"c"})
        self.assertEqual(report["all"]["interrupted"], 0)
        # A gap that ended after that status line still counts in full.
        readout.apply({"ms": 6800, "event": "gap", "path": "replay/b/0", "from": 6100, "missed": 6})
        report = replay.Run.reader_report(run, 1.0, 6.9, {"c"})
        self.assertEqual((report["all"]["interrupted"], report["all"]["missed"]), (1, 6))


class KnownTest(unittest.TestCase):
    def test_a_known_flaw_never_excuses_the_start(self):
        run = SimpleNamespace(
            script=SimpleNamespace(known=[{"check": "unfed", "kind": "starved", "quest": "/q.md"}]),
            violations=[],
        )
        for name in ("start", "kill"):
            replay.Run.violation(run, {"name": name, "kind": name}, "unfed", [{"reader": "a"}], "starved")
        self.assertNotIn("known", run.violations[0])
        self.assertEqual(run.violations[1]["known"], "/q.md")

    def test_a_strand_keeps_the_event_it_began_in(self):
        follow = replay.Follow(last=5.0)
        run = SimpleNamespace(
            script=SimpleNamespace(known=[{"check": "unfed", "event": "kill", "quest": "/q.md"}]),
            relays={
                "a": SimpleNamespace(
                    name="a",
                    readout=SimpleNamespace(paths={"replay/b/0": follow}),
                    publisher=SimpleNamespace(alive=True),
                    # Not alive, so the check asks it nothing over HTTP.
                    proc=SimpleNamespace(alive=False),
                )
            },
            procs=lambda: [],
            violations=[],
            strands={},
        )
        run.violation = lambda *args: replay.Run.violation(run, *args)

        def check(kind, observed=None):
            report = {"name": kind, "kind": kind}
            last = follow.last if observed is None else observed
            replay.Run.check(run, report, [{"reader": "a", "path": "replay/b/0", "kind": "starved", "last": last}], [])
            return report["violations"][0]

        self.assertEqual(check("kill")["known"], "/q.md")
        # Unread since the kill, so the next event carries the kill's strand and its known entry.
        carried = check("end-source")
        self.assertEqual((carried["began"], carried["known"]), ("kill", "/q.md"))
        # Its source stopped, so it is not unfed; unread still, it carries on once the source is back.
        replay.Run.check(run, {"name": "end", "kind": "end-source"}, [], [])
        self.assertEqual(check("end-source")["began"], "kill")
        # Read once since: a new strand, which no entry excuses.
        follow.last = 9.0
        fresh = check("roll")
        self.assertNotIn("began", fresh)
        self.assertNotIn("known", fresh)
        # The run counts each strand once, in the event it began: the kill's and the roll's.
        self.assertEqual([v["event"] for v in run.violations], ["kill", "roll"])

    def test_a_strand_begins_from_the_read_it_was_observed_with(self):
        follow = replay.Follow(last=5.0)
        run = SimpleNamespace(
            script=SimpleNamespace(known=[{"check": "unfed", "event": "kill", "quest": "/q.md"}]),
            relays={
                "a": SimpleNamespace(
                    name="a",
                    readout=SimpleNamespace(paths={"replay/b/0": follow}),
                    publisher=SimpleNamespace(alive=True),
                    proc=SimpleNamespace(alive=False),
                )
            },
            procs=lambda: [],
            violations=[],
            strands={},
        )
        run.violation = lambda *args: replay.Run.violation(run, *args)

        def check(kind, last):
            report = {"name": kind, "kind": kind}
            item = {"reader": "a", "path": "replay/b/0", "kind": "starved", "last": last}
            replay.Run.check(run, report, [item], [])
            return report["violations"][0]

        # Unfed as of 5.0, though the readout refreshed after settling shows a recovery read at 9.0.
        follow.last = 9.0
        self.assertEqual(check("kill", 5.0)["known"], "/q.md")
        # Stalled again after that read: a new strand, which the kill's entry does not excuse.
        fresh = check("roll", 9.0)
        self.assertNotIn("began", fresh)
        self.assertNotIn("known", fresh)

    def test_known_build_excuses_only_readers_on_that_relay_build(self):
        follow_old = replay.Follow(last=5.0)
        follow_new = replay.Follow(last=5.0)
        run = SimpleNamespace(
            script=SimpleNamespace(
                known=[{"check": "unfed", "kind": "stuck", "event": "roll", "build": "old", "quest": "/q.md"}]
            ),
            relays={
                "old_r": SimpleNamespace(
                    name="old_r",
                    build=SimpleNamespace(name="old"),
                    readout=SimpleNamespace(paths={"replay/b/0": follow_old}),
                    publisher=SimpleNamespace(alive=True),
                    proc=SimpleNamespace(alive=False),
                ),
                "new_r": SimpleNamespace(
                    name="new_r",
                    build=SimpleNamespace(name="new"),
                    readout=SimpleNamespace(paths={"replay/b/0": follow_new}),
                    publisher=SimpleNamespace(alive=True),
                    proc=SimpleNamespace(alive=False),
                ),
            },
            procs=lambda: [],
            violations=[],
            strands={},
        )
        run.violation = lambda *args: replay.Run.violation(run, *args)
        report = {"name": "roll to new", "kind": "roll"}
        replay.Run.check(
            run,
            report,
            [
                {"reader": "old_r", "path": "replay/b/0", "kind": "stuck", "last": 5.0, "build": "old"},
                {"reader": "new_r", "path": "replay/b/0", "kind": "stuck", "last": 5.0, "build": "new"},
            ],
            [],
        )
        by_reader = {v["items"][0]["reader"]: v for v in report["violations"]}
        self.assertEqual(by_reader["old_r"]["known"], "/q.md")
        self.assertNotIn("known", by_reader["new_r"])

        # Carrying the same strand into another event with the same report name keeps its original build.
        repeat = {"name": "roll to new", "kind": "roll"}
        replay.Run.check(
            run,
            repeat,
            [{"reader": "old_r", "path": "replay/b/0", "kind": "stuck", "last": 5.0, "build": "new"}],
            [],
        )
        self.assertEqual(repeat["violations"][0]["known"], "/q.md")

    def test_known_unrouted_is_scoped_to_the_reader_build(self):
        script = mesh_file('[[known]]\ncheck = "unrouted"\nbuild = "old"\nquest = "/q.md"\n')
        run = SimpleNamespace(
            script=replay.load_script(script, replay.load_mesh(mesh_file(RING))),
            relays={},
            strands={},
            violations=[],
            procs=lambda: [],
        )
        run.violation = lambda *args: replay.Run.violation(run, *args)
        report = {"name": "roll b", "kind": "roll"}
        routes = [{"reader": build, "path": "replay/b/0", "build": build} for build in ("old", "new")]
        replay.Run.check(run, report, [], routes)
        self.assertEqual([v.get("known") for v in report["violations"]], ["/q.md", None])

    def test_known_build_rejected_for_shown(self):
        mesh = replay.load_mesh(mesh_file(RING))
        script = mesh_file('start = "old"\n[[known]]\ncheck = "shown"\nbuild = "old"\nquest = "/q.md"\n')
        with self.assertRaisesRegex(ValueError, "unfed"):
            replay.load_script(script, mesh)


class HungryTest(unittest.TestCase):
    """Who `hungry` counts unfed: a's reader follows b's one broadcast, and a publishes none."""

    def run_of(self, shows):
        run = SimpleNamespace(
            script=SimpleNamespace(stall=3.0, known=[]),
            broadcasts=1,
            follow=0,
            procs=lambda: [],
            violations=[],
            strands={},
        )
        run.mesh = replay.Mesh("pair", ["a", "b"], [replay.Link("a", "b", None, False, {})])
        run.relays = {}
        for name in "ab":
            relay = replay.Relay.__new__(replay.Relay)
            relay.run, relay.name = run, name
            relay.build = replay.Build("new", "relay", [])
            relay.proc = SimpleNamespace(alive=True)
            relay.publisher = SimpleNamespace(alive=True)
            relay.readout = replay.ReaderLog(Path("/nonexistent"))
            relay.announced = lambda: shows
            run.relays[name] = relay
        # a publishes nothing, so b's reader owes no read.
        run.relays["a"].paths = lambda: []
        run.readers = lambda: replay.Run.readers(run)
        run.violation = lambda *args: replay.Run.violation(run, *args)
        return run

    def status(self, run, ms, online, last, produced=None):
        paths = {
            "replay/b/0": {
                "online": online,
                "groups": 1,
                "last": last,
                "last_produced": last if produced is None else produced,
            }
        }
        run.relays["a"].readout.apply({"ms": ms, "event": "status", "paths": paths})

    def event(self, run, name, restored, now):
        unfed, unrouted = replay.Run.hungry(run, now, restored)
        report = {"name": name, "kind": name}
        replay.Run.check(run, report, unfed, unrouted)
        return unfed, unrouted, report.get("violations", [])

    def test_an_online_follow_stalled_across_events_fails_where_it_began(self):
        # Its relay stopped showing the broadcast, or stopped answering, yet the follow still holds
        # it online and reads nothing: a stall no later event clears.
        for shows in (set(), None):
            with self.subTest(shows=shows):
                run = self.run_of(shows)
                self.status(run, 120_000, True, 100_000)
                unfed, unrouted, violations = self.event(run, "kill", 110.0, 120.0)
                self.assertEqual(violations[-1]["kind"], "starved")
                self.assertEqual(unfed[0]["since_s"], 20.0)
                self.assertEqual(len(unrouted), 1)
                # Unread through the next event: carried, measured from its last read, counted once.
                self.status(run, 160_000, True, 100_000)
                unfed, _, violations = self.event(run, "reopen-link", 150.0, 160.0)
                self.assertEqual((violations[-1]["began"], unfed[0]["since_s"]), ("kill", 60.0))
                self.assertEqual([v["event"] for v in run.violations if v["check"] == "unfed"], ["kill"])
                # Reading again with a route, it is fed.
                run.relays["a"].announced = lambda: {"replay/b/0"}
                self.status(run, 171_000, True, 170_500)
                self.assertEqual(self.event(run, "roll", 165.0, 171.0)[2], [])

    def test_withdrawn_route_and_offline_reader_fail_every_restoration(self):
        for kind in {*replay.KINDS, "start", "restart-source"}:
            with self.subTest(kind=kind):
                run = self.run_of(set())
                self.status(run, 120_000, False, 100_000)
                _, _, violations = self.event(run, kind, 110.0, 120.0)
                self.assertEqual({v["check"] for v in violations}, {"unrouted", "unfed"})
                self.assertFalse(any("known" in v for v in violations))

    def test_missing_unfollowed_route_delays_settlement(self):
        run = self.run_of({"replay/b/0"})
        run.broadcasts, run.follow = 2, 1
        self.status(run, 120_000, True, 119_000)
        run.script.quiet, run.script.settle = 1.0, 10.0
        run.versions = lambda: {}
        run.changed = lambda: 110.0
        run.hungry = lambda now, restored: replay.Run.hungry(run, now, restored)
        with unittest.mock.patch.object(replay.time, "time", return_value=120.0):
            _, fed, unfed, unrouted = replay.Run.settle(run, 110.0)
        self.assertIsNone(fed)
        self.assertEqual(unfed, [])
        self.assertEqual([item["path"] for item in unrouted], ["replay/b/1"])

    def test_cached_arrival_cannot_feed_a_restored_reader(self):
        run = self.run_of({"replay/b/0"})
        self.status(run, 120_000, True, 119_000, 109_999)
        self.assertEqual(self.event(run, "roll", 110.0, 120.0)[2][0]["check"], "unfed")
        self.status(run, 121_000, True, 120_000, 110_000)
        self.assertEqual(self.event(run, "roll", 110.0, 121.0)[2], [])

    def test_a_reader_nothing_owes_a_read_is_not_unfed(self):
        # Online, but its relay or its source is down, or its source stopped publishing.
        for down in ("a.proc", "b.proc", "b.publisher"):
            with self.subTest(down=down):
                run = self.run_of({"replay/b/0"})
                self.status(run, 120_000, True, 100_000)
                relay, proc = down.split(".")
                setattr(run.relays[relay], proc, SimpleNamespace(alive=False))
                self.assertEqual(replay.Run.hungry(run, 120.0, 110.0), ([], []))
        # Shown, online, and read within `stall` since the fault ended.
        run = self.run_of({"replay/b/0"})
        self.status(run, 120_000, True, 118_000)
        self.assertEqual(replay.Run.hungry(run, 120.0, 110.0), ([], []))


class ProcTest(unittest.TestCase):
    def test_only_an_exit_the_run_did_not_ask_for_is_a_death(self):
        log = Path(tempfile.mkdtemp(dir=SCRATCH.name)) / "proc.log"
        proc = replay.Proc("sleeper", log)
        self.assertFalse(proc.died)
        proc.start(["sleep", "30"])
        self.assertFalse(proc.died)
        proc.end(replay.signal.SIGKILL)
        proc.wait(5)
        self.assertFalse(proc.died)
        proc.start(["true"])
        proc.wait(5)
        self.assertTrue(proc.died)


class BuildTest(unittest.TestCase):
    def fake_run(self, dial, accept):
        from types import SimpleNamespace

        link = replay.Link("a", "b", None, True, {})
        run = SimpleNamespace(
            relays={"a": SimpleNamespace(build=dial), "b": SimpleNamespace(build=accept), "c": SimpleNamespace()},
            mesh=replay.Mesh("test", list("abc"), [link]),
            dynamic=False,
            shaper_port={link.name: 1},
            auth_port=4,
            log="info",
        )
        return run, link

    def test_a_link_reads_the_version_its_acceptor_negotiated_on_the_newest_open_session(self):
        log = Path(SCRATCH.name) / "relay-b.log"
        log.write_text("")
        negotiated = replay.Negotiated(log)
        new, old = replay.Build("new", "relay", []), replay.Build("old", "relay", [])

        def line(session, version):
            # As a relay writes it, colours included.
            dim, end = "\x1b[2m", "\x1b[0m"
            return (
                f"{dim}2026-11-21T02:34:59Z{end} \x1b[32m INFO{end} \x1b[1mconn{end}\x1b[1m{{{end}"
                f'\x1b[3msession{end}{dim}={end}"{session}"\x1b[1m}}{end}{dim}:{end} '
                f"{dim}moq_relay::connection{end}{dim}:{end} negotiated \x1b[3mversion{end}{dim}={end}{version} "
                f"\x1b[3mtransport{end}{dim}={end}quic\n"
            )

        events = []
        links = [replay.Link("a", "b", None, False, {}), replay.Link("c", "b", None, False, {}, "old")]
        run = SimpleNamespace(
            auth=SimpleNamespace(lock=threading.Lock(), events=events),
            relays={
                name: SimpleNamespace(
                    build=new,
                    negotiated=negotiated if name == "b" else replay.Negotiated(log),
                    proc=SimpleNamespace(alive=True),
                    started=0.0,
                )
                for name in "abc"
            },
            mesh=replay.Mesh("test", list("abc"), links),
        )

        def versions():
            return replay.Run.versions(run)

        # The new build does not dial c-b, and a-b has no session yet.
        self.assertEqual(versions(), {"a-b": "down"})
        events.append({"event": "connect", "id": "aa", "peer": "a", "t": 1.0})
        with log.open("a") as f:
            f.write(line("aa", "moq-lite-06"))
            f.write("a line still being writ")
        self.assertEqual(versions(), {"a-b": "moq-lite-06"})
        # A newer session wins; the older one ending changes nothing.
        events.append({"event": "connect", "id": "bb", "peer": "a", "t": 2.0})
        with log.open("a") as f:
            f.write("ten\n" + line("bb", "moq-lite-07"))
        events.append({"event": "end", "id": "aa", "peer": "a", "t": 3.0})
        self.assertEqual(versions(), {"a-b": "moq-lite-07"})
        events.append({"event": "end", "id": "bb", "peer": "a", "t": 4.0})
        self.assertEqual(versions(), {"a-b": "down"})
        # A restarted acceptor holds none of its last process's sessions.
        events.append({"event": "connect", "id": "cc", "peer": "a", "t": 5.0})
        with log.open("a") as f:
            f.write(line("cc", "moq-lite-06"))
        self.assertEqual(versions(), {"a-b": "moq-lite-06"})
        # A dead dialer's link is down, though its acceptor still holds the session.
        run.relays["a"].proc.alive = False
        self.assertEqual(versions(), {"a-b": "down"})
        # Restarted, the dialer counts only the sessions its new process opened.
        run.relays["a"].proc.alive, run.relays["a"].started = True, 6.0
        self.assertEqual(versions(), {"a-b": "down"})
        events.append({"event": "connect", "id": "dd", "peer": "a", "t": 7.0})
        with log.open("a") as f:
            f.write(line("dd", "moq-lite-07"))
        self.assertEqual(versions(), {"a-b": "moq-lite-07"})
        negotiated.restart()
        self.assertEqual(versions(), {"a-b": "down"})
        # On the old build, the dialer dials its own link too.
        run.relays["c"].build = old
        self.assertEqual(versions(), {"a-b": "down", "c-b": "down"})
        self.assertTrue(replay.is_lite07("moq-lite-07") and replay.is_lite07("moq-lite-07"))
        self.assertFalse(replay.is_lite07("moq-lite-06") or replay.is_lite07("down"))

    def test_the_report_lists_each_event_that_moved_a_link(self):
        events = [
            {"name": "start", "versions": {"a-b": "moq-lite-06", "a-c": "moq-lite-06"}},
            {"name": "kill b", "versions": {"a-b": "moq-lite-06", "a-c": "moq-lite-06"}},
            {"name": "roll a to new", "versions": {"a-b": "moq-lite-07"}},
            {"name": "remove b", "versions": {}},
            {"name": "join d", "versions": {"d-a": "moq-lite-07"}},
        ]
        self.assertEqual(
            replay.version_rows(events),
            [
                "| start | moq-lite-06 2 | - |",
                "| roll a to new | moq-lite-07 1 | a-b: moq-lite-06 to moq-lite-07; a-c: moq-lite-06 to - |",
                "| remove b | - | a-b: moq-lite-07 to - |",
                "| join d | moq-lite-07 1 | d-a: - to moq-lite-07 |",
            ],
        )
        mesh = {"links": [{"build": None}, {"build": "old"}], "diameter": {"old": 1, "new": 2}}
        self.assertEqual(
            replay.graph(mesh), "2 links on the old build, diameter 1; 1 links on the new build, diameter 2"
        )

    def test_readers_follow_the_first_broadcasts_of_each_relay(self):
        relay = replay.Relay.__new__(replay.Relay)
        relay.name, relay.run = "a", SimpleNamespace(broadcasts=4, follow=2)
        self.assertEqual(relay.followed(), ["replay/a/0", "replay/a/1"])
        self.assertEqual(len(relay.paths()), 4)
        relay.run.follow = 0
        self.assertEqual(relay.followed(), relay.paths())

    def test_a_build_dials_only_its_links(self):
        run, _ = self.fake_run(None, None)
        run.mesh.links = [replay.Link("a", "b", None, False, {}, "old"), replay.Link("a", "c", None, False, {})]
        run.shaper_port = {"a-b": 1, "a-c": 5}
        relay = replay.Relay.__new__(replay.Relay)
        relay.run, relay.name, relay.port, relay.internal = run, "a", 2, 3
        self.assertIn("127.0.0.1:1/", relay.config(replay.Build("old", "relay", [])))
        new = relay.config(replay.Build("new", "relay", []))
        self.assertNotIn("127.0.0.1:1/", new)
        self.assertIn("127.0.0.1:5/", new)

    def test_a_link_is_priced_on_the_build_that_names_it(self):
        run, _ = self.fake_run(None, None)
        run.mesh.links = [
            replay.Link("a", "b", 3, False, {}, None, "new"),
            replay.Link("a", "c", 4, False, {}),
        ]
        run.shaper_port = {"a-b": 1, "a-c": 5}
        relay = replay.Relay.__new__(replay.Relay)
        relay.run, relay.name, relay.port, relay.internal = run, "a", 2, 3
        for build, priced in [("old", None), ("new", 3)]:
            config = tomllib.loads(relay.config(replay.Build(build, "relay", [])))
            cost = {peer["url"]: peer.get("cost") for peer in config["cluster"]["connect"]}
            self.assertEqual(cost, {"https://127.0.0.1:1/": priced, "https://127.0.0.1:5/": 4}, build)

    def test_only_the_new_build_marks_a_link_upstream(self):
        run, _ = self.fake_run(None, None)
        relay = replay.Relay.__new__(replay.Relay)
        relay.run, relay.name, relay.port, relay.internal = run, "a", 2, 3
        new = replay.Build("new", "relay", [])
        old = replay.Build("old", "relay", [])
        self.assertIn("upstream = true", relay.config(new))
        self.assertNotIn("upstream", relay.config(old))


class MembershipTest(unittest.TestCase):
    def test_each_step_must_be_connected_and_live(self):
        mesh = replay.load_mesh(mesh_file(RING))
        held = 'held = ["d"]\n'
        join = '[[events]]\nkind = "join"\nbuild = "old"\nrelays = ["d"]\n'
        remove = '[[events]]\nkind = "remove"\nrelays = ["d"]\n'
        for script, error in [
            ('held = ["b", "d"]', "at startup"),
            ('held = ["b", "c", "d"]\n' + join.replace('["d"]', '["c", "d"]'), "after join c"),
            (held + remove.replace('["d"]', '["b", "c"]'), "after remove b"),
            (join, "not held"),
            (held + join + remove + join, "not held"),
            (held + remove, "not live"),
            (remove + remove, "not live"),
            (held + join.replace("old", "other"), "build"),
            (held + join + "times = 2", "repeat"),
            (held + '[[events]]\nkind = "kill"\nrelay = "d"', "not live"),
            (remove + '[[events]]\nkind = "reopen-link"\nlink = "d-a"', "reopen-link names"),
            (remove.replace('["d"]', '["a", "b", "c", "d"]'), "last live"),
        ]:
            with self.subTest(script=script), self.assertRaisesRegex(ValueError, error):
                replay.load_script(mesh_file(script), mesh)
        roll = '[[events]]\nkind = "roll"\nto = "new"\n'
        script = replay.load_script(mesh_file(held + roll + join + roll + remove + roll), mesh)
        self.assertEqual(
            [e["relays"] for e in script.events if e["kind"] == "roll"], [list("abc"), list("abcd"), list("abc")]
        )

    def test_join_and_drain_change_only_incident_links_and_live_readers(self):
        mesh = replay.load_mesh(mesh_file(RING))
        script = replay.load_script(
            mesh_file(
                'held = ["d"]\n[[events]]\nkind = "join"\nbuild = "new"\nrelays = ["d"]\n'
                '[[events]]\nkind = "remove"\nrelays = ["d"]'
            ),
            mesh,
        )
        args = SimpleNamespace(
            dir=tempfile.mkdtemp(dir=SCRATCH.name),
            broadcasts=1,
            follow=0,
            bench="",
            shaper="",
            new="",
            old="",
            new_versions="",
            old_versions="",
            log="info",
            ports=",".join(map(str, range(1, replay.ports_needed(mesh) + 1))),
        )
        auth = SimpleNamespace(lock=threading.Lock(), events=[])
        with unittest.mock.patch.object(replay, "Auth", return_value=auth):
            run = replay.Run(args, mesh, script)
        build = run.builds["new"]
        for relay in run.relays.values():
            relay.build = build
            relay.proc.log.touch()
        c = run.relays["c"]
        peers = Path(tomllib.loads(c.config(build))["cluster"]["api"]["url"])
        self.assertEqual(json.loads(peers.read_text()), [])
        c.readout.paths = {"replay/d/0": replay.Follow(), "replay/b/0": replay.Follow()}

        def readers():
            return run.reader_report(0, 1, set())["all"]["readers"]

        self.assertEqual(readers(), 1)
        self.assertEqual(set(run.versions()), {"a-b", "b-c"})
        d = run.all_relays["d"]
        d.start = lambda build: setattr(d, "build", build)
        with (
            unittest.mock.patch.object(run, "start_shaper") as shape,
            unittest.mock.patch.object(replay.Relay, "client") as client,
        ):
            c.start_reader()
            self.assertIn("replay/d/0", client.call_args.args[1])
            run.join("d", build)
            self.assertCountEqual([call.args[0].name for call in shape.call_args_list], ["c-d", "d-a"])
        self.assertEqual(json.loads(peers.read_text())[0]["token"], "peer.c")
        self.assertEqual(readers(), 2)
        self.assertEqual(set(run.versions()), {"a-b", "b-c", "c-d", "d-a"})
        self.assertIn(d.reader, run.procs())
        with (
            unittest.mock.patch.object(d.proc, "end") as end,
            unittest.mock.patch.object(d.proc, "wait", return_value=0),
            unittest.mock.patch.object(run, "settle", return_value=(0, 0, [], [])),
            unittest.mock.patch.object(replay.Proc, "stop", autospec=True) as stop,
        ):
            run.run_event(script.events[1])
            end.assert_called_once_with(replay.signal.SIGTERM)
            self.assertCountEqual(
                [call.args[0] for call in stop.call_args_list],
                [d.reader, d.publisher, run.shapers["c-d"], run.shapers["d-a"]],
            )
        self.assertEqual({link["link"] for link in run.events[-1]["links"]}, {"c-d", "d-a"})
        self.assertEqual(json.loads(peers.read_text()), [])
        self.assertEqual(readers(), 1)
        self.assertEqual(set(run.versions()), {"a-b", "b-c"})
        self.assertNotIn(d.reader, run.procs())
        self.assertNotIn(run.shapers["d-a"], run.procs())


class EventTest(unittest.TestCase):
    def test_a_roll_repeats_its_times(self):
        from types import SimpleNamespace

        rolls = []
        run = SimpleNamespace(drain=lambda to, relays, suffix: rolls.append((to, suffix)))
        replay.Run.run_event(run, {"kind": "roll", "to": "new", "relays": ["a"], "times": 2})
        self.assertEqual(rolls, [("new", " (1/2)"), ("new", " (2/2)")])

    def test_only_selected_routes_propagate_to_upstream_peers(self):
        direct = replay.Link("b", "a", 2, True, {}, cost_build="new")
        mesh = replay.Mesh(
            "detour",
            list("abcd"),
            [
                direct,
                replay.Link("b", "d", None, True, {}),
                replay.Link("a", "c", None, False, {}),
                replay.Link("c", "b", None, False, {}),
            ],
        )
        on = dict.fromkeys(mesh.relays, "new")
        # At equal cost b prefers the unmarked route via c and can export it to d.
        self.assertEqual(mesh.reachable("a", on), set("abcd"))
        direct.cost_build = "old"
        # Now b prefers the cheaper direct route, which it cannot export to d.
        self.assertEqual(mesh.reachable("a", on), set("abc"))

    def test_upstream_mark_travels_across_peers_but_an_unmarked_detour_can_restore_visibility(self):
        mesh = replay.Mesh(
            "chain",
            list("abcd"),
            [
                replay.Link("b", "a", None, True, {}),
                replay.Link("b", "c", None, False, {}),
                replay.Link("c", "d", None, True, {}),
                replay.Link("a", "d", None, False, {}, "old"),
            ],
        )
        on = dict.fromkeys(mesh.relays, "new")
        self.assertEqual(mesh.reachable("a", on), set("abc"))
        self.assertEqual(mesh.reachable("d", on), set("bcd"))
        on["a"] = "old"
        self.assertEqual(mesh.reachable("a", on), set("abcd"))
        del on["d"]
        self.assertEqual(mesh.reachable("a", on), set("abc"))
        on.update(b="old", d="new", a="new")
        self.assertEqual(mesh.reachable("a", on), set("abcd"))

    def test_quiet_waits_for_links_back_and_restarts_when_one_drops(self):
        clock = SimpleNamespace(now=0.0)
        fake = SimpleNamespace(time=lambda: clock.now, sleep=lambda s: setattr(clock, "now", clock.now + s))

        def versions():
            # a-b connects at 1, drops at 2, and is back at 3.
            up = 1.0 <= clock.now < 2.0 or clock.now >= 3.0
            return {"a-b": "moq-lite-07" if up else "down"}

        run = SimpleNamespace(
            script=SimpleNamespace(settle=10.0, quiet=1.0),
            versions=versions,
            changed=lambda: 0.0,
            hungry=lambda now, restored: ([], []),
        )
        original = replay.time
        replay.time = fake
        try:
            quiet_at, fed_at, _, _ = replay.Run.settle(run, 0.0)
        finally:
            replay.time = original
        self.assertEqual(quiet_at, 3.0)
        self.assertEqual(fed_at, 0.0)


if __name__ == "__main__":
    unittest.main()
