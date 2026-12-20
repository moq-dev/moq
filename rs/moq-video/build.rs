fn main() {
	// The CoreVideo/VideoToolbox codec, frame, and render paths, which iOS shares
	// with macOS. Capture is always built on macOS and behind `capture` on iOS,
	// where it brings in AVFoundation and ReplayKit.
	cfg_aliases::cfg_aliases! {
		apple: { any(target_os = "macos", target_os = "ios") },
		ios_capture: { all(target_os = "ios", feature = "capture") },
		apple_capture: { any(target_os = "macos", ios_capture) },
	}
}
