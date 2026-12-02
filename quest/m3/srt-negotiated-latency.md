# [S] An SRT play delays by the latency its handshake negotiated

## Goal

A `Play` and a dial-out `Client::publish` size the MPEG-TS export delay from the
TSBPD latency the handshake settled on for the direction they send, still no less
than a second, rather than from the locally configured `Config::latency`. A
caller that asks for a longer receive latency than the server's gets a delay that
matches the buffer it actually runs.

## Plan

The fork's driver exposes the negotiated latencies on its connection and logs
them on accept, but the egress still reads the configured value, as it did when
`srt-tokio` hid them. TSBPD negotiates each direction to the larger of the two
sides' requests, so the negotiated send latency is never below the configured one:
the delay only grows, and only for a peer that asked for more.

- Pass the connection's send latency into `ts::Options::latency` in
  `Play::accept` and `Client::publish`, and drop `Pending::latency` and
  `Client::latency` if nothing else reads them.
- Test it end to end with a caller requesting a longer latency than the server,
  asserting the export's delay follows the caller.

Behaviour: a play's delay grows for a peer that negotiates a longer latency.
Public API: none. Wire: none.
