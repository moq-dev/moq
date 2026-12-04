# [XS] Rust publishers refuse an in-place text rendition identity change

## Goal

A Rust publisher cannot change a text rendition's `format` or `container` under the same
track name, matching video, audio, and JS `@moq/publish`.

## Plan

`check_identity` (`rs/moq-mux/src/catalog/tracks.rs`) checks only video and audio, and
`TextConfig` (`rs/hang/src/catalog/text/mod.rs`) has no `same_identity`, so `set()` can move a
text track from `vtt` to `utf8` and a viewer may feed retained groups of the old format to
the new parser. JS already treats both as identity (`js/publish/src/publication.ts`
`IDENTITY.text`, [moq-dev/moq#10579](https://github.com/moq-dev/moq/pull/10579)).

Add `TextConfig::same_identity` comparing `format` and `container`, check it in
`check_identity`, and list the text identity fields in the hang catalog draft, the
`Rendition.config` docs, and `rs/moq-mux/MIGRATE.md`'s identity note (which names only video
and audio).

Public API: additive (`hang::catalog::TextConfig::same_identity`). Wire: none.

## Closes

- [#10586](https://github.com/moq-dev/moq/issues/10586)
