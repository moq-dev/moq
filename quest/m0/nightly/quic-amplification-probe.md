# [S] An amplification-limited moq-quic server still probes a lost handshake

## Goal

quic-interop's quinn client against the moq-quic server passes `handshakeloss` on a scheduled Nightly on `main`. A server that is still under the 3x anti-amplification limit sends a Handshake probe whenever its remaining budget fits the probe at the connection's actual sizes, not only when the budget fits the worst-case packet.

## Plan

Found by the Nightly triage of 2026-11-29 (run [46281080323](https://github.com/moq-dev/moq/actions/runs/46281080323), `quic-interop / moq-quic and quinn`, the first Nightly to include this cell). The pcap of the stuck connection (client port 36148) shows this sequence:

1. The client's Finished was lost, and so was its later ACK-only Handshake packet, the trigger [moq-dev/moq#9447](https://github.com/moq-dev/moq/pull/9447) relies on to start recovery.
2. The server, never having heard a client Handshake packet, had received 2593 bytes and sent 7731, leaving 48 bytes of budget.
3. It arms its probe timer (`anti_amplification_blocked(1)`, `rs/moq-quic/src/connection/mod.rs` around line 2749). But the packet builder demands `MIN_PACKET_SPACE` (about 103 bytes, sized for 20-byte connection IDs; check near line 913), so no probe is ever sent. A real Handshake PING is about 45 bytes.
4. quinn's probe backoff ([quinn-rs/quinn#2893](https://github.com/quinn-rs/quinn/issues/2893)) sent nothing after 12.8 s, and the handshake timed out at about 30 s.

Decided 2026-11-29 (maintainer, `/quest-plan`): ✅ fix the probe sizing in moq-quic (rejected: listing the cell as known in `test/quic-interop/cases.toml` with quinn#2893 as the reason). Size the check to the actual connection ID lengths and header form, and to the probe's own frames (the current minimum also reserves 32 bytes of frame space past the header, so header sizing alone still needs about 76 bytes), when the budget cannot fit the worst case; update the minimum-space assertion to match. A shorter packet alone is not enough: with no client Handshake packet received, the server's Handshake CRYPTO is still unacknowledged and requeued, and `maybe_queue_probe` (`rs/moq-quic/src/connection/spaces.rs` around line 149) skips the fallback PING whenever data is pending. When the queued CRYPTO does not fit the remaining budget, send a PING so the probe is still ack-eliciting, and have the unit test cover that narrow budget with CRYPTO pending. Cover it with a unit test of the blocked-budget case, and record the change in `rs/moq-quic/README.md`'s list of changes carried over quinn if it applies upstream too. No single PR caused this: #9447 left this loss pattern uncovered.
