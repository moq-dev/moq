//! Native playback for a MoQ broadcast: a window, a terminal, or a speaker alone around a
//! [`moq_watch::Player`], which does the following, selection, sync, and decode.
//!
//! The `play` feature gates the device stacks: the winit event loop, the wgpu
//! window, and the cpal speaker. `play-terminal`, on by default, draws in a terminal
//! without them, and so without sound. Argument validation and layout compile without
//! either, so every build typechecks them and runs their tests.

#![cfg_attr(
	not(feature = "play-terminal"),
	expect(
		dead_code,
		reason = "with no renderer built nothing calls the layout. It is still compiled and tested, which is the point"
	)
)]

mod args;
mod file;
mod layout;

#[cfg(feature = "play")]
mod headless;
#[cfg(feature = "play")]
mod metrics;
#[cfg(feature = "play-terminal")]
mod terminal;
#[cfg(feature = "play")]
mod window;

pub use args::Args;

/// What playback runs over: the connection's state and its tasks.
pub struct Connection {
	/// The dialed connection's state, to report what it negotiated. `None` when playing from
	/// a local origin.
	pub monitor: Option<moq_tokio::connection::Monitor>,
	/// The connection's tasks: their end ends playback.
	pub network: tokio::task::JoinSet<anyhow::Result<()>>,
	/// The connection's, when one was dialed, so video plays what its slice of the receive
	/// estimate funds.
	pub viewers: Option<moq_net::bandwidth::Viewers>,
}

/// Play a broadcast in a window, in a terminal, through a speaker alone, or into files.
pub async fn run(
	origin: moq_net::origin::Consumer,
	broadcast: String,
	args: Args,
	echo: Option<crate::report::EchoTarget>,
	connection: Connection,
) -> anyhow::Result<()> {
	let path = moq_net::Path::new(&broadcast)?;
	let mut feedback = Feedback::new(echo, args.catalog_format(&broadcast));
	let Connection {
		monitor,
		network,
		viewers,
	} = connection;
	let start = Start {
		origin,
		path,
		args,
		viewers,
	};
	let result = if start.args.files() {
		file::run(start, monitor, &mut feedback, network).await
	} else {
		devices(start, broadcast, monitor, &mut feedback, network).await
	};
	feedback.finish().await;
	result
}

#[cfg(feature = "play")]
async fn devices(
	start: Start,
	broadcast: String,
	monitor: Option<moq_tokio::connection::Monitor>,
	feedback: &mut Feedback,
	network: tokio::task::JoinSet<anyhow::Result<()>>,
) -> anyhow::Result<()> {
	if start.args.select.video == Some(crate::subscribe::Mode::Off) {
		headless::run(start, monitor, feedback, network).await
	} else if start.args.terminal() {
		terminal::run(start, feedback, network).await
	} else {
		window::run(start, broadcast, feedback, network)
	}
}

/// The terminal alone, the one player with no device behind it.
#[cfg(all(feature = "play-terminal", not(feature = "play")))]
async fn devices(
	start: Start,
	_broadcast: String,
	_monitor: Option<moq_tokio::connection::Monitor>,
	feedback: &mut Feedback,
	network: tokio::task::JoinSet<anyhow::Result<()>>,
) -> anyhow::Result<()> {
	start.args.supported()?;
	terminal::run(start, feedback, network).await
}

#[cfg(not(feature = "play-terminal"))]
async fn devices(
	start: Start,
	_broadcast: String,
	_monitor: Option<moq_tokio::connection::Monitor>,
	_feedback: &mut Feedback,
	_network: tokio::task::JoinSet<anyhow::Result<()>>,
) -> anyhow::Result<()> {
	start.args.supported()?;
	anyhow::bail!("native playback needs the `play` or `play-terminal` feature")
}

/// What a shell starts its player with.
struct Start {
	origin: moq_net::origin::Consumer,
	path: moq_net::Path,
	args: Args,
	viewers: Option<moq_net::bandwidth::Viewers>,
}

impl Start {
	/// The player to start, playing audio to `audio` and decoding video as `output` asks.
	fn config(&self, output: moq_video::Output, audio: moq_watch::audio::Output) -> moq_watch::Config {
		self.args.config(output, audio, self.viewers.clone())
	}

	/// Start playing as `config` asks.
	fn player(self, config: moq_watch::Config) -> anyhow::Result<moq_watch::Player> {
		let (player, driver) = moq_watch::Player::new(self.origin, self.path, config)?;
		// Ends on its own once the player is dropped.
		tokio::spawn(driver.run());
		Ok(player)
	}

	/// Start playing through the default speaker, decoding video as `output` asks.
	#[cfg(feature = "play")]
	fn speaker(self, output: moq_video::Output) -> anyhow::Result<(moq_watch::Player, moq_watch::audio::Speaker)> {
		let speaker = moq_watch::audio::Speaker::new(Default::default());
		let config = self.config(output, moq_watch::audio::Output::Speaker(speaker.clone()));
		let player = self.player(config)?;
		Ok((player, speaker))
	}

	/// Start playing without sound, in a build with no speaker, decoding video as `output` asks.
	#[cfg(all(feature = "play-terminal", not(feature = "play")))]
	fn silent(mut self, output: moq_video::Output) -> anyhow::Result<moq_watch::Player> {
		self.args.select.audio = Some(crate::subscribe::Mode::Off);
		let config = self.config(output, moq_watch::audio::Output::Pcm(Default::default()));
		self.player(config)
	}
}

/// The playback's end, once its status says so: `Ok` once it ended, the error once it failed.
fn over(status: &moq_watch::Status) -> Option<anyhow::Result<()>> {
	match status {
		moq_watch::Status::Failed(err) => Some(Err(err.clone().into())),
		status if status.is_over() => Some(Ok(())),
		_ => None,
	}
}

/// `--echo` feedback for each identity the player plays, read through its source.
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
