//go:build darwin && arm64

// Package lib links moq.dev/moq-ffi's prebuilt darwin/arm64 static library. It is a
// module of its own so that a build downloads only its platform's archive;
// moq.dev/moq-ffi/moq imports it on darwin/arm64 alone.
package lib

// A Rust staticlib does not carry the link options its dependencies declare, so
// every system library has to be named after the archive. The same list, for
// the same reason, lives in rs/libmoq/native-libs/ for C consumers of libmoq;
// keep the two in step when moq-ffi gains a dependency.
//
// The frameworks cover hardware H.264/H.265 encode and decode, audio decode,
// capture, and the FSEvents backend; openh264 (the software H.264 fallback) is
// C++.
//
// ScreenCaptureKit sets a macOS 12.3 floor: it does not exist before then, so a
// binary linking it fails to load on 12.0-12.2 even when it never captures a
// screen. The Swift packages declare the same floor.

/*
#cgo LDFLAGS: -L${SRCDIR} -lmoq_ffi -framework Security -framework SystemConfiguration -framework CoreFoundation -framework CoreServices -framework Foundation -framework AVFoundation -framework CoreMedia -framework CoreVideo -framework VideoToolbox -framework ScreenCaptureKit -framework CoreGraphics -framework AudioToolbox -lc++
*/
import "C"
