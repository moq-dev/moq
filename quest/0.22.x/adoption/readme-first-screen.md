# [S] Overhaul README first screen and zero-build Quick Start

## Goal

Rebuild `README.md` (and fix the zero-build snippet in `doc/lib/js/index.md`) so a skeptical Rust, TypeScript, or media engineer sees working code, honest protocol trade-offs, reproducible benchmark proof, and a runnable Quick Start in the first 30 seconds without installing Nix.

Non-goals: removing the existing contributing joke at `README.md:159`, or changing public APIs/CLI flags.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` adoption audit): ✅ keep the existing contributing joke (`"LLM-generated PRs only please..."`), reorder `Try It Live` to lead with `<moq-watch>`/`<moq-publish>` and `hang.live` ahead of CARLA/MoQ Boy, and add above-the-fold code, an honest protocol comparison table, and reproducible benchmark proof (rejected: moving humor to `CONTRIBUTING.md`; keeping existing demo order).

Updated 2026-12-25 (maintainer, `/quest-plan` backlog reconciliation): ✅ own all root `README.md` edits here (absorbing the `For LLMs & Coding Agents` `/llms-{rs,js,ops,drafts}.txt` links and `skills add` URL reconciliation from [llms-bundles-and-skill](/quest/0.22.x/cold-start-docs/llms-bundles-and-skill.md)) so both quests do not edit root `README.md` concurrently.

Steps:

1. **Badge strip & above-the-fold hero (`README.md`)**:
   - Standardize badges to include `crates.io`, `docs.rs`, `npm`, `PyPI (moq-rs)`, `Docker`, `Benchmarks` (`https://git.moq.dev/bench/`), `Discord`, and `License`.
2. **Try It in 10 Seconds (Zero Setup)**:
   - Include a copy-pasteable zero-build `<moq-watch>` HTML snippet using `https://esm.sh/@moq/watch/element` targeting `https://cdn.moq.dev/demo` + `bbb.hang` (where Big Buck Bunny is actually published, matching `doc/bin/gstreamer.md:19`), and update `doc/lib/js/index.md:31-45` to the same working `/demo` URL for watching `bbb.hang` and `/anon` for publishing.
   - Reorder `Try It Live` to lead with `Watch` & `Publish` and `hang.live`, followed by `MoQ Boy` and `CARLA Teleoperation`.
   - Follow `curl -fsSL https://moq.sh | sh` immediately with a command that works in the *prebuilt* binary (do not advertise opt-in-only `moq import capture` as if prebuilt in the top bullets without qualification). Move `nix develop -c just` to `Contributing`, and keep Quick Start focused on zero-Nix paths (`esm.sh`, `moq.sh`, Docker).
3. **Why MoQ? (Honest Protocol Comparison Table)**:
   - Add a tight comparison table covering `MoQ`, `WebRTC / LiveKit`, `LL-HLS / DASH`, `RTMP / SRT`, and `WebSockets` across latency, fan-out/scale, congestion behavior, infra/NAT/proxies, browser/Safari & DRM reality (explicitly noting Safari/iOS WebSocket fallback, Safari 16.4+ WebCodecs or `moq export hls`, no commercial DRM player, and no L7 HTTP reverse proxy in front of `moq-relay`), and incremental gateway bridges.
4. **Measured Performance (Reproducible)**:
   - Add a 4-row table citing only verified measurements from `bench/cc-sim/README.md`, `.github/release-perf.md` (or `bench/history/release-perf.md`), `bench/browser/page/media.ts`, and `sh/size/bundles.ts`, each with exact test conditions and a reproduction command + link to `https://git.moq.dev/bench/`. Respect open [moq-dev/moq#13929](https://github.com/moq-dev/moq/issues/13929) by stating exact `bench/cc-sim` scenario conditions on KBR step-down rows.
5. **Code in 30 Seconds**:
   - Add minimal, CI-verified snippets (checked via `doc/lib/snippets/check.py` where applicable) for HTML `<moq-watch>`, TypeScript `@moq/room` or `@moq/net`, and Rust `moq-tokio` + `moq-net`.
6. **Update `For LLMs & Coding Agents` and preserve Contributing tone (`README.md`)**:
   - In `For LLMs & Coding Agents`, list `/llms-rs.txt`, `/llms-js.txt`, `/llms-ops.txt`, and `/llms-drafts.txt` (coordinated with [llms-bundles-and-skill](/quest/0.22.x/cold-start-docs/llms-bundles-and-skill.md)) and reconcile `README.md:127`'s `skills add` URL (`moq-dev/moq`) with `doc/setup/agent.md:30` and `doc/public/setup/agent/prompt.md:10` (`https://doc.moq.dev`).
   - Keep the existing Contributing tone at `README.md:159` intact; verify markdown lint and `just ci`.

Public API: none. Wire: none.

## Related

- [llms-bundles-and-skill](/quest/0.22.x/cold-start-docs/llms-bundles-and-skill.md) - generates the `/llms-{rs,js,ops,drafts}.txt` endpoints and updates `doc/setup/agent.md` and `skills/moq/SKILL.md`
- [web-latency-lab-and-compose](/quest/0.22.x/adoption/web-latency-lab-and-compose.md) - adds `demo/compose.yml` and `lab.html` links
- [cli-terminal-play-and-testsrc](/quest/0.22.x/adoption/cli-terminal-play-and-testsrc.md) - enables terminal playback and `import testsrc` in the prebuilt CLI quickstart
- [public-benchmark-scorecard](/quest/0.22.x/adoption/public-benchmark-scorecard.md) - adds `doc/benchmarks.md` and `git.moq.dev/bench/` Headline Scorecard
- [incumbent-migration-guides](/quest/0.22.x/adoption/incumbent-migration-guides.md) - adds `doc/migrate/` links
