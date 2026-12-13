# [XS] Fix missing unzip in .github/actions/just on Windows

## Goal

`.github/actions/just` installs `just` cleanly on GitHub-hosted Windows runners so all six Windows Nightly build jobs (`platform / Windows`, `libmoq`, `moq-cli`, `moq-relay`, `Release FFI / Shared moq-ffi`, `Release FFI / C++ native input`) and their downstream Go/Kotlin FFI packaging jobs pass.

## Plan

Culprit: [moq-dev/moq#11379](https://github.com/moq-dev/moq/pull/11379) bumped `taiki-e/install-action` to `v2.90.14` in `.github/actions/just/action.yml:14`.

Evidence from Nightly [49036477014](https://github.com/moq-dev/moq/actions/runs/49036477014) (`c75d6e17d4`, 8 failed jobs):

```
##[warning]install-action: this action requires unzip to install just
D:\a\_actions\taiki-e\install-action\b5eb9569a29786d1a546d194cfecdb4cb75a3814\main.sh: line 219: unzip: command not found
```

Fix `.github/actions/just/action.yml` on Windows so `just@1.58.0` installs without relying on an absent `unzip` binary (for example, ensuring a working extraction tool or PowerShell `Expand-Archive` / `7z` / `tar` path, or installing/pinning `just` via a method that works on GitHub's `windows-latest` image without `unzip` on Git Bash's PATH), keeping checksum verification intact and keeping the existing LF-writing `jq` shim. Verify on a real hosted Windows runner (for example by dispatching `platform.yml` on the branch) and run `just gh check`.

Public API: none. Wire: none.

## Related

- [Add diff-scoped cross-OS action smoke and ARM/release guards to main's merge queue](/quest/0.22.0/ci/queue-shift-left-guards.md) - catches future `.github/actions/**` Windows regressions pre-merge
