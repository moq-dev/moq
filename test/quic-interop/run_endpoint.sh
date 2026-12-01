#!/bin/bash
# The runner's entry point: route through the simulator, then run the endpoint,
# which reads ROLE, TESTCASE, REQUESTS, and SSLKEYLOGFILE itself.
set -euo pipefail

/setup.sh
if [[ "$ROLE" == client ]]; then
    # The simulator starts with the client; dialing before it forwards loses the handshake.
    /wait-for-it.sh sim:57832 -s -t 30
fi
# A test case traces kuic's connections, each line under its driver's `drive{id=N}` span,
# so a failed cell's log says why it stopped sending; measurements leave KUIC_TRACE unset
# (matrix.py) and log at info.
if [[ -n "${KUIC_TRACE:-}" ]]; then
    export RUST_LOG=info,kuic::connection=trace,moq_tokio::quic::driver::connection=debug
fi
# The log is a file, not a terminal.
export NO_COLOR=1
# The runner keeps /logs beside a failed case's pcaps.
exec /usr/local/bin/quic-interop 2>/logs/log.txt
