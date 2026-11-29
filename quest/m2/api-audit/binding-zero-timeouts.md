# [S] Spell "no timeout" without zero in moq-ffi and moq-gst

## Goal

`moq-ffi` and `moq-gst` stop encoding "off" or "derive it" as a zero duration, matching `moq-tokio`, which now refuses those zeros and spells "off" as `none` (`cli::Bound::NONE`) and "derive it" as unset, while leaving retiring `libmoq` unchanged.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan` relitigation): ✅ land `moq-ffi` (plus dead `MoqError::Reject` removal) and `moq-gst` in `m2` before `0.22.0`, and skip `libmoq` so the retiring C ABI avoids unnecessary churn before `moq-c` replaces it (rejected: also breaking `libmoq`; deferring to `m3`).

`moq-tokio` made the change in [moq-dev/moq#9931](https://github.com/moq-dev/moq/pull/9931), whose adapters map each binding's zero onto the new spellings so binding behavior is unchanged until this lands:

- `rs/moq-ffi/src/session.rs`: `MoqClientConfig.timeout` (0 waits forever), `MoqQuicConfig.idle_timeout` (0 turns it off), and `MoqQuicConfig.ping_interval` (0 derives it); `moq_client_defaults` exports an off idle timeout as zero. Give each "off" an explicit form (a separate boolean or enum field) and refuse zero, updating every language wrapper together.
- `rs/moq-gst/src/connection.rs`: the `quic-idle-timeout` and `quic-ping-interval` properties document 0 as off and derived; GStreamer properties need a value, so keep 0 there only if a separate boolean property is worse, and document the choice.
- `rs/moq-ffi/src/error.rs`: `MoqError::Reject` is no longer produced, since `moq_tokio::server::Request::reject` cannot fail; delete it with the wrappers' mappings.
- Leave `rs/libmoq/src/{api.rs,client.rs}` adapters as-is.

Public API: breaking in `moq-ffi` (every wrapper) and `moq-gst` properties. Wire: none.
