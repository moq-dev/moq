# [XS] Add Controller::name and clean lab probe hooks in kongest 0.2.0

## Goal

During the `0.23.0` `kuic` group bump (`kongest 0.2.0`), add `fn name(&self) -> &'static str` (defaulting to `"custom"`, overridden by built-in controllers to match `[quic] congestion_control` keys: `"kbr"`, `"bbr"`, `"cubic"`, `"unlimited"`, plus `lab` `"gcc"` and `"scream"`) on `kongest::Controller` and clean up `lab`-only probe hooks so [report-congestion-controller](/quest/0.24/report-congestion-controller.md) and future controller work build on a clean `kongest 0.2.0` trait surface.

Non-goals: wiring `congestion_control` through `kuic`/`moq-net`/`moq-relay`/`moq-cli` stats (owned by `/quest/0.24/report-congestion-controller.md`) or changing congestion control math.

## Plan

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ land `Controller::name(&self) -> &'static str` and clean `lab` probe hooks inside `kongest 0.2.0` while the `kuic` group is already taking a breaking `0.2.0` bump (rejected: leaving `lab` probe quirks across the `0.2.0` cut).

Steps:

1. Add `fn name(&self) -> &'static str { "custom" }` to `kongest::Controller` (`rs/kongest/src/lib.rs`) and override it on `Bbr3` (`"kbr"` vs `"bbr"`), `Cubic` (`"cubic"`), `Unlimited` (`"unlimited"`), and `#[cfg(feature = "lab")]` `Gcc` (`"gcc"`) / `Scream` (`"scream"`).
2. Audit `#[cfg(feature = "lab")]` probe/diagnostic hooks on `kongest` controllers and remove or consolidate any ad-hoc hooks that shouldn't ship in `0.2.0`.
3. Add unit tests verifying each built-in controller's `name()` and custom default `"custom"`. Run `just check` and `just rs features`.

Public API: `kongest 0.2.0` (`Controller::name` and cleaned `lab` probe surface). Wire: none.

## Related

- [Report active QUIC congestion controller in session stats and CLI metrics](/quest/0.24/report-congestion-controller.md) - consumes `Controller::name()` across `kuic`, `moq-net`, `moq-relay`, and `moq-cli`
