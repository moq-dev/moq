# [M] moq-uring: register TX-pool buffers for zero-copy sends

## Goal

TX-pool buffers are registered as fixed buffers once per worker, eligible
zero-copy sends use the fixed index, and the same #3201 matrix shows a
measurable gain over plain `SendMsgZc` or the change is dropped.

## Plan

Follow-up to #2875 and dependent on the `SENDMSG_ZC` experiment in #3201.
The closed, unmerged prototype [#3224](https://github.com/moq-dev/moq/pull/3224)
built this; reuse its lease and quarantine handling.

Fixed buffers on `SENDMSG_ZC` need Linux 6.15 (vectored registered-buffer
support), above moq-uring's 6.12 floor, so the fixed path must fall back:
#3224 retried with ordinary `SENDMSG` on `EINVAL` or `EOPNOTSUPP` and
disabled later attempts on that ring. #3224 also filled the SQE `buf_index`
with a raw-SQE adapter because the `io-uring` crate did not expose it for
this opcode; check the current crate first.

The TX pool grows lazily, but its buffers are `Vec<u8>` handed out by lease (`TxBuf` derefs to `&mut Vec<u8>` in `rs/moq-uring/src/udp.rs`, so a holder can regrow it, and checkout swaps in a fresh allocation whenever the returned capacity differs), not permanently stable allocations; only the receive pool owns `Box<[u8]>`. Registration needs storage the lease cannot regrow or replace (such as a boxed slice owned by the slot), so it follows the transmit buffer contract [slab-pooled zero-copy kuic](/quest/0.24/relay-fast-path/quic-engine.md) settles. If zero-copy send wins, registering those allocations lets send SQEs reference fixed buffers and can reduce repeated page accounting on the large-train path.

#### Proposal

- Register a sparse buffer table once per worker.
- Give each lazily allocated TX buffer a stable ring-wide buffer index and populate it with `register_buffers_update`.
- Submit eligible zero-copy sends with the fixed-buffer flag and index.
- Keep allocation, registration, and TX lease ownership in one type so a buffer cannot move, unregister, or free while the kernel can reference it.
- Preserve lazy pool growth. Account for locked-memory limits and expose registration failures rather than silently growing unbounded pinned memory.
- Define worker teardown ordering and add tests for growth, partial registration failure, reuse after notification, and drop with sends in flight.

#### Acceptance

Compare #3201 with and without registered buffers using the same threshold and workload matrix. Record CPU, cycles, registration cost, locked memory, pool starvation, throughput, and latency. Do not add the complexity unless it improves the winning zero-copy range beyond ordinary `SendMsgZc`.

Decided in the 2026-09-30 audit: moved to m3. Fixed buffers on
`SENDMSG_ZC` need Linux 6.15, above the 6.12 floor, and the #3201
experiment it builds on moved to m3 too.

## Required

- [#3201](/quest/parked/3201-moq-uring-use-sendmsg-zc-for-large-udp-gso-trains.md) - the zero-copy send experiment this extends
