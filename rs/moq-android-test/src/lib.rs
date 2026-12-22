//! Tests that only an Android device or emulator can run, kept in one registry
//! so both runners see the same list.
//!
//! `just rs android-test` cross-compiles this crate's test binary and runs it
//! over `adb` as a plain shell process. `just kt android-test` packs the
//! `cdylib` into kt/android-test's instrumentation APK, whose JUnit runner lists
//! the `TESTS` over JNI and runs each one inside the app process, where a
//! test can reach the `JavaVM`, an app `Context`, and app-only permissions.
//!
//! A test passes by returning and fails by panicking.
#![cfg(target_os = "android")]

mod jni;
mod video;

/// Lists each test once: as an entry in [`TESTS`] for the JUnit runner, and
/// as a `#[test]` of the same name for `cargo ndk test`.
macro_rules! registry {
	($($module:ident::$name:ident),* $(,)?) => {
		/// Each test's `module::name` and body, in the order the runners list them.
		pub const TESTS: &[(&str, fn())] = &[$((concat!(stringify!($module), "::", stringify!($name)), $module::$name)),*];

		#[cfg(test)]
		mod tests {
			$(#[test] fn $name() { super::$module::$name() })*
		}
	};
}

registry! {
	video::round_trip_through_mediacodec,
	video::keyframe_carries_parameter_sets,
	video::burst_preserves_frames_and_cut,
	video::encodes_again_after_a_flush,
	video::decodes_again_after_a_flush,
	video::qp_ceiling_is_requested,
	video::ruling_out_frame_drops_falls_past_mediacodec,
	video::auto_prefers_mediacodec_over_openh264,
}
