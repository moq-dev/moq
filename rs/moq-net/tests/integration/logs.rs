#![cfg(feature = "async")]

//! Captures this thread's `tracing` errors. The simulated executor polls every task on the
//! test's own thread, so parallel tests never see each other's.

use std::cell::RefCell;
use std::fmt::Write;
use std::sync::Once;

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber};

thread_local! {
	static ERRORS: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

/// The errors this thread logs until dropped.
pub struct Errors(());

impl Errors {
	pub fn capture() -> Self {
		static INSTALL: Once = Once::new();
		INSTALL.call_once(|| {
			tracing::subscriber::set_global_default(Capture).expect("no other global subscriber");
		});
		// A callsite first reached while the install was still publishing may have cached no interest.
		tracing::callsite::rebuild_interest_cache();
		assert!(ERRORS.replace(Some(Vec::new())).is_none(), "capture does not nest");
		Self(())
	}

	/// The broadcasts reported as published outside the grant, in order.
	pub fn outside_grant(&self) -> Vec<String> {
		ERRORS.with_borrow(|errors| {
			errors
				.iter()
				.flatten()
				.filter(|line| line.contains("publishing outside our grant"))
				.map(|line| {
					let (_, rest) = line.split_once("broadcast=").expect("names no broadcast");
					rest.split(' ').next().unwrap().to_string()
				})
				.collect()
		})
	}
}

impl Drop for Errors {
	fn drop(&mut self) {
		ERRORS.take();
	}
}

struct Capture;

impl Subscriber for Capture {
	fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
		// Whether a thread captures varies, so it is never a callsite-wide yes.
		match *metadata.level() == Level::ERROR {
			true => Interest::sometimes(),
			false => Interest::never(),
		}
	}

	fn enabled(&self, metadata: &Metadata<'_>) -> bool {
		*metadata.level() == Level::ERROR && ERRORS.with_borrow(Option::is_some)
	}

	fn event(&self, event: &Event<'_>) {
		ERRORS.with_borrow_mut(|errors| {
			let Some(errors) = errors else { return };
			let mut line = Line(String::new());
			event.record(&mut line);
			errors.push(line.0);
		});
	}

	fn new_span(&self, _span: &Attributes<'_>) -> Id {
		Id::from_u64(1)
	}

	fn record(&self, _span: &Id, _values: &Record<'_>) {}

	fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

	fn enter(&self, _span: &Id) {}

	fn exit(&self, _span: &Id) {}
}

struct Line(String);

impl Visit for Line {
	fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
		write!(self.0, "{}={value:?} ", field.name()).unwrap();
	}
}
