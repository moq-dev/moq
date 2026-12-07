# [XS] Strip CRLF from native jq.exe in sh/ scripts on Windows

## Goal

Shell scripts under `sh/` (starting with `sh/rs/no-fuzz.sh` and `sh/rs/select.sh`) emit LF-only output even with native WinGet `jq.exe` on Windows, so local and SSH `just rs windows --all` runs work identically to CI without failing on `\r` in crate names. Non-goals: requiring a non-default Windows `jq` install.

## Plan

Found while running Windows checks for [moq-dev/moq#10170](https://github.com/moq-dev/moq/pull/10170). [moq-dev/moq#9545](https://github.com/moq-dev/moq/pull/9545) only shimmed `jq --binary` inside `.github/actions/just/action.yml` (CI), leaving local and SSH Windows runs broken across ~25 `jq -r` call sites in `sh/`.

- Fix CRLF handling at the source in `sh/` (passing `--binary` / `-b` or routing `jq` through a shared helper / CR strip) so `sh/rs/no-fuzz.sh`, `sh/rs/select.sh`, and sibling scripts emit LF regardless of native `jq.exe`.
- Add a regression test in `sh/rs/select.test.py` (using a stub `jq` emitting CRLF) proving whole-workspace selection emits clean crate names.
- Remove the CI-only shim from `.github/actions/just/action.yml` if nothing outside `sh/` still depends on it.

Public API: none. Wire: none.

## Closes

- [#10906](https://github.com/moq-dev/moq/issues/10906)
