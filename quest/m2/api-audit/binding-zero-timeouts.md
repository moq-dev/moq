# [S] Spell "no timeout" without zero in moq-ffi, libmoq, and moq-gst

## Goal

`moq-ffi`, `libmoq`, and `moq-gst` stop encoding "off" or "derive it" as a zero duration, matching `moq-tokio`, which now refuses those zeros and spells "off" as `none` (`cli::Bound::NONE`) and "derive it" as unset.

## Plan

`moq-tokio` made the change in [moq-dev/moq#9931](https://github.com/moq-dev/moq/pull/9931), whose adapters map each binding's zero onto the new spellings so binding behavior is unchanged until this lands:

- `rs/moq-ffi/src/session.rs`: `MoqClientConfig.timeout` (0 waits forever), `MoqQuicConfig.idle_timeout` (0 turns it off), and `MoqQuicConfig.ping_interval` (0 derives it); `moq_client_defaults` exports an off idle timeout as zero. Give each "off" an explicit form (a separate boolean or enum field) and refuse zero, updating every language wrapper together.
- `rs/libmoq/src/{api.rs,client.rs}`: `connect_timeout_us` (0 waits forever), `quic_idle_timeout_us`, and `quic_ping_interval_us` read and export zero as off and derived; add `*_unlimited` style flags like `backoff_max_unlimited` and refuse zero.
- `rs/moq-gst/src/connection.rs`: the `quic-idle-timeout` and `quic-ping-interval` properties document 0 as off and derived; GStreamer properties need a value, so keep 0 there only if a separate boolean property is worse, and document the choice.
- `rs/moq-ffi/src/error.rs`: `MoqError::Reject` is no longer produced, since `moq_tokio::server::Request::reject` cannot fail; delete it with the wrappers' mappings.

Public API: breaking in `moq-ffi` (every wrapper), `libmoq`'s C ABI, and `moq-gst` properties. Wire: none.

## Waiting

- Maintainer: Should the binding zero-timeout cleanup land before the 0.22.0 cut?
  - m2 (Recommended) - the epic lands breaking binding changes before the cut, and the bindings otherwise ship a sentinel `moq-tokio` just removed
  - m3 - keeps the cut smaller; the adapters already preserve behavior, so nothing breaks meanwhile
