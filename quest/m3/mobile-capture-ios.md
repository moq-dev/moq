# [L] iOS capture

## Goal

`moq-video` captures on iOS: the camera through AVFoundation and the screen
through ReplayKit.

## Plan

Rust owns capture and codecs on mobile, settled in the 2026-09-30 audit.
Not a new codec backend. VideoToolbox encode, decode, and the native
PixelBuffer surface compile on iOS (the `apple` cfg in moq-video). Verify the
runtime path on a device rather than assuming desktop behavior. The new work is
capture wiring plus the lifecycle iOS imposes and macOS does not.

That lifecycle is the work. Camera and screen access are permission-gated and
revocable, an app is suspended and resumed on foreground changes, and
ReplayKit's broadcast extension runs in a separate process with a hard memory
cap. Capture has to open when enabled, survive being interrupted, and release
the device when disabled, rather than assuming a session it opened stays valid.
Like the desktop backends it captures and encodes while enabled whatever the
subscriber demand, so a late subscriber can fetch the recent past, and
`encode::Capture::on_demand` stays the opt-in that opens it only while someone
watches.

Reuse the `capture::Source` shape the other platforms use rather than growing
an iOS-specific entry point, so device enumeration and selection behave the
same everywhere.

Capture sets the catalog `rotation` from the device orientation, like browser
capture, so a phone held in portrait plays upright.

Mobile capture does not gate the next breaking cut.

## Waiting

- Maintainer: Should the whole device's screen (other apps included) come in a follow-up rather than this PR? [moq-dev/moq#10978](https://github.com/moq-dev/moq/pull/10978) captures the camera and this app's own screen through ReplayKit's in-app recorder, with no new public API. The whole device needs a broadcast upload extension: a separate app-extension process, capped near 50 MB, whose principal class the system instantiates, so an app has to start its publish from there. That entry point is a bindings question, the same one [moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868) asks for Android.
  - Follow-up after the bindings decision (Recommended) - land in-app capture now; a follow-up adds a Rust `RPBroadcastSampleHandler` subclass whose frames feed the default `capture::Source::Display` inside the extension, started through whatever entry point the bindings settle on
  - Add the extension to this PR now - a Rust handler class with no way for a Swift or Kotlin app to start the publish until the bindings expose capture
  - Drop it - in-app capture only, which covers an app streaming its own content but not screen sharing
- Maintainer (PC): Prove iOS capture on an iPhone, which no host here has. On a Mac with Xcode and the phone attached, run `rs/moq-video/examples/ios-capture/run.sh device PROFILE IDENTITY DEVICE` (an iOS development provisioning profile covering `dev.moq.video.capture-probe` or a wildcard, a codesigning identity from `security find-identity -p codesigning`, and an id from `xcrun devicectl list devices`). Allow the camera prompt, turn the phone, background the app and return, then allow the screen prompt and turn the phone again. Pass: the camera reaches `Live` with frames climbing, the printed rotation follows the phone (90 upright, 0 or 180 on its side), frames stop in the background and resume with the status still `Live`, and the screen does the same.

## Related

- [Android capture](/quest/m3/mobile-capture-android.md) - the other half of
  mobile, and a much larger one
