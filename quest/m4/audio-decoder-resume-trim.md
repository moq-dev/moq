# [M] Move rendition-switch audio resume trim into moq-audio and bindings

## Goal

Move rendition-switch audio resume trimming into `moq-audio`'s decoder (keyed on publisher identity so sibling broadcast restarts are never trimmed), expose the option through `moq-ffi` and every language binding under mirrored names, and remove the duplicate per-player trim from `moq play`. The OBS plugin in [moq-dev/obs](https://github.com/moq-dev/obs) drops its own trim once it bumps to the release carrying this.

## Plan

- Follow-up to [moq-dev/moq#10588](https://github.com/moq-dev/moq/pull/10588), which added separate trims in `moq play` and OBS without expanding `moq-ffi` public API.
- Requirement from [moq-dev/moq#10588](https://github.com/moq-dev/moq/pull/10588#issuecomment-7422543319): trim only when the replacement rendition provably continues the retired rendition's timeline (same publisher, not just the same broadcast path), so a sibling broadcast (`broadcast: ./other`) restarting its publisher never drops its opening seconds as a replay.
- Add the resume option to `moq-audio`'s decoder `Options`, expose it in `moq-ffi` and all retained language wrappers (C, C++, Go, Python, Swift, Kotlin), and delete the ad-hoc trims in `moq play` and OBS.

## Closes

- [#10629](https://github.com/moq-dev/moq/issues/10629)
