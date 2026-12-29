"""The growth judge fails a process whose memory climbs after warm-up and passes one that swings."""

import importlib.util
import io
import json
import random
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("growth", HERE / "growth.py")
growth = importlib.util.module_from_spec(spec)
spec.loader.exec_module(growth)

MIB = 1 << 20


def records(label, values, interval=5, counter=None):
    out = []
    for i, value in enumerate(values):
        record = {"label": label, "t": i * interval, "rss": value, "allocated": value, "resident": value}
        record["rchar"] = record["wchar"] = i * interval * 100_000 if counter is None else counter(i)
        out.append(record)
    return out


def uring_records(rx_counts, leak_per_cycle=0):
    # Each 64 KiB receive plus recvmsg headers costs jemalloc an 80 KiB allocation.
    samples = records("uring", [40 * MIB] * len(rx_counts), interval=1.5)
    for i, (sample, count) in enumerate(zip(samples, rx_counts)):
        pool = count * 80 * 1024 + 32 * MIB
        sample.update(pool_bytes=count * (64 * 1024 + 264) + 32 * MIB, pool_allocated=pool, pool_limit=52 * MIB)
        sample["allocated"] += pool + i * leak_per_cycle
    return samples


class Judge(unittest.TestCase):
    def judge(self, samples, *args):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "samples.jsonl"
            path.write_text("".join(json.dumps(r) + "\n" for r in samples))
            report = Path(tmp) / "report.json"
            err = io.StringIO()
            with redirect_stdout(io.StringIO()), redirect_stderr(err):
                status = growth.main(["judge", str(path), "--report", str(report), *args])
            return status, err.getvalue(), json.loads(report.read_text())

    def test_swinging_heap_passes(self):
        # In-flight data swinging by 8 MiB around a flat level, with outliers, is no slope.
        rng = random.Random(7)
        values = [40 * MIB + rng.choice([0, 8 * MIB]) + rng.randrange(MIB) for _ in range(120)]
        status, err, _ = self.judge(records("relay", values), "--max", "allocated=1024")
        self.assertEqual(status, 0, err)

    def test_bounded_pool_steps_leave_a_flat_heap(self):
        samples = uring_records([128] * 50 + [256] * 50)
        status, err, report = self.judge(samples, "--max", "allocated=12288")
        self.assertEqual(status, 0, err)
        relay = report["processes"]["uring"]
        self.assertEqual(relay["allocated"], {"first": 40 * MIB, "last": 40 * MIB, "slope": 0})
        self.assertEqual(relay["pool_bytes"]["last"], samples[-1]["pool_bytes"])
        self.assertEqual(relay["pool_allocated"]["peak"], 52 * MIB)

    def test_steady_pools_and_legacy_samples(self):
        samples = uring_records([64] * 20) + records("tokio", [40 * MIB] * 20)
        status, err, report = self.judge(samples, "--max", "allocated=12288")
        self.assertEqual(status, 0, err)
        self.assertEqual(report["processes"]["uring"]["allocated"], report["processes"]["tokio"]["allocated"])
        self.assertNotIn("pool_bytes", report["processes"]["tokio"])

    def test_session_leak_still_fails_alongside_pool_growth(self):
        # mutations/allocated.patch retains 8 KiB per closed session, four per cycle.
        samples = uring_records([64] * 50 + [128] * 50, leak_per_cycle=4 * 8192)
        status, err, report = self.judge(samples, "--max", "allocated=12288")
        self.assertEqual(status, 1)
        self.assertIn("uring allocated grew +21.3 KiB/s", err)
        self.assertEqual(report["processes"]["uring"]["allocated"]["slope"], 4 * 8192 / 1.5)

    def test_pool_over_ceiling_fails_even_if_transient(self):
        samples = uring_records([256] * 10 + [257] + [256] * 9)
        status, err, _ = self.judge(samples, "--max", "allocated=12288")
        self.assertEqual(status, 1)
        self.assertIn("uring pool_allocated", err)

    def test_inconsistent_pool_samples_fail(self):
        samples = uring_records([64] * 20)
        samples[-1]["allocated"] = samples[-1]["pool_allocated"] - 1
        with self.assertRaisesRegex(SystemExit, "uring.*pool"):
            self.judge(samples, "--max", "allocated=12288")
        del samples[-1]["pool_bytes"]
        with self.assertRaisesRegex(SystemExit, "uring missing pool"):
            self.judge(samples, "--max", "allocated=12288")

    def test_slow_leak_under_swings_fails_naming_the_process(self):
        # 4 KiB/s under the same swings, the shape a per-group leak takes at 60 groups/s.
        rng = random.Random(7)
        values = [40 * MIB + i * 5 * 4096 + rng.choice([0, 8 * MIB]) + rng.randrange(MIB) for i in range(120)]
        samples = records("relay", values) + records("export", [30 * MIB] * 120)
        status, err, report = self.judge(samples, "--max", "allocated=1024")
        self.assertEqual(status, 1)
        self.assertIn("relay allocated grew", err)
        self.assertNotIn("export", err)
        self.assertAlmostEqual(report["processes"]["relay"]["allocated"]["slope"], 4096, delta=1024)

    def test_warmup_growth_is_ignored(self):
        values = [i * MIB for i in range(20)] + [20 * MIB] * 100
        status, err, _ = self.judge(records("import", values), "--warmup", "100", "--max", "rss=1024")
        self.assertEqual(status, 0, err)

    def test_stalled_chain_fails(self):
        # A flat heap proves nothing once the media stops moving.
        samples = records("export", [30 * MIB] * 40, counter=lambda i: min(i, 10) * 500_000)
        status, err, _ = self.judge(samples, "--warmup", "60", "--max", "allocated=1024", "--flow", "export=wchar")
        self.assertEqual(status, 1)
        self.assertIn("the chain stalled", err)

    def test_stall_late_in_the_run_fails(self):
        # Media moving for most of the window, then only the sampler's own trickle.
        samples = records("export", [30 * MIB] * 40, counter=lambda i: min(i, 30) * 500_000 + i * 4096)
        status, err, _ = self.judge(
            samples, "--warmup", "60", "--max", "allocated=1024", "--flow", "export=wchar", "--min-flow", "32768"
        )
        self.assertEqual(status, 1)
        self.assertIn("the chain stalled", err)

    def test_counts_are_graded_separately(self):
        samples = records("uring", [MIB] * 20)
        for i, sample in enumerate(samples):
            sample.update(fds=15, tasks=29, worker_tasks=30 + i)
        status, err, _ = self.judge(samples, "--max", "fds=0", "--max", "tasks=0", "--max", "worker_tasks=0")
        self.assertEqual(status, 1)
        self.assertIn("uring worker_tasks grew +1 rise", err)
        self.assertNotIn("uring tasks", err)
        self.assertNotIn("fds", err)

    def test_bounded_counter_oscillation_passes(self):
        samples = records("uring", [MIB] * 12)
        for value, sample in zip([34, 30, 33, 31, 34, 32, 30, 33, 31, 34, 32, 34], samples):
            sample.update(fds=15, tasks=29, worker_tasks=value)
        status, err, report = self.judge(samples, "--max", "worker_tasks=0")
        self.assertEqual(status, 0, err)
        self.assertEqual(report["processes"]["uring"]["worker_tasks"]["first"], 34)

    def test_counter_spike_and_decline_pass(self):
        # Tasks draining after warm-up and one descriptor spike late in the window are no leak.
        samples = records("tokio", [MIB] * 12)
        tasks = [40, 38, 36, 34, 33, 32, 32, 33, 32, 32, 32, 32]
        for task, fds, sample in zip(tasks, [15] * 9 + [25, 15, 15], samples):
            sample.update(fds=fds, tasks=task)
        status, err, _ = self.judge(samples, "--max", "tasks=0", "--max", "fds=0")
        self.assertEqual(status, 0, err)

    def test_counter_leak_fails_even_when_increment_is_infrequent(self):
        samples = records("uring", [MIB] * 20)
        for i, sample in enumerate(samples):
            sample.update(fds=15, tasks=29, worker_tasks=34 + i // 2)
        status, err, report = self.judge(samples, "--max", "worker_tasks=0")
        self.assertEqual(status, 1)
        self.assertIn("uring worker_tasks grew", err)
        self.assertEqual(report["processes"]["uring"]["worker_tasks"]["rise"], 1)

    def test_missing_worker_measure_fails(self):
        with self.assertRaisesRegex(SystemExit, "uring missing worker_tasks"):
            self.judge(records("uring", [MIB] * 20), "--max", "worker_tasks=0")

    def test_too_few_samples_after_warmup_is_an_error(self):
        with self.assertRaises(SystemExit):
            self.judge(records("relay", [MIB] * 12), "--warmup", "30", "--max", "allocated=1")


class HeapLines(unittest.TestCase):
    def test_optional_pool_fields(self):
        line = "jemalloc heap allocated=100 resident=200 tasks=3 worker_tasks=4"
        heap = {"allocated": 100, "resident": 200, "tasks": 3, "worker_tasks": 4}
        self.assertEqual(
            growth.heap_lines(f"{line} pool_bytes=65 pool_allocated=80 pool_limit=160\n{line}\n"),
            [{**heap, "pool_bytes": 65, "pool_allocated": 80, "pool_limit": 160}, heap],
        )

    def test_reads_colored_tracing_fields(self):
        log = (
            "\x1b[2m2026-11-25T10:00:00Z\x1b[0m \x1b[32m INFO\x1b[0m \x1b[2mmoq_tokio::jemalloc\x1b[0m\x1b[2m:\x1b[0m "
            "jemalloc heap \x1b[3mallocated\x1b[0m\x1b[2m=\x1b[0m123 \x1b[3mresident\x1b[0m\x1b[2m=\x1b[0m456 tasks=9"
            " worker_tasks=32\n"
            "unrelated line\n"
            "jemalloc heap allocated=7 resident=8\n"
        )
        self.assertEqual(
            growth.heap_lines(log),
            [{"allocated": 123, "resident": 456, "tasks": 9, "worker_tasks": 32}, {"allocated": 7, "resident": 8}],
        )

    def test_incremental_log_reading_handles_partial_lines(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "relay.log"
            log.write_text("boot\n")
            proc = growth.Process(f"relay=1={log}")
            self.assertEqual(proc._read_lines(), "boot\n")
            with log.open("a") as f:
                f.write("jemalloc heap alloc")
            self.assertEqual(proc._read_lines(), "")
            with log.open("a") as f:
                f.write("ated=100 resident=200 tasks=3\n")
            self.assertEqual(growth.heap_lines(proc._read_lines()), [{"allocated": 100, "resident": 200, "tasks": 3}])
            # Nothing new appended: nothing re-read.
            self.assertEqual(proc._read_lines(), "")

    @unittest.skipUnless(sys.platform == "linux", "samples a live child through /proc")
    def test_rss_only_samples_without_a_heap(self):
        # No SIGUSR1 reaches a process without jemalloc: the default action would kill it.
        with tempfile.TemporaryDirectory() as tmp:
            child = subprocess.Popen(["sleep", "30"])
            try:
                proc = growth.Process(f"plain={child.pid}={Path(tmp) / 'none.log'}", heap=False)
                proc.wait_ready()
                record = proc.sample()
                self.assertGreater(record["rss"], 0)
                self.assertNotIn("allocated", record)
                self.assertIsNone(child.poll())
            finally:
                child.kill()
                child.wait()


if __name__ == "__main__":
    sys.exit(unittest.main())
