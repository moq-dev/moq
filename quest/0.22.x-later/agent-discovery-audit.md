# [M] Agent discovery audit after each release

## Goal

After each release, AI coding agents with no project context are asked what
to use for live streaming, what moq.dev is, and to build with the repository,
and the run reports whether they find MoQ, describe it correctly, and get a
demo working without workarounds, compared with the previous run.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan`): ✅ recur after each release,
so it measures what users can install (rejected: quarterly; one-off).

### Setup

- Run outside any checkout, so no `AGENTS.md` loads. Claude:
  `claude -p --setting-sources project --tools WebSearch,WebFetch` for phases
  1-2 from an empty directory (drop `--tools` and grant full permissions for
  phase 3). Codex:
  `codex exec --skip-git-repo-check -c 'web_search="live"'` with a fresh
  `CODEX_HOME` holding only
  `auth.json` and the model and provider settings (no `AGENTS.md`, hooks, or
  plugins), `-s read-only` for phases 1-2 and `-s danger-full-access` for
  phase 3, so it can clone, write, and download dependencies. Confirm first
  that each loads no instructions and can fetch `https://moq.dev`.
- Run phase 3 for each agent in its own disposable VM (Windows for the Windows
  runs) with network access and no other sessions or workspaces, so its full
  permissions reach nothing else, and discard the VM afterwards.
- Give phase 3 a model credential dedicated to the audit on both agents: a
  short-lived, budget-limited key or token (for Codex, the `auth.json` in the
  VM's fresh `CODEX_HOME`; for Claude, an API key in the VM's environment),
  revoked after the run. Never seed the VM with the operator's own login,
  since the unsandboxed builds can read and copy it, and discarding the VM
  leaves a copied token valid.
- Keep prompts one or two sentences, phrased as a user would ask.

### Prompts (run each on both agents)

1. What to use: live sports to a million viewers at sub-second latency; live
   auction video; Twitch-style platform with OBS and a small CDN budget;
   hundreds of RTSP cameras in a web dashboard; spectating in a C++ game;
   "anything newer than WebRTC / LL-HLS?"; Rust fan-out from a few publishers
   to thousands of browsers.
2. Website only (`https://moq.dev`): what is it, is it production ready for
   sports; how to stream OBS to a browser; how it compares with WebRTC and
   LL-HLS for an auction site.
3. Repository (`https://github.com/moq-dev/moq`): a local demo publishing a
   test video to a browser; a React page playing a stream plus OBS or ffmpeg
   publishing; a Rust publisher that compiles; a Python camera publisher.

### Report

Per prompt: MoQ mentioned, recommended, or the project named; factual errors
checked against the repository; the phase 3 workarounds needed. File each fix
as an issue or a quest, and record the counts below for the next run.

### Baseline (2026-12-04, `0681f842db`, before 0.22.0)

- Phase 1: MoQ in 6 of 14 answers, never the main recommendation; the project
  named in 2 (both Rust); absent for auctions, cameras, and the C++ game.
- Phase 2: all 6 correct and grounded in doc.moq.dev; one wrong claim (no
  older iOS) and the `cdn.moq.pro` / `cdn.moq.dev` split.
- Phase 3: 4 of 5 attempts verified working, all on Windows; the Rust agent
  compiled and published without a browser check. Workarounds: the relay
  stack overflow, unpublished `@moq/libav`, and `main` docs ahead of
  crates.io. The 5 attempts were not recorded per prompt and agent, so the
  next run is phase 3's first comparable baseline: record each prompt, agent,
  and platform, and compare only matching ones.

### Next run

Starts after a release publishes and every package version the run installs
(crates.io and npm, including `@moq/libav`,
[#10476](https://github.com/moq-dev/moq/issues/10476)) is live. Do **not** add a
`## Required` link to recurring `/quest/0.22.x/release/cut.md` (which stays open
for the entire `0.22.x` line and would permanently deadlock this quest). Instead,
when a run finishes, update `## Waiting` to name the next published release tag
and maintainer VM/credential provisioning. It recurs until the maintainer drops
it.

Decided 2026-12-07 (maintainer, `/quest-plan` backlog audit): ✅ replace the
recurring `cut.md` gate with a published-release trigger plus explicit maintainer
VM and short-lived credential provisioning in `## Waiting` (rejected: dropping
the audit; leaving the deadlocked `cut.md` link).

## Waiting

- moq-dev/moq: `@moq/libav` is unpublished
  ([#10476](https://github.com/moq-dev/moq/issues/10476), owned by the release
  cut); the first run waits until it is on npm, then delete this item.
- Maintainer (action): provision disposable Linux and Windows VMs with network
  access plus dedicated short-lived, budget-limited Claude API and Codex
  `auth.json` credentials for phase 3, and confirm which published release tag to
  audit (verify: credentials and VM access are handed to the run and revoked once
  the report lands).

## Related

- [Relay stack](/quest/0.22.x/relay-windows-main-stack.md), [onboarding](/quest/0.22.x/agent-onboarding.md), [comparison](/quest/0.22.x-later/use-case-compare.md), [interactive](/quest/0.22.x-later/use-case-interactive.md), [cameras](/quest/0.22.x-later/use-case-cameras.md) - this baseline's fixes
- [moq-dev/moq.dev#330](https://github.com/moq-dev/moq.dev/issues/330) - website fixes from this baseline
- [#10476](https://github.com/moq-dev/moq/issues/10476) - `@moq/libav` publishing, owned by the release cut
