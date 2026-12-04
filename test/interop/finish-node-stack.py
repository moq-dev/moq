"""Capture a timed-out Node finish reader's native stacks before terminating it."""

import ctypes
import os
import subprocess
import sys
import time
from pathlib import Path

PR_SET_PTRACER = 0x59616D61


def allow_tracer():
    # Yama permits the named supervisor and its descendants, including eu-stack.
    prctl = ctypes.CDLL(None, use_errno=True).prctl
    if prctl(PR_SET_PTRACER, ctypes.c_ulong(os.getppid()), 0, 0, 0) != 0:
        message = os.strerror(ctypes.get_errno())
        print(f"finish node stack: PR_SET_PTRACER failed: {message}", file=sys.stderr, flush=True)
        os._exit(125)


def main():
    limit = float(sys.argv[1])
    scope = Path("/proc/sys/kernel/yama/ptrace_scope")
    setup = allow_tracer if scope.is_file() and scope.read_text().strip() == "1" else None
    # Stay in the harness's process group so cancellation also reaps Node and eu-stack.
    with subprocess.Popen(sys.argv[2:], preexec_fn=setup) as reader:
        try:
            status = reader.wait(timeout=limit)
        except subprocess.TimeoutExpired:
            pass
        else:
            return status if status >= 0 else 128 - status

        # The trace gets at most two seconds of the existing three-second kill grace.
        deadline = time.monotonic() + 3
        status = 124
        print(f"finish node stack: reader PID {reader.pid} hit its {limit:g}s deadline", file=sys.stderr, flush=True)
        try:
            # Keep the capture local. Build IDs and offsets let an upstream report resolve symbols later.
            result = subprocess.run(
                ["eu-stack", "-b", "-p", str(reader.pid)],
                env={**os.environ, "DEBUGINFOD_URLS": ""},
                timeout=2,
                check=False,
            )
            if result.returncode:
                print(f"finish node stack: eu-stack exited {result.returncode}", file=sys.stderr)
        except subprocess.TimeoutExpired:
            print("finish node stack: eu-stack exceeded its capture budget", file=sys.stderr)
        finally:
            reader.terminate()
            try:
                reader.wait(timeout=max(0, deadline - time.monotonic()))
            except subprocess.TimeoutExpired:
                reader.kill()
                reader.wait()
                status = 137

        # Match GNU timeout's verdicts so a stack never turns a failed reader into a pass.
        return status


if __name__ == "__main__":
    sys.exit(main())
