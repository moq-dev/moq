# [M] Generate scoped llms-*.txt bundles with TS signature summary and upgrade SKILL.md

## Goal

Reduce cold-start LLM context bloat and legacy-name hallucinations by generating focused documentation bundles (`/llms-rs.txt`, `/llms-js.txt` with a compact TypeScript public-signature summary, `/llms-ops.txt`, and `/llms-drafts.txt`), excluding raw `drafts/` from `/llms-full.txt`, prepending a task decision tree and "Do NOT use" legacy-name map to `/llms.txt`, and upgrading `skills/moq/SKILL.md` and `doc/setup/agent.md` to route agents directly to the right bundle and top guardrails.

Non-goals: rewriting individual `doc/lib/*` reference pages (owned by [docs-and-api-examples](/quest/0.22.x/cold-start-docs/docs-and-api-examples.md)); editing root `README.md` (owned exclusively by [readme-first-screen](/quest/0.22.x/adoption/readme-first-screen.md)); duplicating `moq-dev/moq.dev#330`; or changing `doc/` HTML navigation beyond listing the new `/llms-*.txt` endpoints in `doc/setup/agent.md`.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` cold-start LLM doc audit): ✅ generate scoped `/llms-{rs,js,ops,drafts}.txt` bundles with a compact TypeScript signature extract in `/llms-js.txt`, drop raw `drafts/` from `/llms-full.txt`, prepend a decision tree and "Do NOT use" legacy-name map to `/llms.txt`, and upgrade `skills/moq/SKILL.md` (rejected: router-only edits without per-language bundles; leaving `llms.ts` and `SKILL.md` unchanged).

Updated 2026-12-25 (maintainer, `/quest-plan` backlog reconciliation): ✅ move root `README.md` edits (`For LLMs & Coding Agents` `/llms-*.txt` links and `README.md:127`'s `skills add` URL) to [readme-first-screen](/quest/0.22.x/adoption/readme-first-screen.md), keeping `skills/moq/SKILL.md` and `doc/setup/agent.md` here so the two quests do not conflict on root `README.md`.

Steps:

1. **Generate a compact TypeScript public-signature summary in `doc/.vitepress/api/index.ts`**:
   - During the existing TypeDoc conversion pass (reusing the `ProjectReflection` already built and cached under `node_modules/.cache/moq-models`), emit a concise Markdown summary (for example `doc/lib/js/api/summary.md`, kept out of VitePress HTML routes and sidebar) listing each published `@moq/*` entrypoint's exported classes, key constructor `Props` interfaces, and primary method signatures with one-line doc summaries, omitting inherited DOM members, `@internal` symbols, and verbose TypeDoc parameter tables.
2. **Add scoped bundles and router header in `doc/.vitepress/llms.ts`**:
   - Prepend a compact **Start Here (Decision Tree)**, **Scoped Bundles** index, and **Retired / Wrong Names (Do NOT Use)** map (`moq-lite` crate / `@moq/lite` → `moq-net` + `moq-tokio` / `@moq/net`; `moq-native` → `moq-tokio`; `moq-token` → `moq-auth`; `moq-karp` → `hang` + `moq-mux`; `moq-rtc` → `moq-webrtc`; `moq-sock` → `kuic-sock`; `moq-pattern` / `@moq/pattern` → `moq_net::{Prefix, Prefixes}` / `@moq/net/prefix`; `moq-flate` / `@moq/flate` → `track::Info::compression`; `moq-loc` / `@moq/loc` → `moq-mux` / `@moq/hang`; `web-transport` / `web-transport-quinn` / `noq` / `@fails-components/webtransport` → `moq-tokio` / `@moq/web-transport`) to `llms.txt` and `index.md` ahead of the TOC.
   - Exclude `draft/` pages (~320 KB of raw wire specs) from `llms-full.txt`; keep their individual `/draft/*.md` twins and bundle them into `/llms-drafts.txt`.
   - Emit three task-scoped bundles dynamically from the rendered pages:
     - `/llms-rs.txt`: core concepts (`concept/moq-lite.md`, `concept/hang.md`, `concept/identity.md`, `concept/time-addressing.md`), `guide/{auth,media}.md`, and every `lib/rs/*.md` page (picking up `lib/rs/moq-tokio.md` automatically once added).
     - `/llms-js.txt`: the same core concepts and guides, every `lib/js/*.md` page (excluding verbose `lib/js/api/*.md`), plus the compact TypeScript public-signature summary generated in step 1.
     - `/llms-ops.txt`: `setup/{install,hosting,prod,redundancy,troubleshooting,upgrade}.md`, `guide/{auth,media}.md`, and `bin/**/*.md`.
   - Ensure `doc/worker.ts` serves `/llms-*.txt` with the same `text/plain` caching headers as `/llms.txt` and `/llms-full.txt`.
3. **Upgrade `skills/moq/SKILL.md` and update `doc/setup/agent.md`**:
   - Keep `skills/moq/SKILL.md` concise per `quest guide prompting`: route agents to `/llms-rs.txt`, `/llms-js.txt`, or `/llms-ops.txt` before `llms-full.txt`; add the compact layer decision tree; and list the high-leverage "Do NOT" guardrails (retired package names, `0.22.x` `--features async`, `with_publisher(&origin)` / `publish: origin.consume()` vs `with_subscriber(origin)` / `consume: origin` inversion, hidden-then-announce route lifecycle and holding `Route` / `track::Finished` / `Session`, `finish_at` before opening the next group, live-only `max_age = 0` and descending `Range::ALL` defaults, `tokens` array/`Signal` instead of `?jwt=` and `el.connection` on web components, `retry()` + single-group error recovery instead of error-variant matching, `Snapshot.Consumer` vs `Stream`/`Window` track argument + `next(track, Time.Timestamp.now())`, monotonic `Timestamp.now()`, and `Room.Local.enabled` defaulting to `false`).
   - Update `doc/setup/agent.md` to list `/llms-rs.txt`, `/llms-js.txt`, `/llms-ops.txt`, and `/llms-drafts.txt` (root `README.md` links and `skills add` URL reconciliation are owned by [readme-first-screen](/quest/0.22.x/adoption/readme-first-screen.md)).
4. **Verify**: extend `doc/.vitepress/llms.test.ts`, `doc/.vitepress/api/index.test.ts`, `doc/.vitepress/skill.test.ts`, and `doc/.vitepress/worker.test.ts` to assert scoped bundle contents, excluded drafts in `llms-full.txt`, compact TS summary output, and router headers; run `just doc build` and `just ci`.

Public API: none. Wire: none.

## Related

- [Overhaul README first screen and zero-build Quick Start](/quest/0.22.x/adoption/readme-first-screen.md) - owns updating root `README.md` with the new `/llms-*.txt` links and `skills add` URL
- [Fix doc contradictions, add moq-tokio guide and crate READMEs, add entrypoint doc examples, and mark Session must_use](/quest/0.22.x/cold-start-docs/docs-and-api-examples.md) - adds `doc/lib/rs/moq-tokio.md`, which `/llms-rs.txt` picks up automatically
- [Repair and CI-execute canonical Rust and TypeScript examples](/quest/0.22.x/cold-start-docs/canonical-examples.md) - pairs with the skill and bundles
- [Retired package names point at their replacements](/quest/0.22.0/release/retired-names.md) - authoritative list of retired crate and npm names
- [Add sh/docs-links.py, fix stale crate/site docs, split kuic FORK.md, and retire stale .github/ audits](/quest/0.22.x/agent-prose/docs-links-and-cleanup.md) - sibling doc cleanup
