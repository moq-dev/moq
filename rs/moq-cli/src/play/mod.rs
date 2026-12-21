//! Native playback for a MoQ broadcast: a window, a terminal, or a speaker alone around a
//! [`moq_watch::Player`], which does the following, selection, sync, and decode.
//!
//! The `play` feature gates the device stacks: the winit event loop, the wgpu
//! window, and the cpal speaker. Argument validation and layout compile without
//! them, so a default build typechecks them and runs their tests.

#![cfg_attr(
	not(feature = "play"),
	expect(
		dead_code,
		reason = "with `play` off the event loop is gone and nothing calls the modules below. They are still compiled and tested, which is the point"
	)
)]

mod args;
mod layout;

#[cfg(feature = "play")]
mod headless;
#[cfg(feature = "play")]
mod metrics;
#[cfg(feature = "play")]
mod terminal;
#[cfg(feature = "play")]
mod window;

#[cfg(feature = "play")]
pub use args::Args;

/// Play a broadcast in a window, in a terminal, or through a speaker alone.
///
/// `viewers` is the connection's, when one was dialed, so video plays what its slice of
/// the receive estimate funds.
#[cfg(feature = "play")]
pub async fn run(
	origin: moq_net::origin::Consumer,
	broadcast: String,
	args: Args,
	echo: Option<crate::report::EchoTarget>,
	network: tokio::task::JoinSet<anyhow::Result<()>>,
	viewers: Option<moq_net::bandwidth::Viewers>,
) -> anyhow::Result<()> {
	let path = moq_net::Path::new(&broadcast)?;
	let mut feedback = Feedback::new(echo, args.catalog_format(&broadcast));
	let start = Start {
		origin,
		path,
		args,
		viewers,
	};
	let result = if start.args.select.video == Some(crate::subscribe::Mode::Off) {
		headless::run(start, &mut feedback, network).await
	} else if start.args.terminal() {
		terminal::run(start, &mut feedback, network).await
	} else {
		window::run(start, broadcast, &mut feedback, network)
	};
	feedback.finish().await;
	result
}

/// What a shell starts its player with.
#[cfg(feature = "play")]
struct Start {
	origin: moq_net::origin::Consumer,
	path: moq_net::Path,
	args: Args,
	viewers: Option<moq_net::bandwidth::Viewers>,
}

#[cfg(feature = "play")]
impl Start {
	/// Start playing through the default speaker, decoding video as `output` asks.
	fn player(self, output: moq_video::Output) -> anyhow::Result<(moq_watch::Player, moq_watch::audio::Speaker)> {
		let speaker = moq_watch::audio::Speaker::new(Default::default());
		let config = self.args.config(output, speaker.clone(), self.viewers);
		let (player, driver) = moq_watch::Player::new(self.origin, self.path, config)?;
		// Ends on its own once the player is dropped.
		tokio::spawn(driver.run());
		Ok((player, speaker))
	}
}

/// The playback's end, once its status says so: `Ok` once it ended, the error once it failed.
#[cfg(feature = "play")]
fn over(status: &moq_watch::Status) -> Option<anyhow::Result<()>> {
	match status {
		moq_watch::Status::Failed(err) => Some(Err(err.clone().into())),
		status if status.is_over() => Some(Ok(())),
		_ => None,
	}
}

/// `--echo` feedback for each identity the player plays, read through its source.
#[cfg(feature = "play")]
struct Feedback {
	target: Option<crate::report::EchoTarget>,
	format: moq_mux::catalog::CatalogFormat,
	/// The identity reported for, what stops its reporting, and the task reporting.
	current: Option<(
		moq_watch::Online,
		tokio_util::sync::CancellationToken,
		tokio::task::JoinHandle<()>,
	)>,
}

#[cfg(feature = "play")]
impl Feedback {
	fn new(target: Option<crate::report::EchoTarget>, format: moq_mux::catalog::CatalogFormat) -> Self {
		Self {
			target,
			format,
			current: None,
		}
	}

	/// Report for the identity `status` says plays, finishing the report of any other.
	fn follow(&mut self, status: &moq_watch::Status) {
		let Some(target) = &self.target else {
			return;
		};
		let online = match status {
			moq_watch::Status::Online(online) => Some(online),
			_ => None,
		};
		if self.current.as_ref().map(|(current, ..)| current) == online {
			return;
		}
		if let Some((_, stop, _)) = self.current.take() {
			stop.cancel();
		}
		let Some(online) = online else {
			return;
		};
		let mut echo = crate::report::Echo::new(target.clone(), online.source().clone(), self.format);
		let stop = tokio_util::sync::CancellationToken::new();
		let task = tokio::spawn({
			let stop = stop.clone();
			async move {
				tokio::select! {
					_ = echo.run() => {}
					() = stop.cancelled() => {}
				}
				echo.finish();
			}
		});
		self.current = Some((online.clone(), stop, task));
	}

	/// Write the final counts and retract the feedback broadcast.
	async fn finish(mut self) {
		if let Some((_, stop, task)) = self.current.take() {
			stop.cancel();
			let _ = task.await;
		}
	}
}
