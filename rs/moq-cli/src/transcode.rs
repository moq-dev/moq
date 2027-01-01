//! The `transcode` verb: consume a source broadcast and publish a just-in-time
//! transcoded ladder next to it.
//!
//! The derivative appears at `<broadcast>/transcode.hang` (or `--output`): its
//! catalog references the source renditions directly and adds derived rungs,
//! which are only decoded and encoded while someone watches (or fetches) them.
//! With NVIDIA hardware, NVDEC can pass CUDA frames directly to NVENC.

use anyhow::Context;

use crate::Net;
use crate::args::MoqSide;

/// Ladder and codec options for the `transcode` verb.
#[derive(usage_rs::Args, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct Args {
	/// The derivative broadcast path. Defaults to `<broadcast>/transcode.hang`.
	#[usage(long)]
	pub output: Option<String>,

	/// A ladder rung as `size:bitrate` or comma-separated `key=value` pairs, repeatable. For
	/// example, `--rung 720:2500000` or `--rung size=720,bitrate=2500000,fps=30,codec=h264`.
	/// Within each codec, short
	/// sides and bitrates must increase together; input order does not matter.
	/// Rungs above the source are dropped. A same-size rung needs a lower known
	/// bitrate or deinterlacing, unless `--codec-fallback` makes a codec other than
	/// the source's a fallback ranked below the source. The fps cap is
	/// whole frames per second. A faster source is divided down to the fps
	/// cap (60 to 30, 50 to 25). A rung with an fps cap is left out while the source
	/// catalog declares no frame rate. The codec defaults to H.264 and the fps to the
	/// source's. Defaults to a 240p..1080p ladder capped by the default video cap formula.
	#[usage(long = "rung")]
	rungs: Vec<RungArg>,

	/// Treat rungs whose codec differs from the source as fallbacks for players that cannot decode it.
	#[usage(long, value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	codec_fallback: Option<bool>,

	/// Audio target as comma-separated `key=value` pairs, repeatable. For example,
	/// `--audio-rung codec=opus,bitrate=96000,layout=stereo` or `--audio-rung codec=aac`.
	/// Each language and label keeps its originals and gets missing targets on demand.
	#[usage(long = "audio-rung")]
	audio: Vec<AudioArg>,

	/// Do not publish JPEG previews on demand.
	#[usage(long, value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	pub no_thumbnail: Option<bool>,

	/// Reference source video directly without opening a video decoder or encoder.
	#[usage(long, requires = "--audio-rung", conflicts("--rung"), value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	no_video_rungs: Option<bool>,

	/// The video encoder: `auto` (hardware first), `hardware`, `software`, or a
	/// backend name like `nvenc`.
	#[usage(long, default = "auto")]
	pub encoder: String,

	/// The video decoder: `auto` (hardware first), `hardware`, `software`, or a
	/// backend name like `nvdec`.
	#[usage(long, default = "auto")]
	pub decoder: String,

	/// Deinterlace once before scaling: `auto` for interlaced video, `off` to
	/// leave fields untouched, or `always` for mislabelled combed video.
	#[usage(long, default = "auto")]
	deinterlace: DeinterlaceArg,

	/// Where decoded frames live: `native` (keep frames on the GPU when supported)
	/// or `cpu` (decode to CPU pixels, resize on the CPU).
	#[usage(long, default = "native")]
	frames: OutputArg,

	/// Video encoder sessions that may serve viewers at once, across live rungs and fetched
	/// groups; one more opens briefly to probe a new rung. Hardware encoders cap sessions
	/// per device, so leave room for this plus one. Unlimited by default.
	#[usage(long)]
	encoder_sessions: Option<std::num::NonZeroUsize>,

	/// Keep every video rung's encoder open while nobody watches it, so viewers rarely wait for
	/// one to open. Each holds an idle hardware session, so leave room for every rung plus one.
	#[usage(long, conflicts("--encoder-sessions"), value_name = "BOOL", default_missing = "true", num_args = 0..=1, require_equals = true)]
	encoder_warm: Option<bool>,

	/// Keep up to this many idle NVDEC decoders for H.264 and H.265 sources to reuse. Each
	/// allocates GPU buffers for coded pictures up to 1920x1088, whatever its stream's size.
	/// Portrait 1080x1920 and larger streams bypass the pool and open their own decoder.
	/// Other decoders ignore it. Off by default.
	#[usage(long)]
	decoder_pool: Option<std::num::NonZeroUsize>,

	/// The render node the decoder and encoders open, such as
	/// `/dev/dri/renderD129`: VA-API opens it, and NVDEC and NVENC the NVIDIA
	/// GPU behind it. Defaults to the first that encodes, decodes, and scales.
	/// Linux only.
	#[usage(
		long,
		env = "MOQ_VAAPI_DEVICE",
		value_hint = usage_rs::ValueHint::FilePath,
		conflicts("--v4l2-encoder", "--v4l2-decoder")
	)]
	pub vaapi_device: Option<std::path::PathBuf>,

	/// The V4L2 M2M encoder node, such as `/dev/video11`. Defaults to the first
	/// that encodes H.264. Linux only.
	#[usage(long, env = "MOQ_V4L2_ENCODER", value_hint = usage_rs::ValueHint::FilePath)]
	pub v4l2_encoder: Option<std::path::PathBuf>,

	/// The V4L2 M2M decoder node, such as `/dev/video10`. Defaults to the first
	/// that decodes H.264. Linux only.
	#[usage(long, env = "MOQ_V4L2_DECODER", value_hint = usage_rs::ValueHint::FilePath)]
	pub v4l2_decoder: Option<std::path::PathBuf>,
}

impl Args {
	/// The transcoder these flags describe, before its source is known.
	pub(crate) fn config(&self) -> anyhow::Result<moq_transcode::Config> {
		let mut config = moq_transcode::Config::default();
		config.audio = self.audio.iter().map(|rung| rung.0).collect();
		if self.no_video_rungs.unwrap_or_default() || !self.rungs.is_empty() {
			config.ladder =
				moq_transcode::Ladder::new(self.rungs.iter().map(|rung| rung.0)).context("invalid --rung ladder")?;
		}
		config.thumbnail = !self.no_thumbnail.unwrap_or_default() && !self.no_video_rungs.unwrap_or_default();
		config.codec_fallback = self.codec_fallback.unwrap_or_default();
		config.encoder.backend = match self.encoder.as_str() {
			"auto" => moq_video::encode::Backend::Auto,
			"hardware" => moq_video::encode::Backend::Hardware,
			"software" => moq_video::encode::Backend::Software,
			name => moq_video::encode::Backend::Named(name.to_string()),
		};
		config.decoder.backend = crate::decoder(&self.decoder);
		config.deinterlace = self.deinterlace.0;
		config.output = self.frames.0;
		if let Some(serving) = self.encoder_sessions {
			config.lifecycle = moq_transcode::Lifecycle::Limited(moq_transcode::Sessions::new(serving));
		}
		if self.encoder_warm.unwrap_or_default() {
			config.lifecycle = moq_transcode::Lifecycle::Warm {
				linger: std::time::Duration::ZERO,
			};
		}
		if let Some(max_idle) = self.decoder_pool {
			let pool = moq_video::decode::PoolConfig::new(max_idle);
			config.decoder.pool = Some(moq_video::decode::Pool::new(pool));
		}
		config.decoder.device = crate::device(&self.vaapi_device, &self.v4l2_decoder);
		config.encoder.device = crate::device(&self.vaapi_device, &self.v4l2_encoder);
		Ok(config)
	}
}

/// A `size:bitrate` or `key=value` rung.
///
/// A newtype because Usage builds a value through `FromStr`, and `Rung` is not ours.
#[derive(Clone)]
struct RungArg(moq_transcode::Rung);

impl std::str::FromStr for RungArg {
	type Err = String;

	fn from_str(arg: &str) -> Result<Self, Self::Err> {
		let (size, bitrate, codec, fps) = if let Some((size, bitrate)) = arg.split_once(':') {
			if bitrate.contains(':') {
				return Err(format!("expected size:bitrate or key=value pairs, got `{arg}`"));
			}
			(size, bitrate, None, None)
		} else {
			let mut size = None;
			let mut bitrate = None;
			let mut codec = None;
			let mut fps = None;
			for pair in arg.split(',') {
				let (key, value) = pair
					.split_once('=')
					.ok_or_else(|| format!("expected key=value, got `{pair}`"))?;
				match key {
					"size" if size.is_none() => size = Some(value),
					"bitrate" if bitrate.is_none() => bitrate = Some(value),
					"codec" if codec.is_none() => codec = Some(value),
					"fps" if fps.is_none() => fps = Some(value),
					"size" | "bitrate" | "codec" | "fps" => return Err(format!("duplicate key `{key}`")),
					_ => return Err(format!("unknown key `{key}`")),
				}
			}
			(
				size.ok_or_else(|| "missing key `size`".to_string())?,
				bitrate.ok_or_else(|| "missing key `bitrate`".to_string())?,
				codec,
				fps,
			)
		};
		let size: u32 = size.parse().map_err(|e| format!("invalid short side `{size}`: {e}"))?;
		let bitrate: u64 = bitrate
			.parse()
			.map_err(|e| format!("invalid bitrate `{bitrate}`: {e}"))?;
		let mut rung = moq_transcode::Rung::new(size, moq_net::bandwidth::Rate::from_bps(bitrate));
		rung.codec = match codec {
			None | Some("") => None,
			Some(codec) => Some(codec.parse::<moq_video::encode::Codec>().map_err(|e| e.to_string())?),
		};
		rung.max_framerate = match fps {
			None | Some("") => None,
			Some(fps) => {
				let fps: u32 = fps.parse().map_err(|e| format!("invalid fps `{fps}`: {e}"))?;
				Some(moq_video::FrameRate::new(fps, 1).map_err(|e| format!("invalid fps `{fps}`: {e}"))?)
			}
		};
		Ok(Self(rung))
	}
}

#[derive(Clone)]
struct AudioArg(moq_transcode::AudioRung);

impl std::str::FromStr for AudioArg {
	type Err = String;

	fn from_str(arg: &str) -> Result<Self, Self::Err> {
		let mut codec = None;
		let mut bitrate = None;
		let mut layout = None;
		for pair in arg.split(',') {
			let (key, value) = pair
				.split_once('=')
				.ok_or_else(|| format!("expected key=value, got `{pair}`"))?;
			match key {
				"codec" if codec.is_none() => codec = Some(value),
				"bitrate" if bitrate.is_none() => bitrate = Some(value),
				"layout" if layout.is_none() => layout = Some(value),
				"codec" | "bitrate" | "layout" => return Err(format!("duplicate key `{key}`")),
				_ => return Err(format!("unknown key `{key}`")),
			}
		}
		let codec = codec
			.ok_or_else(|| "missing key `codec`".to_string())?
			.parse::<moq_audio::encode::Codec>()
			.map_err(|e| e.to_string())?;
		let mut rung = moq_transcode::AudioRung::new(codec);
		if let Some(rate) = bitrate {
			rung.bitrate = Some(moq_net::bandwidth::Rate::from_bps(
				rate.parse().map_err(|e| format!("invalid bitrate `{rate}`: {e}"))?,
			));
		}
		rung.layout = match layout {
			Some("mono" | "1") => Some(moq_audio::Layout::Mono),
			Some("stereo" | "2") => Some(moq_audio::Layout::Stereo),
			Some(other) => return Err(format!("expected mono (1) or stereo (2), got `{other}`")),
			None => None,
		};
		Ok(Self(rung))
	}
}

#[derive(Clone, Copy)]
struct DeinterlaceArg(moq_transcode::Deinterlace);

impl std::str::FromStr for DeinterlaceArg {
	type Err = String;

	fn from_str(arg: &str) -> Result<Self, Self::Err> {
		use moq_transcode::Deinterlace;
		match arg {
			"auto" => Ok(Self(Deinterlace::Auto)),
			"off" => Ok(Self(Deinterlace::Off)),
			"always" => Ok(Self(Deinterlace::Always)),
			_ => Err(format!("expected auto, off or always, got `{arg}`")),
		}
	}
}

#[derive(Clone, Copy)]
struct OutputArg(moq_video::Output);

impl std::str::FromStr for OutputArg {
	type Err = String;

	fn from_str(arg: &str) -> Result<Self, Self::Err> {
		match arg {
			"native" => Ok(Self(moq_video::Output::Native)),
			"cpu" => Ok(Self(moq_video::Output::Cpu)),
			_ => Err(format!("expected native or cpu, got `{arg}`")),
		}
	}
}

/// Run the transcoder: subscribe to the source through the relay, publish the
/// derivative back through the same session, and serve rungs until either ends.
pub async fn run(moq: MoqSide, args: Args, net: Net) -> anyhow::Result<()> {
	let mut config = args.config()?;

	let source_path = moq_net::Path::try_from(
		moq.broadcast
			.clone()
			.context("`transcode` requires the source broadcast: pass --broadcast <name>")?,
	)?;
	if source_path.is_empty() {
		anyhow::bail!("`transcode` requires the source broadcast: pass --broadcast <name>");
	}
	let output_path = moq_net::Path::try_from(
		args.output
			.clone()
			.unwrap_or_else(|| format!("{source_path}/transcode.hang")),
	)?;

	// Publish the derivative through one origin and consume the source through
	// another, over a single auto-reconnecting session.
	let url = moq
		.target
		.url
		.clone()
		.context("`transcode` requires a relay: pass --connect <url>")?;
	let publish = moq_tokio::origin::spawn();
	let remote = moq_tokio::origin::spawn();
	let dialing = net
		.client(&moq)?
		.with_publisher(&publish)
		.with_subscriber(remote.clone())
		.connect(url);
	let check = crate::enforce_publish_grant(
		dialing.clone(),
		moq.target.tokens.clone(),
		vec![crate::ExplicitPublish::Broadcast(output_path.clone())],
	);
	let session = dialing.await.context("failed to connect")?;

	// Point the derivative catalog at the source renditions so players fetch them from the
	// source directly. An empty reference would name the derivative broadcast itself, which
	// publishes the rungs and nothing else.
	let source = source_path
		.relative(&output_path)
		.with_context(|| format!("`{output_path}` cannot reference the source broadcast `{source_path}`"))?;
	config.source = Some(source).filter(|rel| !rel.is_empty());

	let following = Following {
		origin: remote.consume(),
		publish,
		source_path,
		output_path,
		config,
	};
	// The follower stops once the session closes, whose error is the verdict.
	tokio::select! {
		result = following.run(async {
			let _ = session.closed().await;
		}) => result?,
		result = check => result?,
	}
	Ok(session.closed().await?)
}

/// Each source identity owns a fresh derivative, so its timestamps and track names never
/// describe another publisher's content on an existing broadcast.
struct Following {
	origin: moq_net::origin::Consumer,
	publish: moq_net::origin::Producer,
	source_path: moq_net::Path,
	output_path: moq_net::Path,
	config: moq_transcode::Config,
}

impl Following {
	/// Transcode each source identity as it takes over, until `stop` resolves.
	async fn run(self, stop: impl Future<Output = ()>) -> anyhow::Result<()> {
		let mut identities = crate::follow::Follower::new(&self.origin, self.source_path.clone(), stop)?;
		let mut running = None;
		loop {
			tokio::select! {
				event = identities.next() => match event {
					Some(source) => {
						let catalog = source.track(hang::Catalog::DEFAULT_NAME)?;
						let output = self.publish.route(&self.output_path, moq_net::origin::RouteOptions::hidden())?;
						let transcoder = moq_transcode::Transcoder::new(source, output.broadcast().clone(), self.config.clone())?;
						output.announce()?;
						// Drop the old ladder, cancelling its pending requests and rung tasks, only
						// once its successor is announced: the path never goes absent, so followers
						// see a Restart rather than an End.
						drop(running.take());
						tracing::info!(source = %self.source_path, output = %self.output_path, "transcoding");
						// The ladder holds its route, so the output stays announced while it runs.
						running = Some(Box::pin(async move {
							let _output = output;
							// Over a session, a relay's route covering a source without a publisher
							// is handed out as a broadcast whose catalog it refuses: an `Err` here
							// waits for the identity that takes the path over.
							let _catalog = catalog.subscribe(None).await?;
							Ok(transcoder.run().await)
						}));
					}
					None => return Ok(()),
				},
				result = async { running.as_mut().expect("guarded").await }, if running.is_some() => {
					running = None;
					let result: Result<_, moq_net::Error> = result;
					match result {
						Err(err) => {
							tracing::warn!(%err, source = %self.source_path, "catalog not served, waiting for the next identity");
						}
						Ok(Ok(moq_transcode::RunOutcome::Finished)) => {}
						// The identity ended cleanly before advertising anything to transcode.
						Ok(Ok(moq_transcode::RunOutcome::NoSource)) => {
							tracing::info!(source = %self.source_path, "ended before its media was ready, waiting for it to return");
						}
						Ok(Ok(_)) => {}
						Ok(Err(err)) => return Err(err).context("transcoding failed"),
					}
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn rungs_with_and_without_a_codec_and_fps_cap() {
		let parse = |arg: &str| arg.parse::<RungArg>().map(|rung| rung.0);
		let fps = |fps| Some(moq_video::FrameRate::new(fps, 1).unwrap());
		for (arg, size, bitrate, codec, max) in [
			("720:2500000", 720, 2_500_000, None, None),
			(
				"size=1080,bitrate=8000000,codec=h264",
				1080,
				8_000_000,
				Some(moq_video::encode::Codec::H264),
				None,
			),
			("size=720,bitrate=2500000,fps=30", 720, 2_500_000, None, fps(30)),
			("size=720,bitrate=2500000", 720, 2_500_000, None, None),
			(
				"size=720,bitrate=2000000,codec=h265,fps=25",
				720,
				2_000_000,
				Some(moq_video::encode::Codec::H265),
				fps(25),
			),
			(
				"size=720,bitrate=1500000,codec=av1",
				720,
				1_500_000,
				Some(moq_video::encode::Codec::Av1),
				None,
			),
		] {
			let mut expected = moq_transcode::Rung::new(size, moq_net::bandwidth::Rate::from_bps(bitrate));
			expected.codec = codec;
			expected.max_framerate = max;
			assert_eq!(parse(arg).unwrap(), expected, "{arg}");
		}
		for arg in [
			"720",
			"720:2500000:h264",
			"size=720,bitrate=2500000,codec=vp9",
			"size=720,bitrate=2500000,fps=0",
			"size=720,bitrate=2500000,size=360",
			"size=720,bitrate=2500000,wat=1",
		] {
			assert!(parse(arg).is_err(), "{arg}");
		}
	}

	#[test]
	fn audio_layouts_with_and_without_a_bitrate() {
		for (name, count, layout) in [
			("mono", 1, moq_audio::Layout::Mono),
			("stereo", 2, moq_audio::Layout::Stereo),
		] {
			for arg in [
				format!("codec=opus,layout={name}"),
				format!("codec=opus,layout={count}"),
			] {
				let rung = arg.parse::<AudioArg>().unwrap().0;
				assert_eq!(rung.layout, Some(layout));
				assert_eq!(rung.bitrate, None);
			}
			for arg in [
				format!("codec=opus,bitrate=32000,layout={name}"),
				format!("codec=opus,bitrate=32000,layout={count}"),
			] {
				let rung = arg.parse::<AudioArg>().unwrap().0;
				assert_eq!(rung.layout, Some(layout));
				assert_eq!(rung.bitrate.unwrap().as_bps(), 32_000);
			}
		}
		assert!("codec=opus,bitrate=32000,layout=6".parse::<AudioArg>().is_err());
	}

	/// A pending source catalog is a real run even before an encoder is needed. Replacing
	/// that source must retire the old derivative and announce a fresh identity immediately.
	#[tokio::test(start_paused = true)]
	async fn a_source_restart_replaces_the_derivative_while_its_catalog_is_pending() {
		restart(true).await;
	}

	#[tokio::test(start_paused = true)]
	async fn a_source_restart_under_the_handle_identity_also_creates_a_new_derivative() {
		restart(false).await;
	}

	/// `named` announces each source under an identity its options name, rather than the one
	/// its route mints.
	async fn restart(named: bool) {
		let origin = moq_tokio::origin::spawn();
		let publish = moq_tokio::origin::spawn();
		let options = || {
			let options = moq_net::origin::RouteOptions::default();
			if named {
				options.with_identity(moq_net::Identity::random(), 0)
			} else {
				options
			}
		};
		let old = origin.route("source", options()).unwrap();
		let _old_dynamic = old.broadcast().requests();
		let mut derivatives = publish.consume().follow("derived", None).unwrap();
		let mut routes = publish.consume().routes();
		let following = Following {
			origin: origin.consume(),
			publish: publish.clone(),
			source_path: moq_net::Path::from_static("source"),
			output_path: moq_net::Path::from_static("derived"),
			config: Default::default(),
		};
		let task = tokio::spawn(following.run(std::future::pending()));
		let first = next(&mut derivatives).await;
		assert_eq!(next_route(&mut routes).await, moq_net::origin::RouteKind::Start);
		let mut old_catalog = first
			.track(hang::Catalog::DEFAULT_NAME)
			.unwrap()
			.subscribe(None)
			.await
			.unwrap();
		let new = origin.route("source", options()).unwrap();
		let _new_dynamic = new.broadcast().requests();
		let second = next(&mut derivatives).await;
		assert!(!first.is_clone(&second));
		assert_ne!(first.info().identity, second.info().identity);
		assert!(first.is_closed(), "the superseded ladder is retired");
		assert_eq!(
			next_route(&mut routes).await,
			moq_net::origin::RouteKind::Restart,
			"the derivative path never goes absent across a source restart"
		);
		// Dropped with its ladder, the retired catalog ends with an error: a clean end would tell
		// readers the content finished rather than moved to the new identity.
		loop {
			match old_catalog.recv_group().await {
				Ok(Some(_)) => continue,
				Err(_) => break,
				Ok(None) => panic!("the retired catalog ended cleanly"),
			}
		}
		assert!(!second.is_closed(), "the new ladder serves immediately");
		assert!(
			!old.broadcast().consume().is_closed(),
			"replacement does not close the source publisher"
		);
		task.abort();
		assert!(task.await.unwrap_err().is_cancelled());
	}

	/// Over a relay, a route covering the source before its publisher starts refuses its catalog:
	/// the command waits, and transcodes the publisher that takes the path over.
	#[tokio::test(start_paused = true)]
	async fn a_relayed_refusal_waits_for_the_publisher() {
		let relay = moq_tokio::origin::spawn();
		let claim = relay.claim("source", moq_net::origin::RouteOptions::default()).unwrap();
		let (origin, _sessions) = crate::follow::test::relayed(&relay, Default::default()).await;
		let publish = moq_tokio::origin::spawn();
		let mut derivatives = publish.consume().follow("derived", None).unwrap();
		let following = Following {
			origin: origin.consume(),
			publish: publish.clone(),
			source_path: moq_net::Path::from_static("source"),
			output_path: moq_net::Path::from_static("derived"),
			config: Default::default(),
		};
		let task = tokio::spawn(following.run(std::future::pending()));
		let provisional = next(&mut derivatives).await;

		let request = kio::clock::timeout(std::time::Duration::from_secs(10), claim.requested())
			.await
			.expect("the catalog reaches the claim")
			.unwrap();
		request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
		// Idle until the refusal reached the command and it waits for the next identity.
		kio::clock::sleep(std::time::Duration::from_secs(1)).await;
		assert!(!task.is_finished(), "a relayed refusal ended the command");

		let source = relay.route("source", moq_net::origin::RouteOptions::default()).unwrap();
		let _catalog = moq_mux::catalog::Producer::new(&mut source.broadcast().clone(), Default::default()).unwrap();
		source.announce().unwrap();
		let derivative = next(&mut derivatives).await;
		assert!(!provisional.is_clone(&derivative));
		assert!(!task.is_finished());
		task.abort();
	}

	/// A source that finishes its catalog before advertising any video is a clean end, so the
	/// command keeps following and the next identity still gets a ladder.
	#[tokio::test(start_paused = true)]
	async fn a_source_ending_before_its_video_waits_for_the_next_identity() {
		let origin = moq_tokio::origin::spawn();
		let publish = moq_tokio::origin::spawn();
		let old = origin
			.route("source", moq_net::origin::RouteOptions::default())
			.unwrap();
		let mut catalog = moq_mux::catalog::Producer::new(&mut old.broadcast().clone(), Default::default()).unwrap();
		let mut derivatives = publish.consume().follow("derived", None).unwrap();
		let following = Following {
			origin: origin.consume(),
			publish: publish.clone(),
			source_path: moq_net::Path::from_static("source"),
			output_path: moq_net::Path::from_static("derived"),
			config: Default::default(),
		};
		let task = tokio::spawn(following.run(std::future::pending()));
		let first = next(&mut derivatives).await;

		catalog.finish().unwrap();
		kio::clock::timeout(std::time::Duration::from_secs(1), first.closed())
			.await
			.expect("the ladder outlived its source's end");
		assert!(!task.is_finished(), "a clean end stopped following");

		let new = origin
			.route("source", moq_net::origin::RouteOptions::default())
			.unwrap();
		let _new_dynamic = new.broadcast().requests();
		let second = next(&mut derivatives).await;
		assert!(!first.is_clone(&second));
		task.abort();
		assert!(task.await.unwrap_err().is_cancelled());
	}

	/// How the next change to the output path's route is announced.
	async fn next_route(routes: &mut moq_net::origin::Routes) -> moq_net::origin::RouteKind {
		let event = kio::clock::timeout(std::time::Duration::from_secs(1), routes.next())
			.await
			.expect("no route change was announced")
			.expect("the route stream ended");
		assert_eq!(event.announce.prefix.as_str(), "derived");
		event.kind
	}

	/// The next derivative identity announced at the output path.
	async fn next(identities: &mut moq_net::origin::Following) -> moq_net::broadcast::Consumer {
		let start = async {
			loop {
				if let Some(broadcast) = identities.available().await.unwrap() {
					return broadcast;
				}
			}
		};
		kio::clock::timeout(std::time::Duration::from_secs(1), start)
			.await
			.expect("no derivative identity was announced")
	}
}
