# [S] A moq-quic server under the amplification limit stops probing after its Handshake PTOs

## Goal

quic-interop's quinn client against the moq-quic server passes `handshakeloss` on every scheduled Nightly on `main`, and a failed quic-interop cell keeps a moq-quic log detailed enough to say why the server stopped sending.

## Plan

Found while validating [moq-dev/moq#9995](https://github.com/moq-dev/moq/pull/9995), which sizes a server's Handshake probe to a narrow anti-amplification budget. On that PR's head, 1 of 8 local `just test quic-interop --peers quinn --cases handshakeloss --roles server` runs still failed. The stuck connection (client port 51481) went like this:

1. The server never got the client's Initial ACK or Finished, only one 56-byte 1-RTT packet.
2. The server sent Handshake probes at 7.6 s (a 45-byte PING), 11.6 s (816 bytes), and 15.6 s (321 bytes). That left 48 bytes of budget: it had received 2456 bytes and sent 7320.
3. It then sent nothing for the 39 s left in the capture. Its next Initial PTO was due near 23.6 s.

The unit tests from #9995 (`amplification_limited_server_probes_handshake*`) stop after the first narrow-budget probe. A local extension of them, not committed, reset the budget to 48 bytes after each send. The server then probed at every PTO (2 s, 4 s, 8 s, 16 s) until the handshake timed out. So this pattern differs in a way the pcap does not show, possibly in what happens across later PTOs. The endpoint logs only INFO (`rs/moq-tokio/examples/quic-interop.rs`), so the failed cell held no transmit or timer trace.

- First, keep a `moq_quic::connection=trace` log in failed cells only. The runner keeps `/logs` only for a failed cell, but measurements must not pay for tracing. Then rerun the cell until it fails and fix the root cause, with a unit test.
- Six local runs with that trace filter all passed, so expect to need many runs. A loop of `--cases handshakeloss` runs takes about 3 minutes each with tracing.
