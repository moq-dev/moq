# [S] Report camera kind for PipeWire libcamera nodes

## Goal

`moq_video::capture` reports accurate `Camera::kind` for PipeWire `libcamera` camera nodes (such as Raspberry Pi CSI and Linux IPU6 webcams) by reading `api.libcamera.location` when `global.props` lacks `v4l2:/dev/videoN`, without slowing down listings on V4L2-only hosts.

Non-goals: breaking `moq_video::capture::Camera` APIs or blocking `0.22.0`.

## Plan

Follow-up of [moq-dev/moq#10316](https://github.com/moq-dev/moq/pull/10316) (`capture-list`), tracked in [moq-dev/moq#10333](https://github.com/moq-dev/moq/issues/10333).

`rs/moq-video/src/capture/pipewire/camera.rs` currently inspects only `global.props` in `scan()`, which carries `object.path = "v4l2:/dev/videoN"` for V4L2 nodes but omits `api.libcamera.location` (delivered only in full node info after binding the node).

Steps:
- Bind libcamera nodes (only when `global.props` identifies a libcamera node and lacks V4L2 location info) inside `scan()` within the existing `QUERY_TIMEOUT` (`5 s`) to read `api.libcamera.location` and map it to `Camera::kind`.
- Confirm zero extra round-trips on V4L2-only hosts and add unit tests covering location-to-kind mapping and timeout handling.

Public API: none. Wire: none.

## Required

- [A capture listing a picker can draw](/quest/0.23/capture-list.md) - introduces `Camera::kind`

## Related

- [Move PipeWire onto kodecs-pipewire](/quest/0.22.x/video-pipewire-kodecs.md) - touches PipeWire capture

## Closes

- [#10333](https://github.com/moq-dev/moq/issues/10333)
