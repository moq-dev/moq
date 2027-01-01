//! Android JNI bootstrap.
//!
//! Auto-initializes moq-tokio's platform TLS verifier when the JVM loads this
//! library, so Android apps verify against the OS trust store without any
//! Kotlin/Java setup. Best-effort: if the application `Context` can't be found
//! (e.g. loaded too early, or in a non-app process), moq-tokio falls back to
//! the bundled Mozilla roots.

use std::ffi::c_void;

use jni::sys::{self, JNI_ERR, JNI_VERSION_1_6, jint};
use jni::{Env, JavaVM, jni_sig, jni_str};

/// Called by the JVM on `System.loadLibrary("moq_ffi")`. The name is fixed by
/// the JNI spec; rustc exempts `no_mangle` items from its snake_case lint.
#[unsafe(no_mangle)]
pub extern "system" fn JNI_OnLoad(vm: *mut sys::JavaVM, _reserved: *mut c_void) -> jint {
	if vm.is_null() {
		return JNI_ERR;
	}
	match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		// SAFETY: the null check above and JNI's loader contract provide a valid VM pointer.
		let vm = unsafe { JavaVM::from_raw(vm) };
		if let Err(err) = init_platform_tls(&vm) {
			tracing::warn!(%err, "could not auto-initialize the Android platform TLS verifier; using bundled roots");
		}
	})) {
		Ok(()) => JNI_VERSION_1_6,
		Err(_) => {
			tracing::error!("Android JNI initialization panicked");
			JNI_ERR
		}
	}
}

/// Attach the loader thread and run the init. A Java exception thrown inside the
/// callback is caught and cleared by `attach_current_thread`, so it can't surface
/// as a `System.loadLibrary` failure or leak into the next JNI call; the
/// bundled-roots fallback already covers the init failure.
fn init_platform_tls(vm: &JavaVM) -> Result<(), Box<dyn std::error::Error>> {
	vm.attach_current_thread(discover_context_and_init)
}

/// Reflectively fetch the application `Context` and hand it to moq-tokio.
fn discover_context_and_init(env: &mut Env) -> Result<(), Box<dyn std::error::Error>> {
	// The app Context isn't passed to native code, so fetch it from
	// android.app.ActivityThread.currentApplication() (a long-stable internal API).
	let app = env
		.call_static_method(
			jni_str!("android/app/ActivityThread"),
			jni_str!("currentApplication"),
			jni_sig!("()Landroid/app/Application;"),
			&[],
		)?
		.l()?;

	if app.is_null() {
		return Err("ActivityThread.currentApplication() returned null".into());
	}

	moq_tokio::tls::init_android(env, app)?;
	Ok(())
}
