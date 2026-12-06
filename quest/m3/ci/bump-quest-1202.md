# [XS] Bump quest flake input past kixel-ai/quest#1202

## Goal

`flake.lock`'s `quest` input includes [kixel-ai/quest#1202](https://github.com/kixel-ai/quest/pull/1202) (`45a42e5acbcc012754dc222df4a1b0f4c8991955`), so `quest review` Codex seats use the custom `model_provider` gateway configured in `$CODEX_HOME/config.toml` without needing per-run `OPENAI_BASE_URL` or `CODEX_API_KEY` overrides.

Non-goals: updating unrelated flake inputs.

## Plan

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10280](https://github.com/moq-dev/moq/issues/10280)): ✅ plan as an `[XS]` pin bump in `m3/ci/` so it unblocks Codex review seats immediately without gating `0.22.0`.

Verified on `HEAD`: [kixel-ai/quest#1202](https://github.com/kixel-ai/quest/pull/1202) is merged on `kixel-ai/quest` `main` (`45a42e5a`), and `flake.lock` (`7f7bdef4`) is 11 commits behind it.

Steps:
- Run `nix flake update quest` (updating only the `quest` input).
- Run `quest check` and `just ci`.
- Confirm a `quest review` Codex seat reaches the configured gateway with neither `OPENAI_BASE_URL` nor `CODEX_API_KEY` set in the environment.

Public API: none. Wire: none.

## Closes

- [#10280](https://github.com/moq-dev/moq/issues/10280)
