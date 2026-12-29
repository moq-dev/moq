//! Audio-only playback through the real speaker, without a display event loop.

use anyhow::Context;
use moq_relay::shutdown::Signals;

use super::metrics::Metrics;
use super::{Feedback, Start, over};

pub(super) async fn run(
	start: Start,
	monitor: Option<moq_tokio::connection::Monitor>,
	feedback: &mut Feedback,
	mut network: tokio::task::JoinSet<anyhow::Result<()>>,
) -> anyhow::Result<()> {
	let path = start.args.metrics.clone();
	// Audio only, so nothing decodes video.
	let (mut player, speaker) = start.speaker(moq_video::Output::Cpu)?;
	let (mut metrics, observe) = match &path {
		Some(path) => {
			let (metrics, observe) = Metrics::create(path, player.clock(), player.playhead(), monitor.as_ref())?;
			(Some(metrics), Some(observe))
		}
		None => (None, None),
	};
	let mut utterances = player.utterances();
	// The player opens the speaker once, when audio first plays, and keeps it.
	let mut observing = observe.is_some();

	let mut signals = Signals::new()?;
	let mut aborted = false;
	let result = loop {
		tokio::select! {
			() = player.changed() => {
				let status = player.status();
				feedback.follow(&status);
				if let Some(metrics) = &mut metrics {
					metrics.update_media(&player);
					metrics.trimmed(&player.stats());
				}
				if let Some(result) = over(&status) {
					break result;
				}
			}
			Some(utterance) = utterances.next() => {
				if let Some(metrics) = &mut metrics {
					metrics.utterance(utterance);
				}
			}
			engine = speaker.opened(), if observing => {
				observing = false;
				let observer = match engine.observe() {
					Ok(observer) => observer,
					Err(err) => break Err(err).context("failed to observe the speaker"),
				};
				if let Some(observe) = &observe {
					let _ = observe.send(observer);
				}
			}
			result = network.join_next(), if !network.is_empty() => {
				break match result {
					Some(Ok(result)) => result.context("MoQ transport failed"),
					Some(Err(error)) => Err(error).context("MoQ transport task failed"),
					None => Ok(()),
				};
			},
			() = signals.recv() => {
				aborted = true;
				break Ok(());
			},
			result = async { metrics.as_mut().expect("guarded").tick().await }, if metrics.is_some() => {
				if let Err(error) = result {
					break Err(error);
				}
			}
		}
	};
	// While the speaker still plays, so the last sample closes any gap it is in.
	let status = if aborted {
		"aborted"
	} else if result.is_err() {
		"error"
	} else {
		"ok"
	};
	let result = match metrics {
		Some(metrics) => result.and(metrics.finish(status).await),
		None => result,
	};
	drop(player);
	network.shutdown().await;
	result
}

#[cfg(test)]
mod tests {
	use super::super::Args;

	fn connection(network: tokio::task::JoinSet<anyhow::Result<()>>) -> super::super::Connection {
		super::super::Connection {
			monitor: None,
			network,
			viewers: None,
		}
	}

	#[tokio::test]
	async fn audio_only_needs_no_display_event_loop() {
		let producer = moq_tokio::origin::spawn();
		let args = Args {
			echo: None,
			catalog_format: None,
			metrics: None,
			output_video: None,
			output_audio: None,
			output_audio_channels: None,
			render: Default::default(),
			decoder: "auto".into(),
			vaapi_device: None,
			v4l2_decoder: None,
			delay: super::super::args::Delay::Auto,
			delay_min: None,
			delay_max: None,
			stretch: std::time::Duration::from_millis(200).into(),
			lookahead: std::time::Duration::ZERO.into(),
			select: crate::subscribe::SelectArgs {
				video: Some(crate::subscribe::Mode::Off),
				..Default::default()
			},
		};
		let mut network = tokio::task::JoinSet::new();
		network.spawn(async { Ok(()) });
		super::super::run(producer.consume(), "audio".into(), args, None, connection(network))
			.await
			.unwrap();
	}

	/// A run that ends still writes its final sample, with nothing it could not
	/// measure filled in.
	#[tokio::test(start_paused = true)]
	async fn metrics_write_a_final_sample() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("play.ndjson");
		let producer = moq_tokio::origin::spawn();
		let args = Args {
			echo: None,
			catalog_format: None,
			metrics: Some(path.clone()),
			output_video: None,
			output_audio: None,
			output_audio_channels: None,
			render: Default::default(),
			decoder: "auto".into(),
			vaapi_device: None,
			v4l2_decoder: None,
			delay: super::super::args::Delay::Auto,
			delay_min: None,
			delay_max: None,
			stretch: std::time::Duration::from_millis(200).into(),
			lookahead: std::time::Duration::ZERO.into(),
			select: crate::subscribe::SelectArgs {
				video: Some(crate::subscribe::Mode::Off),
				..Default::default()
			},
		};
		let mut network = tokio::task::JoinSet::new();
		network.spawn(async { Ok(()) });
		super::super::run(producer.consume(), "audio".into(), args, None, connection(network))
			.await
			.unwrap();

		let written = std::fs::read_to_string(&path).unwrap();
		let last: serde_json::Value = serde_json::from_str(written.lines().last().unwrap()).unwrap();
		assert_eq!(last["type"], "summary", "{last}");
		assert_eq!(last["schema"]["version"], 1, "{last}");
		assert_eq!(last["schema"]["command"], "play", "{last}");
		assert_eq!(last["schema"]["session"]["status"], "ok", "{last}");
		assert!(last["at"].is_f64(), "{last}");
		for unmeasured in ["render", "timestamp", "quanta", "gaps"] {
			assert!(last.get(unmeasured).is_none(), "{unmeasured} with no speaker: {last}");
		}
	}

	#[tokio::test]
	async fn transport_failure_reaches_the_headless_caller() {
		let producer = moq_tokio::origin::spawn();
		let args = Args {
			echo: None,
			catalog_format: None,
			metrics: None,
			output_video: None,
			output_audio: None,
			output_audio_channels: None,
			render: Default::default(),
			decoder: "auto".into(),
			vaapi_device: None,
			v4l2_decoder: None,
			delay: super::super::args::Delay::Auto,
			delay_min: None,
			delay_max: None,
			stretch: std::time::Duration::from_millis(200).into(),
			lookahead: std::time::Duration::ZERO.into(),
			select: crate::subscribe::SelectArgs {
				video: Some(crate::subscribe::Mode::Off),
				..Default::default()
			},
		};
		let mut network = tokio::task::JoinSet::new();
		network.spawn(async { anyhow::bail!("transport test failure") });
		let error = super::super::run(producer.consume(), "audio".into(), args, None, connection(network))
			.await
			.unwrap_err();
		assert!(format!("{error:#}").contains("transport test failure"));
	}
}
