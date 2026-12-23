# [XS] fMP4 imports prefer the elng language

## Goal

`moq import` of fMP4 publishes a track's `elng` box (ISO/IEC 14496-12
§8.4.6, already BCP-47) as its audio and text `lang`, ahead of the
`mdhd.language` mapping in `rs/moq-mux/src/container/lang.rs`. Precedence for
audio is `with_audio_lang`, then `elng`, then `mdhd`; text skips the override.
An absent or empty `elng` falls back to `mdhd`, and `und` (in either box)
leaves `lang` unset.

## Plan

Bump `mp4-atom` to the release carrying `Mdia::elng` (existing `Mdia` literals
gain `elng: None`), then resolve both `init_text` and `init_audio` in
`rs/moq-mux/src/container/fmp4/import.rs` through one fMP4 language helper.
Test conflicting `elng`/`mdhd` tags, a regional tag (`pt-BR`), `und`, and the
audio override.

## Waiting

- kixelated/mp4-atom: [#285](https://github.com/kixelated/mp4-atom/pull/285) merged and released to crates.io (check `cargo search mp4-atom` shows a version past 0.17.1 with `Mdia::elng`)
