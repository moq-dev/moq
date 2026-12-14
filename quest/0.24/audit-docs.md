# [M] Audit the docs

## Goal

All repository docs outside `quest/` (guides, READMEs, runbooks, the docs site, comments, snippets, and export doc comments; agent instructions belong to [audit-instructions](/quest/0.22.x/audit-instructions.md)) match the code. Check untouched pages claim by claim, especially tables and lists of packages, features, platforms, or options (point to source instead of repeating them); verify CLI examples with `--help`, option names, and snippet builds; verify local links and external URLs (GET with a browser user agent, registries via API); run missing-docs lints where builds don't; and check feature and doc parity across languages and bindings. Read deployed systems and external services only. Fix errors in this PR and record the audited commit as the next run's baseline. Run per [Recurring audits](/quest/README.md).

## Plan

Baseline: 2026-12-14 at [`e5c8690e6a`](https://github.com/moq-dev/moq/commit/e5c8690e6ac1d9cc9e4c7b47e12945e911e97a58). Previous run: [moq-dev/moq#11818](https://github.com/moq-dev/moq/pull/11818). Follow `doc/AGENTS.md` for what belongs in `doc/`. The site deploys from `release`, so compare registry and site links against what shipped there.

### Check first

- Walk commits since the baseline, including changes to defaults, feature flags and supported versions. Check untouched guides against the implementation, especially distribution, troubleshooting, MSF and package indexes. At this baseline lite-07 is the default and lite-08-wip is opt-in. Keep historical migration advice separate from current examples.
- Rust: find published libraries without `#![warn(missing_docs)]` and run `cargo rustdoc -p <crate> --lib --all-features -- -W missing_docs`. On Linux, `kongest`, `kuic-sock`, `moq-audio` and `moq-video` had zero. `qmux@0.8.0` had six before the fixes in the previous run. Qualify the version to avoid the older dev-dependency. `moq-gst` had three distinct diagnostics from `gst::plugin_define!`, five including duplicates.
- JS: TypeDoc fails on warnings but permits undocumented exports. Check the public declarations in `js/*/src/` beyond index re-exports. The previous run found 605 properties and seven methods without comments among 2,812 declarations reached through the published entrypoints. See [JS API documentation](/quest/0.22.x/js-api-docs.md) for how to count.
- GET external URLs in `doc/` and READMEs with a browser User-Agent. Check crates via `crates.io/api/v1/crates/<name>` and npm via `registry.npmjs.org/<pkg>`. A reserved name like `@moq/video` at 0.0.0 does not establish publication of the workspace package. Verify GitHub source paths against the checkout and check fragments against rendered headings.
- Parse shell examples from `doc/`, `README.md` and `rs/moq-cli/README.md` with `--help` appended, including the CLI's capture, play and transcode features. Compare `doc/bin/gstreamer.md` with `gst-inspect-1.0 moqsink`, `gst-inspect-1.0 moqsrc` and the pad definitions in `rs/moq-gst`.
- Cross-Package Sync: check new features against Rust, JS, `moq-ffi`, the wrappers and libmoq. Compile guide and README examples, including the non-exhaustive Rust gateway requests and the Deno WebSocket upgrade.

## Role

- advice

## Scheduled

- 2026-12-21 - one week after the 2026-12-14 audit

## Required

- [Cycle cut](/quest/0.24/cycle-cut.md) - audit the next cycle
