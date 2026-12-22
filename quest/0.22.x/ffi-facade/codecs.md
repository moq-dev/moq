# [L] Add the audio and video codecs to the facade

## Goal

`rs/moq-facade` covers what `rs/moq-ffi`'s `audio` and `video` modules offer today, from `moq-audio` and `moq-video`, and still exports through rust2 with no refusals. The nightly library size then includes the native codecs a release carries.

## Plan

- Keep `moq-ffi`'s codec features: `mediacodec`, `nvidia`, `v4l2` and `vaapi` always, and OpenH264 behind `openh264`, which releases turn on.
- Native surfaces (`CVPixelBuffer`, `HardwareBuffer`, `Surface`) stay opaque handles, as `rs/moq-ffi/AGENTS.md` requires. The exporter leaves out an item its target lacks, so run the census for an Apple and an Android target as well as Linux.
- `ndk` and MediaCodec need Android API 26, and rust2 builds Android at API 24. File that on kixel-ai/rust2 if no issue covers it, since the switch needs it too.
- Report the library's size with and without the codecs, next to `moq-ffi`'s.
- Add every new item to the crate's `moq-ffi` map.

Check: extend Nightly's C program to encode and decode Opus audio and OpenH264 video through the facade.

Public API: none, since the crate is unpublished. Wire: none.

## Required

- [Add the facade crate with sessions, publishing and subscribing](/quest/0.22.x/ffi-facade/core.md) - creates the crate, its export recipe and the map
