# [M] Decoder pool and warm encoders in moq-transcode with an enum lifecycle config

## Goal

Support opt-in decoder pooling and warm encoders in `moq-video` and `moq-transcode` using a lifecycle/session-policy enum that makes conflicting `warm`, `linger`, and `sessions` combinations unrepresentable at compile time.

## Plan

Decided 2026-12-22 (maintainer, 0.22 release audit): ✅ revert [moq-dev/moq#12845](https://github.com/moq-dev/moq/pull/12845) (tracked in [moq-dev/moq#13279](https://github.com/moq-dev/moq/pull/13279), and close [moq-dev/moq#11257](https://github.com/moq-dev/moq/pull/11257)) from `0.22.x` and rework the config into an enum per `REVIEW.md` -> State in `0.23` (eliminating runtime `Error::WarmWithSessions` and `Error::LingerWithSessions`).

- Model transcoder session policy as one enum whose variants carry their valid configuration (e.g., on-demand with optional linger/session cap vs warm encoders) rather than separate mutually exclusive fields checked in `Transcoder::new`.
- Re-land `moq_video::decode::{Pool, PoolConfig}`, NVDEC pool integration, and unit/lifecycle tests on top of that enum.

Public API: breaking `moq_transcode::Config` lifecycle enum + `moq_video::decode::{Pool, PoolConfig}`. Wire: none.
