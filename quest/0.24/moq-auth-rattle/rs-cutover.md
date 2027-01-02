# [L] Graduate rs/moq-auth authorization core to native Rattle

## Goal

`rs/moq-auth` executes every authorization decision (`Claims`, `Scope`, `Grant`, `Lease`, `Access`, `Rate`, `Refusal` detail/root, `Tier`, `TokenId`, path stripping, and wire/pattern rules) from proven native Rattle (`rattle/moq_auth`) via a std-only zero-`build-dep` `build.rs` invoking `snek rs emit` in Git checkouts, while keeping crypto (`rind`/`rind-jsonwebtoken`), HTTP (`reqwest`/`axum`), and JSON (`serde_json`) hand-written; published `crates.io` tarballs materialize plain `src/generated/*.rs` at release time so downstream Rust consumers and `docs.rs` need no `snek`, Rattle, or network access.

Non-goals: cutting `js/auth` over (handled by the follow-up JS cutover quest) or editing `kixel-ai/rattle2` directly (`rattle2` retires its shadow port once [#13783](https://github.com/moq-dev/moq/issues/13783) closes).

## Plan

Decided 2026-12-25 (maintainer, [#13783](https://github.com/moq-dev/moq/issues/13783)):
- ✅ Allow public Rust API changes in `0.23` (`phase = "breaking"`) where the generated Rattle core prefers a cleaner or more direct shape rather than wrapping it in permanent translation shims (rejected: keeping the Rust public API unchanged behind compatibility adapters).

Decided 2027-01-02 (afk, /quest-afk): fold `publish`/`subscribe`/`push`/`listen` role separation parity into this Rust cutover (keeping [js-cutover.md](/quest/0.24/moq-auth-rattle/js-cutover.md) in parity) and track the borrowed/fallible claim-check API for downstream `never_panics`/`total`/`fallible_allocations` Rattle consumers in [fallible-role-claim-checks.md](/quest/0.24/moq-auth-rattle/fallible-role-claim-checks.md) - `moq-dev/metrics#142` already merged with opaque credentials pending `moq-dev/metrics#109`, so staging both cleanly in `0.24/moq-auth-rattle/` avoids duplicate work against `rattle2`'s retired snapshot (alternatives: pull into `0.23.x`, or close [#15234](https://github.com/moq-dev/moq/issues/15234)).

Steps:
- **Reconcile post-pin drift and `0.23` auth changes:**
  - `kixel-ai/rattle2`'s `snek.toml` pinned `moq.auth` at `e54eebe875009541acfb8c8ca45a0dfe40c4c987`. As of `5f37ac6f4f`, only [moq-dev/moq#13677](https://github.com/moq-dev/moq/pull/13677) (`bab080d09b`) touched `rs/moq-auth`, editing only a doc comment on `Peer::expires` in `rs/moq-auth/src/request.rs` (outside `[oracle.files."moq.auth"]`).
  - Re-diff `e54eebe875..HEAD` across `rs/moq-auth/src/` once the completed `0.23` auth key split and any earlier `0.23` edits (such as `grant-alias-delete` if already landed) are on `main`, updating `rattle/moq_auth` `.rt` sources and proofs to match with zero behavioral regressions, specifically bringing `rattle/moq_auth` to full four-role parity (`publish`, `subscribe`, `push`, `listen`, matching `rs/moq-auth/src/claims.rs:100` and `rs/moq-auth/src/wire.rs`, since the older snapshot represented only `publish` and `subscribe`) and keeping [js-cutover.md](/quest/0.24/moq-auth-rattle/js-cutover.md) aligned.
- **Move `rattle/moq_auth` into `moq` and migrate unique parity vectors:**
  - Copy `rattle/moq_auth/{src,specs,proofs,snek.toml,mir/{program.sha256,interface.txt,sources.sha256}}` into `rattle/moq_auth/` (keeping `deps = ["kio", "paths", "kixel_net", "record"]` and dropping `rattle2`-only `[oracle]` / `parity/auth` bench entries).
  - Migrate any unique regression vectors from `kixel-ai/rattle2`'s `parity/auth/src/inputs.rs` and `rattle/moq_auth/src/{cases,leases}.rt` into permanent `rs/moq-auth` tests (and `rs/moq-auth/tests/corpus.json` where shared with JS).
- **Replace hand-written decision logic with zero-`build-dep` `build.rs`:**
  - Add the canonical std-only `rs/moq-auth/build.rs` (zero `[build-dependencies]`): if `src/generated/lib.rs` exists in `CARGO_MANIFEST_DIR` (published `.crate` tarball or `docs.rs`), emit `cargo::rustc-cfg=rattle_packaged` and exit; otherwise register `cargo::rerun-if-changed` on `../../rattle/moq_auth/{snek.toml,mir/program.sha256,mir/interface.txt}` and invoke `snek rs emit moq_auth --out $OUT_DIR/generated [--size]` (passing `--size` when `OPT_LEVEL` is `s` or `z`). `.gitignore` `rs/moq-auth/src/generated/`.
  - Route `rs/moq-auth/src/{access,claims,error,grant,lease,path,rate,refusal,tier,token_id,wire}.rs` through the generated `moq_auth` core while keeping `key`/`set`/`generate`/`crypto` (`rind`/`rind-jsonwebtoken`), `request`/`client` (`reqwest`), `serve` (`axum`), and `serde` JSON adapters hand-written.
  - Adopt cleaner `0.23` public Rust types/signatures directly where the generated core prefers them, updating workspace callers (`rs/moq-relay`, `rs/moq-cli`, `rs/moq-auth` tests/fuzz/benches), refreshing `rs/moq-auth/MIGRATE.md` for downstream Rust consumers (`moq-dev/moq.pro`, `moq-dev/studio`, `kixel-ai/code`), and marking the PR title `!` if public API breaks.
  - Check whether `rs/moq-auth/verify/path.rs` (Kani proof in `rs/manual.just`) is strictly subsumed by `rattle/paths`'s Rattle proof and remove redundant Kani work if so.
  - Ensure Nix package builds (`nix/`) build `moq-auth` cleanly inside the offline Nix sandbox (materializing `src/generated/` or providing cached MIR + `snek` in the derivation).
- **Self-contained `crates.io` publication:**
  - Wire `snek rs materialize moq_auth` into `rs/manual.just`'s `release` / `.github/workflows/release-rs.yml` ahead of `release-plz` publication so published `.crate` tarballs ship plain `src/generated/*.rs` alongside `.rt`, `specs/`, `proofs/`, and `mir/program.sha256` (excluding test-only case dumps to stay well below `crates.io`'s 10 MiB limit).
  - Run `snek rs verify-package` to verify an unpacked `.crate` tarball passes `cargo check --offline` and `cargo test --offline` with `snek` removed from `PATH` and an empty cache.
- **Trust boundary & verification:**
  - Document in `rs/moq-auth/README.md`, `rs/moq-auth/src/lib.rs`, and `doc/lib/rs/moq-auth.md` that Rattle proves the MIR (64-bit `core`/`alloc`), while `mir2rs`, `rustc`, and downstream tests are tested only.
  - Run `snek prove --check` on Linux (`x86_64` or `aarch64`), upload updated MIR via `snek upload` (`SNEK_R2_*` from `bws`), verify `snek upload --check`, and pass `just ci`, `just rs test -p moq-auth`, `just rs test -p moq-relay`, `just rs test -p moq-cli`, and `snek rs verify-package`.

Public API: potentially breaking in `rs/moq-auth` (`0.23`, allowed per [#13783](https://github.com/moq-dev/moq/issues/13783); mark PR title `!` and document migration in `rs/moq-auth/MIGRATE.md` if public API changes). Wire: none.

## Related

- [Completed `0.23` moq-auth key split](https://github.com/moq-dev/moq/pull/14759) - settles the `SigningKey` / `VerifyingKey` / `VerifyingSet` API and `Event::End` detail shape before cutover
- [Add ML-DSA JWS signing to moq-auth in Rust and JS](/quest/parked/auth-ml-dsa.md) - parked post-quantum crypto surface (crypto stays hand-written outside `rattle/moq_auth`)

- [Graduate moq_auth from rattle2 as native Rattle](https://github.com/moq-dev/moq/issues/13783) - parent graduation issue
- [Stop reading subtree patterns in grants](/quest/0.24/grant-alias-delete.md) - modifies `wire.rs` / `wire.ts` if landed before or after cutover
- [Expose fallible, role-separated claim checks in canonical Rattle moq_auth](/quest/0.24/moq-auth-rattle/fallible-role-claim-checks.md) - follow-up child exposing borrowed/fallible role-separated claim checks
- [#15234](https://github.com/moq-dev/moq/issues/15234) - downstream push/listen role-separation parity folded here; closed by `fallible-role-claim-checks.md`

## Hosts

- linux - proving `rattle/moq_auth` and running `snek rs verify-package` with bwrap-free `snek-v0.3.0` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
