# [S] kuic's receive, send, and handshake paths are counted in steady state

## Goal

The nightly Instructions run and `just rs instructions compare` count
kuic's receive and send paths over many iterations on a warmed connection,
and a handshake over many fresh pairs of endpoints, and the same source
counts the same whether or not `mbx` built it. This lands before
[the route seam](/quest/m3/quic-multipath/routes.md), so the seam's PR finds
these rows at its merge-base and the nightly series moves here, for a
reason everyone can name, and not at the seam.

## Plan

Found planning the route seam
([moq-dev/moq#10010](https://github.com/moq-dev/moq/pull/10010), under
"Measuring it"), and split off the seam on that PR's review: a comparison
builds each side's own benches, so a row the seam added would have had no
count at its merge-base, and the 1% bound nothing to bind. It stays with
the multipath plan, and not with the measurement plan in
[moq-dev/moq#10021](https://github.com/moq-dev/moq/pull/10021), because the
route seam requires it and should not wait on that draft; that plan's
command builds on these rows once they are on `main`.

- **The rows.** Receive (the plain-read cases of `receive_lease`) and send
  (`send_write_size`'s 16 KiB case), each a call of many iterations on a
  connection warmed first; and a handshake (`endpoint_handshake`, which
  [moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897) adds), each
  iteration a fresh pair of endpoints taken from nothing to a confirmed
  handshake, since an established connection has no second one. Today the
  counter skips every bench written with `iter_custom`, which is all of
  `benches/receive` but two, and counts one call of the rest: PR 9897's
  large receive row read +5.70% as a connection's first call and +2.84%
  over 64 warmed iterations. The prototype's three bench-only commits end
  at `28d4458c0` on the local branch `proto/quic-ext/base`.
  [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) moves every
  bench to swole and may land first; write the rows in whichever harness
  `main` has.
- **A count `mbx` cannot change.** A rebuild through the `mbx` cargo shim
  compiles the rebuilt crate incrementally and counted up to 0.7%
  differently for the same source
  ([repeatable counts](/quest/m3/repeatable-instruction-counts.md));
  `CARGO_INCREMENTAL=0` did not help. Make `sh/rs/instructions.sh` build
  without it: a per-invocation `mbx` setting if it has one, otherwise the
  shim off `PATH`. Do not make the script refuse the shim: the nightly
  Instructions workflow installs it through `.github/actions/rust-cache`
  and runs this script, so a refusal would end every nightly count and
  every Kixel Quest bisect step. Check that workflow on a dispatched run:
  it still finishes inside its timeout without the cache it loses, and a
  count after a comment-only edit equals the one before it.
- **The series restart here.** Building the counts differently moves rows
  across the workspace by up to that 0.7%. Say so in `bench/README.md` and
  in this PR, so Kixel Quest's next regression on those rows is read as
  the rebaseline it is.

Public API: none. Wire: none.

## Hosts

- linux - the counter runs benches under Valgrind on x86-64 Linux

## Related

- [Every counted bench repeats its instruction count](/quest/m3/repeatable-instruction-counts.md) - where the `mbx` drift is recorded; this removes it from the count
