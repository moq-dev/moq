# [M] Enable Moxygen FETCH conformance, Cloudflare moq-relay datagrams, and runner baseline gating

## Goal

Automated IETF conformance and interop suites catch regressions before they sit until a weekly manual audit: `test/ietf-conformance/` exercises supported Moxygen draft-18 FETCH cases instead of `SKIP_FETCH=1`, `test/smoke/cloudflare.sh` tests datagrams through `moq-relay` as well as Cloudflare's relay, and `test/smoke/runner.py` + `test/smoke/relays.sh` distinguish protocol regressions on previously green third-party cells from transient external outages.

Non-goals: duplicating `just test interop --all --versions ietf` (which already exercises our Rust and JS clients against `moq-relay` on drafts 18, 20, and 22 in `.github/workflows/interop.yml:147-152`), gating PR merge queues on flaky external internet relays (`smoke.yml` stays scheduled/manual), implementing out-of-scope IETF features (`PUBLISH`, non-zero subgroups, descending FETCH), or changing `moq-transport-23` support.

## Plan

Decided 2026-12-25 (maintainer, IETF interop audit & PR review): ✅ enable Moxygen FETCH conformance, add `cloudflare.sh` datagram checks on `moq-relay`, and add baseline regression detection in `runner.py`/`relays.sh` in `0.22.0`, dropping duplicate first-party draft-20/22 runs inside `test/ietf-conformance/` (rejected: duplicating `interop --versions ietf` inside `test/ietf-conformance/`; expanding scope to `moq-transport-23`).

Steps:

1. **Enable supported Moxygen FETCH conformance cases (`test/ietf-conformance/`)**:
   - Remove `SKIP_FETCH=1` in `test/ietf-conformance/run.sh:91` and instead filter only the explicitly out-of-scope FETCH cases (descending ranges, relative group counts `> 1`, nonzero subgroups) in `test/ietf-conformance/prepare.py`, keeping all supported ascending/single-group FETCH conformance cases active against both single-relay and two-relay cluster topologies on Moxygen draft-18.
   - Update `test/ietf-conformance/selection.test.py` to assert the exact FETCH exclusion list so upstream suite changes fail loud rather than silently skipping cases.
2. **Symmetric Cloudflare datagram coverage (`test/smoke/cloudflare.sh`)**:
   - Add a datagram publish/subscribe check through `moq-relay` in `test/smoke/cloudflare.sh:258-266` matching the existing datagram check through Cloudflare's relay (scoped to Object ID 0 per group, matching `moq-net`'s datagram model).
3. **Baseline regression detection in `moq-interop-runner` and public relays (`test/smoke/runner.py`, `test/smoke/relays.sh`, `test/smoke/runner.test.py`)**:
   - Add a small checked-in baseline manifest (e.g. `test/smoke/interop-baseline.json`) listing the known-green `(client, relay, mode)` cells verified in [audit-interop](/quest/0.24/audit-interop.md) (updated as part of weekly audits).
   - In `test/smoke/runner.py`, classify failures into: (a) `REQUIRED` (`moq-dev-*` vs `moq-dev-rs`) -> hard exit failure as today; (b) `REGRESSION` (previously green baseline cell ran and returned `fail`/`timeout` while its image was reachable) -> distinct `::error::` annotation and optional `--strict-baseline` / non-zero summary flag; (c) `UNAVAILABLE` (image pull failed or local-build-only) -> distinct `::warning::` so registry drift is never silently lumped with passes.
   - Apply the same baseline vs unreachable-endpoint separation in `test/smoke/relays.sh` JSON output and HTML report (`test/smoke/report/`), surfacing newly regressed cells prominently at the top of the report.
   - Add unit tests in `test/smoke/runner.test.py` covering baseline pass, baseline regression, and unreachable image classification.
4. **Verification**:
   - Run `python3 test/smoke/runner.test.py`, `python3 test/ietf-conformance/selection.test.py`, `just test ietf-conformance`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Add ascending multi-group FETCH and TRACK_STATUS fallback in @moq/net IETF](/quest/0.22.0/js-net-ietf-parity.md) - sibling IETF interop parity fix
- [Interop audit](/quest/0.24/audit-interop.md) - maintains the weekly third-party interop baseline
