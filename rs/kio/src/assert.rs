//! `sim_always!` and `sim_sometimes!`: simulation assertions a library may leave in its
//! production code.
//!
//! Each is defined twice, by kio's own `sim` feature: a macro's body is resolved in the
//! crate that invokes it, so only a definition chosen here follows kio's feature rather
//! than the caller's. Without `sim` both expand to an `if false` block that still
//! type-checks their arguments, so a call site neither breaks nor leaves its variables
//! unused, and compiles to nothing.

/// Assert `cond` holds whenever kio's `sim` feature is enabled, naming `site`.
///
/// Panics at the call site with `site`, the condition, and any further `format!` arguments
/// when `cond` is false. A simulated run fails even if the task catches the panic.
/// [`run`](crate::clock::sim::run) prints its seed and a [`Replay`](crate::clock::sim::Replay)
/// case prints the replay command. Outside a run, the caller must propagate the panic
/// (for example by checking a spawned task's result) for the test to fail.
///
/// Without `sim`, as in production builds, it type-checks its arguments and compiles to
/// nothing.
///
/// ```
/// # let (sent, acked) = (3, 2);
/// kio::sim_always!(acked <= sent, "acked-after-sent", "{acked} acked of {sent}");
/// ```
#[cfg(feature = "sim")]
#[macro_export]
macro_rules! sim_always {
	($cond:expr, $site:expr $(,)?) => {
		if !$cond {
			let site: &'static str = $site;
			$crate::clock::sim::fail(::core::format_args!(
				"kio::sim_always!({site:?}) failed: {}",
				::core::stringify!($cond)
			))
		}
	};
	($cond:expr, $site:expr, $($arg:tt)+) => {
		if !$cond {
			let site: &'static str = $site;
			$crate::clock::sim::fail(::core::format_args!(
				"kio::sim_always!({site:?}) failed: {}: {}",
				::core::stringify!($cond),
				::core::format_args!($($arg)+)
			))
		}
	};
}

/// Assert `cond` holds whenever kio's `sim` feature is enabled, naming `site`.
///
/// Without `sim`, as in this build, it type-checks its arguments and compiles to nothing.
#[cfg(not(feature = "sim"))]
#[macro_export]
macro_rules! sim_always {
	($cond:expr, $site:expr $(,)?) => {
		if false {
			let _: bool = !$cond;
			let _: &'static str = $site;
		}
	};
	($cond:expr, $site:expr, $($arg:tt)+) => {
		if false {
			let _: bool = !$cond;
			let _: &'static str = $site;
			let _ = ::core::format_args!($($arg)+);
		}
	};
}

/// Record a hit for `site` when `cond` holds (or always, given only `site`) inside a
/// simulated run, so a sweep's [`Assertions`](crate::clock::sim::Assertions) can fail when
/// no run reached it.
///
/// Mark the edge cases and recovery branches a fault test exists to exercise. Outside a
/// simulated run, during a probe re-poll, or without an observer, a hit counts for nothing.
///
/// Without kio's `sim` feature, as in production builds, it type-checks its arguments and
/// compiles to nothing.
///
/// ```
/// # let retries = 1;
/// kio::sim_sometimes!(retries > 0, "retried");
/// kio::sim_sometimes!("reconnected");
/// ```
#[cfg(feature = "sim")]
#[macro_export]
macro_rules! sim_sometimes {
	($cond:expr, $site:expr $(,)?) => {
		if $cond {
			$crate::clock::sim::hit($site)
		}
	};
	($site:expr $(,)?) => {
		$crate::clock::sim::hit($site)
	};
}

/// Record a hit for `site` when `cond` holds inside a simulated run.
///
/// Without kio's `sim` feature, as in this build, it type-checks its arguments and compiles
/// to nothing.
#[cfg(not(feature = "sim"))]
#[macro_export]
macro_rules! sim_sometimes {
	($cond:expr, $site:expr $(,)?) => {
		if false {
			let _: bool = $cond;
			let _: &'static str = $site;
		}
	};
	($site:expr $(,)?) => {
		if false {
			let _: &'static str = $site;
		}
	};
}

// Tests unify in `sim` via dev-dependencies. Check every disabled arm in plain builds too.
#[cfg(not(feature = "sim"))]
const _: fn(&bool) = |condition| {
	sim_always!(condition, "plain");
	sim_always!(condition, "message", "{condition}");
	sim_sometimes!(*condition, "conditional");
	sim_sometimes!("unconditional");
};
