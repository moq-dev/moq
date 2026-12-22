//! The JNI bridge kt/android-test's `dev.moq.androidtest.RustTests` declares.

use std::panic::{AssertUnwindSafe, catch_unwind};

use jni::objects::{JClass, JObjectArray, JString};
use jni::strings::{JNIStr, JNIString};
use jni::{Env, EnvUnowned, jni_str};

use crate::TESTS;

/// `RustTests.list()`: every registered test's name.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_moq_androidtest_RustTests_list<'local>(
	mut env: EnvUnowned<'local>,
	_class: JClass<'local>,
) -> JObjectArray<'local, JString<'local>> {
	env.with_env(|env| -> jni::errors::Result<_> {
		let (first, _) = TESTS.first().expect("at least one test");
		let first = JString::from_str(env, first)?;
		let names = JObjectArray::<JString>::new(env, TESTS.len(), &first)?;
		for (index, (name, _)) in TESTS.iter().enumerate().skip(1) {
			let name = JString::from_str(env, name)?;
			names.set_element(env, index, &name)?;
		}
		Ok(names)
	})
	.resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

/// `RustTests.run(name)`: runs one test on the calling thread, throwing an
/// `IllegalStateException` carrying its panic message if it fails, or an
/// `IllegalArgumentException` if no test has that name.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_moq_androidtest_RustTests_run<'local>(
	mut env: EnvUnowned<'local>,
	_class: JClass<'local>,
	name: JString<'local>,
) {
	env.with_env(|env| -> jni::errors::Result<()> {
		let name = name.try_to_string(env)?;
		let Some((_, test)) = TESTS.iter().find(|(registered, _)| *registered == name) else {
			return throw(
				env,
				jni_str!("java/lang/IllegalArgumentException"),
				format!("no Rust test {name}"),
			);
		};
		// The panic message, which jni's own policy drops unless it is a literal.
		let Err(panic) = catch_unwind(AssertUnwindSafe(test)) else {
			return Ok(());
		};
		let message = panic
			.downcast_ref::<String>()
			.map(String::as_str)
			.or_else(|| panic.downcast_ref::<&str>().copied())
			.unwrap_or("panicked with a non-string payload");
		throw(env, jni_str!("java/lang/IllegalStateException"), message)
	})
	.resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

/// Leave `message` pending as a `class` for Java to see on return. `throw_new`
/// reports the exception it left pending as an error, which the resolving
/// policy passes over because one is already pending.
fn throw(env: &mut Env, class: &JNIStr, message: impl AsRef<str>) -> jni::errors::Result<()> {
	env.throw_new(class, JNIString::new(message))
}
