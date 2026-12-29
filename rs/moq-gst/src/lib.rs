//! GStreamer plugin with a `moqsink` element that publishes a pipeline to a MoQ relay
//! and a `moqsrc` element that subscribes to a broadcast, one source pad per rendition.

#![cfg_attr(
	test,
	expect(
		deprecated,
		reason = "tests end groups without a declared end until 0.23 removes the call"
	)
)]

use gst::glib;

mod block;
mod connection;
mod sink;
mod source;
#[cfg(test)]
mod test;

use block::block_on;

/// The one Tokio runtime every `moqsink` and `moqsrc` element in the process shares, so a
/// pipeline with many elements runs one worker pool rather than one per element type.
pub(crate) static RUNTIME: std::sync::LazyLock<tokio::runtime::Runtime> = std::sync::LazyLock::new(|| {
	tokio::runtime::Builder::new_multi_thread()
		.enable_all()
		.build()
		.expect("spawn tokio runtime")
});

/// The `moqsink` publish connection lifecycle, exposed as its read-only `status` property.
pub use sink::ConnectionStatus;
/// The media container selected by the `moqsink` `container` property.
pub use sink::MediaContainer;

/// Registers `moqsink` and `moqsrc` with `plugin` and installs a stderr tracing subscriber
/// filtered by `RUST_LOG`, unless the host process already installed one. The `log` crate's logger
/// is left for the host to set.
pub fn plugin_init(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
	sink::register(plugin)?;
	source::register(plugin)?;

	// Not `Log::init`, which would also take the host's `log` logger.
	let log = moq_tokio::Log::default();
	if let Ok((subscriber, _)) = log.output().and_then(|output| log.subscriber(output)) {
		// An embedding application that installed its own subscriber keeps it.
		let _ = tracing::subscriber::set_global_default(subscriber);
	}
	Ok(())
}

gst::plugin_define!(
	moq,
	env!("CARGO_PKG_DESCRIPTION"),
	plugin_init,
	concat!(env!("CARGO_PKG_VERSION"), "-", env!("COMMIT_ID")),
	// GStreamer only loads plugins whose license string is in its recognised set. "Apache 2.0" is not,
	// so the registry silently refuses the plugin. The crate is MIT OR Apache-2.0, so declare the MIT side.
	"MIT/X11",
	env!("CARGO_PKG_NAME"),
	env!("CARGO_PKG_NAME"),
	env!("CARGO_PKG_REPOSITORY"),
	env!("BUILD_REL_DATE")
);
