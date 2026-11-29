# [S] B2 throttling no longer fails CI jobs

## Goal

A `503 SlowDown` from Backblaze B2 slows a CI job down but doesn't fail it. That covers both buckets: the mbx Rust cache (`mbx-moq-dev`) and the Nix binary cache (`nix-ci-moq-dev`). A key or configuration error still fails the job.

## Plan

Found by the Nightly triage of 2026-11-29.

- **mbx:** in Nightly [46162157084](https://github.com/moq-dev/moq/actions/runs/46162157084), `Tests (rs render-sw)` and `platform / macOS` failed at `.github/actions/rust-cache/action.yml`'s "Check the cache" step. That step fails unless `mbx doctor --json` reports `remote` as `pass:`. mbx retried about 4 times over about 5 s, then reported "503 SlowDown: the store asked to be retried". Every Nightly job probes in the same second, and B2 throttles per account. mbx is [jdx/mr-boxington](https://github.com/jdx/mr-boxington), pinned through `jdx/mr-boxington-action`.
- **Nix cache:** 8 `Cache` workflow pushes on `main` failed between 2026-11-28 20:04 and 2026-11-29 13:24, in `just infra nix push`/`refresh` (`sh/gh/cache.sh`). They hit narinfo GETs that timed out after 15 s and one explicit `SlowDown`. No commit fixed it; the throttling just eased.

Decided 2026-11-29 (maintainer, `/quest-plan`): ✅ a new m0 nightly quest (rejected: folding into [mbx-b2-verify](/quest/m3/ci/mbx-b2-verify.md); dropping it as transient).

Constraints: telling a transient SlowDown apart from an auth failure by matching mbx's detail text breaks AGENTS.md's "never match on errors", and a retry loop around `mbx doctor` is the kind of workaround the rules forbid. Prefer cutting the burst at its source: stagger or share the probe across the fan-out, and cut the publisher's request fan-out (`nix copy --to` and `nix path-info --store` reach B2 directly, bypassing the CI substituter). Ask upstream for a typed throttled verdict in `mbx doctor`, or for longer backoff that honours Retry-After on 503 SlowDown, then bump the pin.

Decided 2026-11-29 (maintainer, `/quest-plan` pick): ✅ the implementer may open an issue or PR on jdx/mr-boxington asking `mbx doctor` to report throttling separately from a bad key, after reading that repository's AI policy and skipping it if the policy bans LLM-written posts (rejected: keeping the fix on our side only). Before posting, search that repository for an existing issue, PR, or discussion ([discussion #950](https://github.com/jdx/mr-boxington/discussions/950) included) and comment there rather than open a duplicate (decided 2026-11-29, maintainer via `/quest-run`; rejected: the maintainer approving each post).

## Related

- [mbx-b2-verify](/quest/m3/ci/mbx-b2-verify.md) - counts SlowDown per Nightly, but doesn't own failures from it
