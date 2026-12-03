# [S] Nightly's supplemental benchmarks finish inside their step limit

## Goal

`Nightly (Rust supplemental benchmarks)` (`just gh nightly rust-extra`) finishes well inside its 55-minute `Run workload` step on every scheduled run, by splitting its builds across two matrix legs, never by raising the limit or dropping a bench.

## Plan

Found 2026-12-02 by the triage of Nightly [46804888103](https://github.com/moq-dev/moq/actions/runs/46804888103) (`8d36b4c11a`): timed out during its last target, `auth`, about two minutes short. It also timed out on 11-25, which that triage dropped as a one-night failure (28 minutes compiling), so it now repeats.

`sh/gh/nightly.sh`'s `rust-extra` builds seven separate targets in one step, each for both the head and the paired base: `qmux` (7 minutes), `msf` (1), `gst` (8, 330 compilations not looked up in the cache), `extra` (13 for the base and 11 for the head), `audio-capture` (3), and `auth`. B2 answered `503 SlowDown` 4,226 times in that job, slowing every fetch; that throttling is [Cache warms once per batch](/quest/m3/ci/cache-per-batch.md)'s and [mbx-b2-verify](/quest/m3/ci/mbx-b2-verify.md)'s, not this quest's.

Split `rust-extra` into two legs of about equal build time (for example `qmux`, `msf`, `gst`, and `auth` in one, `extra` and `audio-capture` in the other). Wire the new leg through the `Nightly` matrix in `nightly.yml`, `sh/gh/nightly.test.py`'s group list, and the bench report's artifact families (`sh/gh/bench-report.py`), so the trend report and the paired comparison still read every case. Check `Nightly (Rust bench targets)`'s margin too: it ran 52 minutes on 12-02, 7 of them confirming [the sparse-poll regression](https://github.com/moq-dev/moq/pull/10388).

Agent: m3, in the ci epic, since the paired benches are weekly signal-only work.

Public API: none. Wire: none.

## Related

- [Nightly batches scoped to what changed](/quest/m3/ci/nightly-batch.md) - moves the paired benches to the weekly tier
