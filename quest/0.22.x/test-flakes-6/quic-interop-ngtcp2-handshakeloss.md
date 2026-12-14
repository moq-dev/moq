# [M] Complete ngtcp2 requests after a late client Finished

## Goal

The pinned ngtcp2 client downloads all 50 files in `just test quic-interop --peers ngtcp2 --roles server --cases handshakeloss`, including when kuic confirms the handshake late. Preserve the runner's checks and the connection's idle timeout.

## Plan

[The adaptive ACK run](https://github.com/moq-dev/moq/pull/11325) saw one empty 1024-byte download. A separate run completed the transfers. The failing server trace contained no ACK_FREQUENCY frames.

Reproduce the sequence with a simulated clock and explicit packet delivery. The client's first request went with its Finished at 1.935 s. kuic received the Finished at 33.216 s and released its buffered 1-RTT packets, none carrying the request. The client received server packets 11 and 12 but missed packet 10. Its STREAM retransmission at 36.342 s also failed to arrive. Only Handshake retransmissions followed, after kuic had discarded those keys. The client reported ERR_IDLE_CLOSE.

Trace the PTO backoff and handshake confirmation on both ends. Fix any kuic stall with a deterministic regression test. If the stall is in the pinned peer, document the reproducer upstream and track its fix alongside the pin.
