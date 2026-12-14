# [S] Report an offline broadcast when a JS datagram producer closes unfinished

## Goal

Match Rust's datagram drop behavior so a reader can switch routes after the broadcast goes offline. The [stream track review](https://github.com/moq-dev/moq/pull/11693) found that `js/net/src/datagram.ts` always sends `Cancel` on unfinished close, while `rs/moq-net/src/model/datagram.rs` reports `Unroutable` when the broadcast closed first.

## Plan

Use the broadcast's existing synchronous close signal for datagram producers. Test that closing the broadcast then the unfinished producer yields `StreamCode.Unroutable`, closing the unfinished producer first keeps `StreamCode.Cancel`, and finished datagrams still drain cleanly. Keep signatures and wire formats unchanged.
