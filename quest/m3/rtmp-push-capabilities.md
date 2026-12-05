# [S] Select a compatible rendition on moq-rtmp push using server capabilities

## Goal

`moq-rtmp` `Client::publish` (`moq export rtmp --connect`) reads the RTMP server's advertised codec capabilities from `ConnectionRequestAccepted` and selects a compatible rendition via `play_selection`, failing loudly if none matches instead of pushing unplayable E-RTMP codecs to classic FLV ingests.

Non-goals: changing public `moq-rtmp` CLI flags or RTMP wire formats.

## Plan

Tracked in [moq-dev/moq#10312](https://github.com/moq-dev/moq/issues/10312).

Today `Client::with_stream_config` (`rs/moq-rtmp/src/dial.rs`) matches unit `ClientSessionEvent::ConnectionRequestAccepted`, and `Client::publish` constructs `FlvExport::new(source, catalog)` with no codec selection, unlike `Play::accept` (`rs/moq-rtmp/src/server.rs`), which filters via `play_selection(&catalog, &self.capabilities)`.

Steps:
- Bump `kodecs-rtmp` once `moq-dev/kodecs#41` publishes server capability fields on `ConnectionRequestAccepted`.
- Store the negotiated server capabilities (`None` = classic FLV codecs H.264 + AAC/MP3; `Some` = explicit E-RTMP allow-list) and run `play_selection` in `Client::publish`, returning an error if no compatible rendition exists.
- Add tests covering classic FLV server selection from a multi-rendition (AV1 + H.264) broadcast, E-RTMP server selection, and loud failure when no rendition matches.

Public API: none. Wire: none.

## Waiting

- moq-dev/kodecs: publish `kodecs-rtmp` carrying server capabilities on `ConnectionRequestAccepted` (`moq-dev/kodecs#41`) on crates.io; check with `cargo info kodecs-rtmp`.

## Closes

- [#10312](https://github.com/moq-dev/moq/issues/10312)
