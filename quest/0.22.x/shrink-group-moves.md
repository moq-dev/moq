# [S] Shrink large group-serving and cursor state-machine stack moves

## Goal

Shrink the hot value types moved by value during group opening, serving, and polling (`GroupServe`, `GroupRecv`, `Subscriber::take`, `Cursor::poll_peek_recv` in `rs/moq-net/src/lite/publisher.rs`, `rs/moq-net/src/lite/subscriber.rs`, and `rs/moq-net/src/model/track/cursor.rs`) so `__memmove_avx_unaligned_erms` drops measurably from its #1 self-time spot (3.5–4.4% of total cycles in `main` `a3de133bf2` group-open LBR profiles) on `session_group_open` and 1-hop loopback probes without regressing heap allocations or 64-frame throughput.

Non-goals: changing wire protocols or public APIs; replacing `GroupServe` on the relay live edge (owned by [Unboxed egress](/quest/0.24/relay-fast-path/unboxed-egress.md)).

## Plan

Decided 2026-12-21 (maintainer, `/quest-plan` following [moq-dev/moq#11202](https://github.com/moq-dev/moq/issues/11202)): ✅ shrink the large stack moves on the general group lifecycle path alongside replacing `kio::log`, since publishers, subscribers, and 1-hop endpoints keep using `GroupServe`/`GroupRecv`/`Cursor` even after `m4/relay-fast-path` lands.

Profiled callers of `__memmove_avx_unaligned_erms` (#1 self-time symbol at 3.5–4.4% on `main` `a3de133bf2`, and 3.7% with open PR [moq-dev/moq#12802](https://github.com/moq-dev/moq/pull/12802)):

- `TrackRun::serve` / `GroupServe::poll` (`rs/moq-net/src/lite/publisher.rs`)
- `UniServe::poll` / `GroupRecv::poll_serve` (`rs/moq-net/src/lite/subscriber.rs`)
- `Subscriber::take` (`rs/moq-net/src/model/track/subscriber.rs`)
- `Reader::poll_first` / `Subscriber::poll_peek_group` / `Cursor::poll_peek_recv` (`rs/moq-net/src/model/track/cursor.rs`)

Steps:

1. Measure `std::mem::size_of` for `GroupServe`, `GroupState`, `GroupRecv`, `UniServe`, `TrackRun`, `Cursor`, and the `Poll` return enums (`Recv`, `Peek`, etc.) and identify the bloated cold variants/fields.
2. Box only cold/rare arms (such as IETF/meta/backfill/error/range-recovery state) or mutate in place via `&mut self` instead of moving large structs by value across state transitions and spawns.
3. Verify zero heap-allocation regression on the hot 1-frame live path (`alloc_count` in `just bench <base> -- -p moq-net --features _fuzz --bench session`) and confirm measurable wall and `instr:u` reduction on `session_group_open` and 1-hop loopback `per_dense`.

Public API: none. Wire: none.

## Related

- [Replace kio::log with faster safe group frame storage](/quest/0.22.x/replace-kio-log/README.md) - complementary non-skip group-open overhead
- [Pre-encoded wire group buffers and concrete unboxed relay egress](/quest/0.24/relay-fast-path/unboxed-egress.md) - bypasses `GroupServe` on live relay egress
- [moq-dev/moq#11202](https://github.com/moq-dev/moq/issues/11202) - group-open CPU investigation
