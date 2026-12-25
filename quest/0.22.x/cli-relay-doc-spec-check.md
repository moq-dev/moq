# [S] Check CLI and relay docs against usage_rs::spec() and HTTP routes

## Goal

Add an automated spec-assertion check (following `sh/rs/stats-docs.py`) that verifies `doc/bin/cli.md`, `doc/bin/relay/{config,http}.md`, `rs/moq-cli/README.md`, and `rs/moq-relay/README.md` against `moq-cli`'s `Cli::spec()`, `moq-relay`'s `Config::spec()`, the runtime constants backing `Option` CLI defaults, and `moq-relay`'s HTTP route table, failing in `just check` / `just ci` when docs cite nonexistent flags, env vars, config keys, or routes, omit documented relay endpoints, or contradict checked defaults.

Non-goals: generating Markdown reference tables from `usage_rs::spec()`, checking external URLs or VitePress builds (owned by `/quest/0.24/audit-docs.md`), or changing CLI flags or relay routes.

## Plan

Decided 2026-12-24 (maintainer, wire parity audit): ✅ add a spec-assertion check (matching `sh/rs/stats-docs.py`) that validates hand-written prose/examples against `usage_rs::spec()` and relay HTTP routes rather than generating reference tables (rejected: generating marker-delimited Markdown tables from `usage_rs::spec()`).

Steps:

1. **Extract live CLI, relay config, and HTTP route specs**:
   - In `rs/moq-cli` and `rs/moq-relay` integration/unit tests (so `usage_rs::spec()` is read directly from the compiled types with zero regex fragility, mirroring `rs/moq-cli/src/complete.rs:504`), collect every declared subcommand, flag (`--...`), env var (`MOQ_*`), config key path, and default value from `Cli::spec()` and `moq_relay::Config::spec()`, plus the relay's registered HTTP routes in `rs/moq-relay/src/web.rs` (`/health`, `/ready`, `/fetch`, `/certificate.sha256`, etc.).
2. **Assert doc accuracy**:
   - Check `doc/bin/cli.md` and `rs/moq-cli/README.md`: every `moq ...` flag (`--foo`) and `MOQ_*` env var cited in prose or shell snippets exists in `Cli::spec()` (for the named subcommand), and any spec-declared defaults match `Cli::spec()`. For `Option` flags whose defaults intentionally live in runtime constants rather than `Cli::spec()` (such as `--max-age`, `--linger`, `--drain-timeout`, and `--listen-timeout`; see `rs/moq-cli/src/args.rs:595,883,3192`), assert the prose default in `doc/bin/cli.md` and `--help` matches the backing Rust default constant directly.
   - Check `doc/bin/relay/config.md`, `doc/bin/relay/http.md`, and `rs/moq-relay/README.md`: every documented `[section]` key, `--flag`, and `MOQ_*` variable exists in `Config::spec()`, and every registered relay HTTP route in `web.rs` is documented in `doc/bin/relay/http.md`.
   - Keep checks fast and deterministic; if implemented as a Rust unit/doc-sync test in `rs/moq-cli` and `rs/moq-relay`, confirm `sh/dispatch.sh` and `quest.toml` run it whenever `doc/bin/` or crate `README.md`s change (or add a thin `sh/rs/cli-docs.py` driver registered in `quest.toml` + `sh/gh/test.txt` and tested with `python3 sh/quest-tasks.test.py`).
3. Run `just ci` and confirm that introducing a bogus flag or omitting a relay route fails the check.

Public API: none. Wire: none.

## Required

- [Align QMux datagrams spec/docs and fix stale CLI --max-age help and relay README](/quest/0.22.0/align-qmux-datagrams-and-cli-docs.md) - fixes the known stale `rs/moq-relay/README.md` and `--max-age` help before enforcing the check

## Related

- [Audit the docs](/quest/0.24/audit-docs.md) - recurring repo-wide doc audit
