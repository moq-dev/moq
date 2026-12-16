# [M] Prove Linux cmsg bounds and termination in kuic-sock and moq-uring with Kani

## Goal

Linux control-message encoding and parsing in `rs/kuic-sock/src/udp/cmsg/mod.rs` (`Encoder`, `Iter`, and `CMsg::decode`) and `rs/moq-uring/src/udp.rs` (both its raw-pointer send-side `CMSG_FIRSTHDR`/`CMSG_NXTHDR`/`CMSG_DATA` encoder at lines 1305-1380 and its receive-side `RecvMeta::parse` walk at lines 1797-1848) carry bounded `#[cfg(kani)]` harnesses checked by Nightly via `just rs kani kuic-sock` (and `just rs kani moq-uring` if `moq-uring` keeps separate code instead of sharing `kuic-sock`'s helpers), proving termination, alignment, and buffer bounds safety over every symbolic Linux control buffer up to `cmsg::LEN` / `CONTROL_LEN`.

Non-goals: proving Windows `WSACMSGHDR` (`rs/kuic-sock/src/udp/cmsg/windows.rs`, which stays covered by unit tests and CI on Windows), proving kernel `sendmsg`/`recvmsg` syscall behavior, or changing public `kuic-sock` or `moq-uring` APIs.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` on core formal proofs):
- ✅ Prove Linux `cmsg` encoding/parsing in `kuic-sock` and `moq-uring` with Kani over arbitrary symbolic control buffers (running in Nightly's per-crate Kani matrix) rather than relying only on Miri running fixed fuzz seeds (rejected: Miri-only coverage).

Implementation guidance:

- Add `#[cfg(kani)]` harnesses relying on root `Cargo.toml`'s `[workspace.lints.rust]` `cfg(kani)` entry from [kani-matrix](/quest/0.22.0/ci/kani-matrix.md) so `rs/kuic-sock/Cargo.toml` and `rs/moq-uring/Cargo.toml` keep `[lints] workspace = true`:
  1. **`kuic-sock` `Iter` termination and bounds safety (`rs/kuic-sock/src/udp/cmsg/mod.rs`):** Construct an `Aligned<[u8; N]>` buffer filled with `kani::any()` bytes and symbolic `msg_controllen <= N`, build `libc::msghdr`, and iterate `Iter::new(&hdr)` to completion. Check Linux `libc::CMSG_NXTHDR`'s behavior on extreme `cmsg_len` values (constraining or stubbing `CMSG_ALIGN` overflow inside `libc` only if `libc` itself overflows before `Iter::next`'s guard runs) and prove:
     - The loop terminates within a bounded number of steps without revisiting a header.
     - Every yielded `CMsg` header and decoded payload (`CMsg::decode::<c_int>`, `libc::in_pktinfo`, `libc::in6_pktinfo`, etc.) stays strictly inside the control buffer without UB, overflow, or invalid pointer arithmetic.
  2. **`kuic-sock` `Encoder` capacity and roundtrip soundness:** Push every supported send control-message combination (ECN, GSO segment size, IPv4/IPv6 `pktinfo`) into an `Aligned<[u8; LEN]>` buffer via `Encoder::new` + `Encoder::push` + `finish`, proving:
     - `LEN` (`rs/kuic-sock/src/udp/cmsg/unix.rs`) fits every legal send combination without panicking or writing past the buffer.
     - Reading the encoded buffer back with `Iter` yields the exact pushed `(level, ty, value)` tuples in order.
  3. **`moq-uring` send encoder and `RecvMeta::parse` (`rs/moq-uring/src/udp.rs:1305-1380, 1797-1848`):** Prefer consolidating `moq-uring`'s raw-pointer send encoder (currently guarded only by `debug_assert!(space <= CONTROL_LEN)`) and `RecvMeta::parse` onto shared helpers in `kuic-sock` so one set of harnesses covers both. If either stays separate in `moq-uring`, add `#[cfg(kani)]` harnesses in `moq-uring` proving `space <= CONTROL_LEN` + valid `CMSG_FIRSTHDR`/`CMSG_NXTHDR` writes for every `(segment, ecn, src_ip, to)` combination and termination/bounds safety of `RecvMeta::parse` over symbolic byte slices, and register `moq-uring` in both `rs/justfile`'s `kani` recipe and `.github/workflows/suite-kani.yml`'s matrix (since `moq-uring` depends on `kuic-sock`, `just rs kani kuic-sock` alone will not run `moq-uring` harnesses).
- Wire `kuic-sock` (and `moq-uring` if it carries harnesses) into `rs/justfile`'s `kani` recipe and `.github/workflows/suite-kani.yml`'s per-crate matrix, keeping each crate's run within minutes.
- Verify the harnesses have teeth on Linux by confirming scratch mutants fail (such as removing `len > self.end - current.addr().get()` in `Iter::next`, shrinking `LEN`/`CONTROL_LEN` below the worst-case send combination, or dropping the `message_len < header_len` check in `RecvMeta::parse`).

Public API: none. Wire: none.

## Required

- [Split Nightly Kani into a per-crate matrix](/quest/0.22.0/ci/kani-matrix.md) - provides the per-crate matrix and `just rs kani <crate>` entry point

## Related

- [Prove kuic wire parsers and range sets with Kani](/quest/0.22.0/kani-kuic-wire-and-ranges.md) - sibling Kani proof for `kuic` wire decoding
