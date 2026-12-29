"""A forked child of a process that has, or has not, started the Rust runtime."""

import os
import subprocess
import sys

import pytest

# Each case runs in its own interpreter, since the runtime starts once per process. The
# forked child exits through `sys.exit`, so it runs the exit hook like any other process.
PRELUDE = """
import asyncio, gc, os, sys
import moq_ffi

async def use():
    origin = moq_ffi.MoqOriginProducer(moq_ffi.MoqOriginConfig())
    route = origin.route("fork", moq_ffi.MoqRouteOptions())
    return origin, route, await origin.consume().request("fork")

def refused(call):
    try:
        call()
    except RuntimeError as err:
        assert "forked" in str(err), err
    else:
        raise AssertionError("a forked child used moq")

def join(pid):
    assert os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]) == 0
"""

CASES = {
    "exits": """
held = asyncio.run(use())
if (pid := os.fork()) == 0:
    sys.exit(0)
join(pid)
""",
    "refuses": """
held = asyncio.run(use())
if (pid := os.fork()) == 0:
    refused(lambda: moq_ffi.MoqClient(moq_ffi.MoqClientConfig(
        timeout=moq_ffi.MoqBound.DEFAULT(),
        tls=moq_ffi.MoqClientTls(trust=moq_ffi.MoqClientTrust.SYSTEM()),
        websocket=moq_ffi.MoqWebSocketConfig.ENABLED(delay=None),
        quic=moq_ffi.MoqQuicConfig(idle_timeout=moq_ffi.MoqBound.DEFAULT()),
        origins=moq_ffi.MoqSessionOrigins.SEPARATE(),
        mode=moq_ffi.MoqReconnectMode.ONCE(),
    )))
    refused(lambda: asyncio.run(use()))
    refused(held[0].consume)
    refused(lambda: asyncio.run(held[0].consume().request("fork")))
    # Releasing an inherited handle, and forking again, are quiet.
    del held
    gc.collect()
    if (pid := os.fork()) == 0:
        sys.exit(0)
    join(pid)
    sys.exit(0)
join(pid)
# The parent is untouched.
asyncio.run(use())
""",
    "fork_before_use": """
# Reaches the library without starting the runtime, as a preforking server's config would.
control = moq_ffi.MoqCongestionControl.kbr()
if (pid := os.fork()) == 0:
    asyncio.run(use())
    sys.exit(0)
join(pid)
asyncio.run(use())
""",
}


@pytest.mark.skipif(sys.platform == "win32", reason="Windows has no fork")
@pytest.mark.parametrize("case", CASES)
def test_fork(case):
    # A hung child is a grandchild of this test, so give the pair a session to kill together.
    process = subprocess.Popen(
        [sys.executable, "-W", "ignore::DeprecationWarning", "-c", PRELUDE + CASES[case]],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        start_new_session=True,
    )
    try:
        output, _ = process.communicate(timeout=30)
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, 9)
        output, _ = process.communicate()
        pytest.fail(f"hung after fork: {output}")
    assert process.returncode == 0, output
    assert output == ""
