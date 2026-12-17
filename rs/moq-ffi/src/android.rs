//! Android JNI bootstrap.
//!
//! `dev.moq.ffi.MoqInitProvider`, a manifest `ContentProvider` in the
//! `dev.moq:moq-ffi` AAR, calls this at app startup with the application
//! `Context`, so moq-tokio's TLS verifies against the OS trust store without
//! any app setup. The `.so` is loaded through JNA, which runs no `JNI_OnLoad`,
//! hence the explicit call. Until it succeeds, moq-tokio falls back to the
//! bundled Mozilla roots.

use jni::EnvUnowned;
use jni::errors::ThrowRuntimeExAndDefault;
use jni::objects::JObject;

#[derive(Debug, thiserror::Error)]
enum InitError {
	#[error(transparent)]
	Jni(#[from] jni::errors::Error),
	#[error(transparent)]
	Tls(#[from] moq_tokio::tls::Error),
}

/// `MoqInitProvider.initAndroidTls(Context)`. Repeat calls keep the first
/// `Context`. A failure surfaces as a Java exception: the one the JNI call
/// raised, or a `RuntimeException` carrying the Rust error.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_moq_ffi_MoqInitProvider_initAndroidTls<'local>(
	mut env: EnvUnowned<'local>,
	_this: JObject<'local>,
	context: JObject<'local>,
) {
	env.with_env(|env| -> Result<(), InitError> {
		moq_tokio::tls::init_android(env, context)?;
		Ok(())
	})
	.resolve::<ThrowRuntimeExAndDefault>()
}
