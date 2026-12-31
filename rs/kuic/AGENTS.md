`kuic` is MoQ's sans-IO QUIC state machine, a hard fork of quinn-proto. Upstream quinn ports and advisory triage live in `README.md` (git history records local changes).

# Performance

Any change under `src/`, to kuic's dependencies (`Cargo.toml` / `Cargo.lock`), or to a workspace crate kuic runs per packet (`kio`, `kongest`) must be instruction-counted before merge via `just bench-kuic count` on an x86-64 Linux host (`bench/kuic/README.md` has the details). Test-, bench-, simulator-, or doc-only changes skip it and say so.

- **Report and attribute rises:** paste the `just bench-kuic count` table under `## Validation`, name the functions behind any increase in instructions or memory, and remove avoidable causes (`#[inline(always)]` often regresses sibling benches). An explained rise never blocks a merge and extensions are never held to fixed budgets; invalid runs or moved control rows still fail.
- **No per-PR hardware benchmark:** hardware counters, swole timing, and paired relay rounds run pre-release (`RELEASE.md`), not per PR.
- **Layout:** when changing what a connection holds, measure both production and test layouts with the command in `README.md` under Routes.
