"""Join an ongoing broadcast, stall its reader, then leave and sample the relay."""

import json
import os
import signal
import subprocess
import sys
import time
from pathlib import Path

import growth


def latest(path):
    # The reporter may be in the middle of writing the next line.
    lines = path.read_bytes().split(b"\n")
    return json.loads(lines[-2])


def main():
    directory, pid, backend, warmup, *bench = sys.argv[1:]
    run = Path(directory)
    relay = growth.Process(f"{backend}={pid}={run}/relay.log")
    relay.wait_ready()
    start = time.monotonic()
    groups = messages = 0
    with (run / "samples.jsonl").open("w") as samples:
        remaining = 100
        while remaining:
            # Wait for actual delivery before stopping the reader. The bench's
            # duration bounds a failed join even if it never reports a group.
            command = [
                *bench,
                "--name",
                "late",
                "--connections",
                "4",
                "--broadcasts",
                "0",
                "--subscribe",
                "1",
                "--output",
                "/dev/stdout",
                "--duration",
                "10s",
            ]
            with subprocess.Popen(command, stdout=subprocess.PIPE) as viewer:
                try:
                    assert viewer.stdout is not None
                    if not any(json.loads(line)["ready"] for line in viewer.stdout):
                        sys.exit("late viewer received no complete group before stalling")
                    viewer.send_signal(signal.SIGSTOP)
                    event = os.waitid(os.P_PID, viewer.pid, os.WSTOPPED | os.WEXITED | os.WNOWAIT)
                    if event.si_code != os.CLD_STOPPED:
                        sys.exit("viewer exited before stalling")
                    time.sleep(0.5)
                    viewer.send_signal(signal.SIGCONT)
                    viewer.send_signal(signal.SIGINT)
                    if viewer.wait(timeout=10):
                        sys.exit("viewer failed")
                finally:
                    viewer.kill()
            time.sleep(0.5)
            load = latest(run / "churn.jsonl")
            if load["groups_recv"] - load["messages"] <= groups or load["messages"] <= messages:
                sys.exit("churn stalled")
            groups, messages = load["groups_recv"] - load["messages"], load["messages"]
            sample = relay.sample()
            sample["t"] = time.monotonic() - start
            print(json.dumps(sample), file=samples, flush=True)
            if sample["t"] >= float(warmup):
                remaining -= 1


if __name__ == "__main__":
    main()
