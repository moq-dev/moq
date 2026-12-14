# [S] Guard Rust moq-transport Track Properties against author leakage and reply overflow

## Goal

Fix two `moq-transport` Track Properties edge cases in Rust `moq-net` (found during [moq-dev/moq#10632](https://github.com/moq-dev/moq/pull/10632)):
1. Strip upstream `moq-transport` `properties` from any author-supplied `track::Info` at public track and broadcast constructors so cloning a received `Info` and editing its fields cannot serve contradictory sealed properties.
2. Prevent Track Properties near the ingress bound from pushing `SUBSCRIBE_OK` or `TRACK_STATUS_OK` past `MAX_CONTROL_MESSAGE_SIZE` (65535), either by tightening the ingress bound to leave room for restated properties and reply fields or by refusing with `NOT_SUPPORTED` before answering.

## Plan

- For [#10669](https://github.com/moq-dev/moq/issues/10669): enforce at creation time by stripping `Info::properties` in public Rust track and broadcast constructors, keeping it only on ingress paths (`moq-transport` subscriber, `lite-07` `ietf` extension, and resume), matching JS in [moq-dev/moq#10632](https://github.com/moq-dev/moq/pull/10632).
- For [#10668](https://github.com/moq-dev/moq/issues/10668): ensure a received Track Properties list accepted at ingress can never fail `fill_length` with `EncodeError::TooLarge` on `SUBSCRIBE_OK` or `TRACK_STATUS_OK` (and check the matching JS bound in `js/net/src/ietf/properties.ts` if applicable).
- Add unit/integration tests for both cases.

## Closes

- [#10668](https://github.com/moq-dev/moq/issues/10668)
- [#10669](https://github.com/moq-dev/moq/issues/10669)
