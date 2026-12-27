use super::*;
use hang::catalog::{AAC, AudioCodec, AudioConfig, Catalog, H264, VideoConfig};

fn formats() -> [ExportMode; 3] {
	[
		ExportMode::Mp4 {
			output: "out.mp4".into(),
			max_delay: None,
			fragment_duration: None,
		},
		ExportMode::Fmp4 {
			max_delay: None,
			fragment_duration: None,
		},
		ExportMode::Mkv {
			delay: None,
			fragment_duration: None,
		},
	]
}

async fn snapshot(mode: ExportMode, mixed: bool, name: Option<&str>) -> anyhow::Result<Catalog> {
	let origin = moq_tokio::origin::spawn();
	let publication = origin.route("demo", moq_net::origin::RouteOptions::hidden()).unwrap();
	let mut producer = catalog::Producer::<()>::new(&mut publication.broadcast().clone(), Default::default()).unwrap();
	let mut catalog = producer.modify(None).unwrap();
	catalog
		.audio
		.renditions
		.insert("dolby".into(), AudioConfig::new(AudioCodec::Ac3, 48_000, 2));
	if mixed {
		catalog.audio.renditions.insert(
			"aac".into(),
			AudioConfig::new(AudioCodec::AAC(AAC { profile: 2 }), 48_000, 2),
		);
		catalog.video.renditions.insert(
			"video".into(),
			VideoConfig::new(H264 {
				profile: 0x42,
				constraints: 0,
				level: 0x1e,
				in_band: true,
			}),
		);
	}
	drop(catalog);
	publication.announce().unwrap();
	let consumer = origin.consume();
	let resolved = consumer
		.follow("demo", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let args = SubscribeArgs {
		mode,
		catalog: None,
		select: SelectArgs {
			audio_name: name.map(str::to_owned),
			..Default::default()
		},
	};
	let mut subscribe = Subscribe::new(moq_mux::Source::new(consumer, resolved), CatalogFormat::Hang);
	let mut stream = subscribe.stream(&args).await.unwrap();
	Ok(stream.next().await?.unwrap().value)
}

#[tokio::test(start_paused = true)]
async fn default_export_skips_dolby() {
	for format in formats() {
		let catalog = snapshot(format, true, None).await.unwrap();
		assert_eq!(catalog.audio.renditions.keys().collect::<Vec<_>>(), ["aac"]);
		assert!(catalog.video.renditions.contains_key("video"));
	}
}

#[tokio::test(start_paused = true)]
async fn explicit_dolby_fails_even_with_video() {
	for format in formats() {
		assert!(snapshot(format, true, Some("dolby")).await.is_err());
	}
}

#[tokio::test(start_paused = true)]
async fn dolby_alone_fails() {
	for format in formats() {
		assert!(snapshot(format, false, None).await.is_err());
	}
}

/// A five-second constant-rate capture.
const CBR: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/bbb5s_cbr.ts");

/// A sink that takes nothing until it is flushed, as a pipe's reader sees a buffered writer.
#[derive(Clone, Default)]
struct Pipe(std::rc::Rc<std::cell::RefCell<PipeState>>);

#[derive(Default)]
struct PipeState {
	buffered: Vec<u8>,
	/// What each flush let through, and when.
	delivered: Vec<(kio::clock::Instant, Vec<u8>)>,
}

impl tokio::io::AsyncWrite for Pipe {
	fn poll_write(
		self: std::pin::Pin<&mut Self>,
		_: &mut std::task::Context<'_>,
		buf: &[u8],
	) -> std::task::Poll<std::io::Result<usize>> {
		self.0.borrow_mut().buffered.extend_from_slice(buf);
		std::task::Poll::Ready(Ok(buf.len()))
	}

	fn poll_flush(
		self: std::pin::Pin<&mut Self>,
		_: &mut std::task::Context<'_>,
	) -> std::task::Poll<std::io::Result<()>> {
		let mut state = self.0.borrow_mut();
		let bytes = std::mem::take(&mut state.buffered);
		state.delivered.push((kio::clock::now(), bytes));
		std::task::Poll::Ready(Ok(()))
	}

	fn poll_shutdown(
		self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
	) -> std::task::Poll<std::io::Result<()>> {
		self.poll_flush(cx)
	}
}

/// A reader sees each complete chunk before the exporter is asked for another.
#[tokio::test(start_paused = true)]
async fn stdout_flushes_each_chunk() {
	let pipe = Pipe::default();
	let mut chunks = [Bytes::from_static(b"header"), Bytes::from_static(b"frame")].into_iter();
	write_chunks(pipe.clone(), |_| {
		assert!(pipe.0.borrow().buffered.is_empty());
		Poll::Ready(Ok(chunks.next()))
	})
	.await
	.unwrap();
	let state = pipe.0.borrow();
	let delivered: Vec<_> = state.delivered.iter().map(|(_, bytes)| bytes.as_slice()).collect();
	assert_eq!(delivered, [b"header".as_slice(), b"frame"]);
}

/// The PCR a packet carries, in 27 MHz ticks.
fn pcr(packet: &[u8]) -> Option<u64> {
	if packet[3] & 0x20 == 0 || packet[4] < 7 || packet[5] & 0x10 == 0 {
		return None;
	}
	let base =
		packet[6..10].iter().fold(0, |base, byte| base << 8 | u64::from(*byte)) << 1 | u64::from(packet[10] >> 7);
	Some(base * 300 + (u64::from(packet[10] & 1) << 8 | u64::from(packet[11])))
}

/// `export ts` hands stdout each run as the exporter releases it: every PCR reaches the pipe's
/// reader within the 10 ms `test/ts/pcr-timing.py` allows of when its value says, with or without `--passthrough`.
/// `test/ts/run.sh --sim` grades the exporters themselves, which this loop could still hold back.
#[tokio::test(start_paused = true)]
async fn ts_reaches_stdout_as_it_is_released() {
	use moq_mux::container::ts;

	for passthrough in [false, true] {
		let origin = moq_tokio::origin::spawn();
		let publish = {
			let origin = origin.clone();
			async move {
				let (start, bytes_per_second) = (kio::clock::now(), CBR.len() as f64 / 5.0);
				let route = origin.route("demo", moq_net::origin::RouteOptions::hidden()).unwrap();
				let mut whole = passthrough.then(|| {
					let config = catalog::Config::default().with_catalog(Catalog::<ts::Ext>::default());
					let catalog = catalog::Producer::new(&mut route.broadcast().clone(), config).unwrap();
					let import = ts::Passthrough::new(route.broadcast().clone(), catalog.reserve()).unwrap();
					route.announce().unwrap();
					(import, catalog)
				});
				let mut demuxed = (!passthrough).then(|| {
					let name = moq_net::Path::new("demo").unwrap();
					ts::Republish::new(origin, name, moq_net::Identity::random(), Default::default()).unwrap()
				});
				for (i, chunk) in CBR.chunks(7 * 188).enumerate() {
					let due = std::time::Duration::from_secs_f64((i * 7 * 188) as f64 / bytes_per_second);
					kio::clock::sleep_until(start.saturating_add(due)).await;
					if let Some((import, _)) = &mut whole {
						import.decode(chunk).unwrap();
					}
					if let Some(import) = &mut demuxed {
						assert!(import.decode_at(chunk, None).unwrap().is_none());
					}
				}
				let whole = whole.map(|(import, mut catalog)| {
					let finished = import.finish().unwrap();
					catalog.finish().unwrap();
					(finished, catalog, route)
				});
				// Held so the finished tracks stay servable.
				(whole, demuxed.map(|import| import.finish().unwrap()))
			}
		};
		let pipe = Pipe::default();
		let export = async {
			let consumer = origin.consume();
			let resolved = consumer
				.follow("demo", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap();
			let args = SubscribeArgs {
				mode: ExportMode::Ts {
					delay: Some(Duration::from_secs(1)),
					follow: Duration::ZERO,
					stitch: false,
					mode: if passthrough {
						TsMode::Passthrough { rtp: None }
					} else {
						TsMode::Semantic {
							mux_rate: None,
							tracks: Vec::new(),
						}
					},
				},
				catalog: None,
				select: SelectArgs::default(),
			};
			let subscribe = Subscribe::new(moq_mux::Source::new(consumer, resolved), CatalogFormat::Hang);
			subscribe.run(args, pipe.clone()).await.unwrap();
		};
		let _held = futures_util::future::join(publish, export).await;

		let state = pipe.0.borrow();
		assert!(state.buffered.is_empty(), "bytes were never flushed");
		let pcrs: Vec<_> = (state.delivered.iter())
			.flat_map(|(at, bytes)| bytes.chunks(188).filter_map(pcr).map(|pcr| (*at, pcr)))
			.collect();
		assert!(pcrs.len() > 100, "{} PCRs, passthrough {passthrough}", pcrs.len());
		let (origin_at, origin_pcr) = pcrs[0];
		for (at, pcr) in &pcrs {
			let released = at.duration_since(origin_at).as_secs_f64();
			let asserted = (pcr - origin_pcr) as f64 / 27e6;
			let error = (released - asserted) * 1e3;
			assert!(
				error.abs() <= 10.0,
				"PCR at {asserted:.3} s reached the pipe {error:.3} ms off it, passthrough {passthrough}"
			);
		}
	}
}

/// Frames in each two-second group.
const GOP: u64 = 4;

/// Frame `index` of an H.264 track, whose slice names it.
fn numbered(index: u64) -> moq_mux::container::Frame {
	let keyframe = index.is_multiple_of(GOP);
	let mut payload = Vec::new();
	if keyframe {
		payload.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f, 0xde, 0xad, 0xbe, 0xef]);
		payload.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80]);
	}
	payload.extend_from_slice(&[0, 0, 0, 1, if keyframe { 0x65 } else { 0x41 }, 0x88]);
	payload.extend_from_slice(format!("#{index:06}#").as_bytes());
	let timestamp = moq_net::Timestamp::from_millis(index * 2000 / GOP).unwrap();
	moq_mux::container::Frame::new(timestamp, payload).with_keyframe(keyframe)
}

/// The frames named in `bytes`, in order.
fn named(bytes: &[u8]) -> Vec<u64> {
	(bytes.windows(8))
		.filter(|w| w[0] == b'#' && w[7] == b'#' && w[1..7].iter().all(u8::is_ascii_digit))
		.map(|w| std::str::from_utf8(&w[1..7]).unwrap().parse().unwrap())
		.collect()
}

type Media = moq_mux::container::Producer<moq_mux::catalog::hang::Wire, VideoConfig>;

/// A broadcast of one H.264 track, whose groups are kept for `max_age`.
fn numbered_track(
	broadcast: &moq_net::broadcast::Producer,
	max_age: Option<Duration>,
) -> (catalog::Producer<()>, Media) {
	let mut config = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1f,
		in_band: true,
	});
	config.coded_width = Some(320);
	config.coded_height = Some(240);
	config.framerate = Some(2.0);
	let catalog = catalog::Producer::<()>::new(&mut broadcast.clone(), Default::default()).unwrap();
	let info = hang::container::track_info(hang::catalog::PRIORITY.video).with_max_age(max_age);
	let track = broadcast.create_track("video", info).unwrap();
	let wire = moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video);
	let media = catalog.video(track, wire, config).unwrap();
	(catalog, media)
}

/// The frames `moq export <args>` writes of the broadcast at `path`.
async fn exported(origin: &moq_net::origin::Producer, path: &str, args: &[&str]) -> anyhow::Result<Vec<u64>> {
	Ok(named(&export_bytes(origin, path, args).await?))
}

async fn export_bytes(origin: &moq_net::origin::Producer, path: &str, args: &[&str]) -> anyhow::Result<Vec<u8>> {
	use crate::args::{Command, Invocation};

	let dir = tempfile::tempdir().unwrap();
	let output = dir.path().join("out.mp4");
	let mut argv = vec!["moq", "export", "--broadcast", path];
	argv.extend_from_slice(args);
	if args[0] == "mp4" {
		argv.extend(["--output", output.to_str().unwrap()]);
	}
	let invocation = Invocation::try_parse_from(argv).unwrap();
	let Command::Export(export) = &invocation.stages[0] else {
		panic!("expected export")
	};
	let options = export
		.sink
		.subscribe(export.catalog_format, export.select.clone())
		.unwrap();
	let consumer = origin.consume();
	let resolved = (consumer.follow(path, None).unwrap().available().await)
		.unwrap()
		.unwrap();
	let subscribe = Subscribe::new(moq_mux::Source::new(consumer, resolved), CatalogFormat::Hang);
	let mut written = Vec::new();
	match options.mode {
		ExportMode::Ts { .. } => {
			let pipe = Pipe::default();
			let start = kio::clock::now();
			subscribe.run(options, pipe.clone()).await?;
			let mut first = None;
			let mut last = None;
			let unpaced = args.contains(&"0s");
			for (at, bytes) in &pipe.0.borrow().delivered {
				written.extend_from_slice(bytes);
				for ticks in bytes.as_chunks::<188>().0.iter().filter_map(|packet| pcr(packet)) {
					let (origin, base) = *first.get_or_insert((*at, ticks));
					if !unpaced {
						let elapsed = at.duration_since(origin).as_secs_f64();
						// A recording starting at PTS zero wraps the 33-bit PCR base during preroll.
						let wrap = (1_u64 << 33) * 300;
						let media = ((ticks + wrap - base) % wrap) as f64 / 27e6;
						assert!(
							(elapsed - media).abs() <= 0.010,
							"{args:?}: {elapsed} s at PCR {media} s"
						);
					}
					last = Some(ticks);
				}
			}
			assert_ne!(last.unwrap(), first.unwrap().1, "expected advancing PCRs");
			if unpaced {
				assert!(
					start.elapsed() < Duration::from_secs(1),
					"{args:?} waited {:?}",
					start.elapsed()
				);
			}
		}
		ExportMode::Mp4 { .. } => {
			subscribe.run(options, tokio::io::sink()).await?;
			written = std::fs::read(output).unwrap();
		}
		_ => subscribe.run(options, &mut written).await?,
	}
	Ok(written)
}

/// Record a finished broadcast, then serve it through the same archive import as the CLI.
async fn serve_recording(
	store: url::Url,
	source: moq_net::broadcast::Producer,
) -> (moq_net::origin::Producer, tokio::task::JoinHandle<anyhow::Result<()>>) {
	let (object_store, root) = object_store::parse_url(&store).unwrap();
	let object_store: std::sync::Arc<dyn object_store::ObjectStore> = object_store.into();
	let object_store = moq_archive::Store::new(object_store, root);
	let recording = moq_archive::Producer::new(object_store, source.consume(), Default::default()).run();
	let end = async {
		kio::clock::sleep(Duration::from_secs(5)).await;
		source.close();
	};
	let (recorded, ()) = tokio::join!(recording, end);
	recorded.unwrap();

	let origin = moq_tokio::origin::spawn();
	let args = crate::archive::ImportArgs { store, refresh: None };
	let import = crate::archive::import(origin.clone(), "vod".into(), args, moq_net::Identity::random());
	let import = tokio::spawn(import);
	(origin, import)
}

#[tokio::test(start_paused = true)]
async fn passthrough_replays_every_archived_packet() {
	use moq_mux::container::ts;

	let dir = tempfile::tempdir().unwrap();
	let store = url::Url::from_directory_path(dir.path()).unwrap();
	let mut source = moq_net::broadcast::Info::new().produce();
	let config = catalog::Config::default().with_catalog(Catalog::<ts::Ext>::default());
	let mut catalog = catalog::Producer::new(&mut source, config).unwrap();
	let mut import = ts::Passthrough::new(source.clone(), catalog.reserve()).unwrap();
	import.decode(CBR).unwrap();
	let name = import.track().to_owned();
	let _finished = import.finish().unwrap();
	catalog.finish().unwrap();

	// The importer keeps packets from its first random access point on.
	let subscription = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]);
	let mut track = source
		.consume()
		.track(&name)
		.unwrap()
		.subscribe(subscription)
		.await
		.unwrap()
		.ordered();
	let mut admitted = Vec::new();
	while let Some(mut group) = track.next_group().await.unwrap() {
		while let Some(frame) = group.read_frame().await.unwrap() {
			admitted.extend_from_slice(&frame.payload);
		}
	}
	assert!(!admitted.is_empty() && CBR.ends_with(&admitted));
	let (origin, task) = serve_recording(store, source).await;
	for uptime in [0, 1, 35, 3600] {
		kio::clock::sleep(Duration::from_secs(uptime)).await;
		for delay in [&[][..], &["--delay", "1s"], &["--delay", "0s"]] {
			let args = [&["ts", "--passthrough"][..], delay].concat();
			let read = export_bytes(&origin, "vod", &args).await.unwrap();
			assert!(
				read == admitted,
				"{args:?} after {uptime} s: {} of {} bytes",
				read.len(),
				admitted.len()
			);
		}
	}
	task.abort();
}

/// An export reads a whole recording however long its server has been up, although every group but
/// the newest was superseded as the server opened the track. `--max-delay` still joins live.
/// TS paces recordings unless the delay is zero.
#[tokio::test(start_paused = true)]
async fn an_export_reads_a_recording_from_the_start() {
	// Longer than the 30 s a media track is kept by default.
	const FRAMES: u64 = 40 * GOP;

	let dir = tempfile::tempdir().unwrap();
	let store = url::Url::from_directory_path(dir.path()).unwrap();
	let source = moq_net::broadcast::Info::new().produce();
	let (mut catalog, mut media) = numbered_track(&source, None);
	for index in 0..FRAMES {
		media.write(numbered(index)).unwrap();
	}
	let _media = media.finish().unwrap();
	catalog.finish().unwrap();
	let (origin, import) = serve_recording(store, source).await;
	let whole: Vec<u64> = (0..FRAMES).collect();
	for uptime in [0, 1, 35, 3600] {
		kio::clock::sleep(Duration::from_secs(uptime)).await;
		for args in [&["ts"][..], &["ts", "--delay", "1s"], &["ts", "--delay", "0s"]] {
			let read = exported(&origin, "vod", args).await.unwrap();
			assert_eq!(read, whole, "{args:?}, {uptime} s later");
		}
		for (format, live) in [
			("fmp4", ["--max-delay", "500ms"]),
			("mp4", ["--max-delay", "500ms"]),
			("h264", ["--max-delay", "500ms"]),
			("mkv", ["--delay", "0s"]),
			("flv", ["--delay", "0s"]),
		] {
			let started = kio::clock::now();
			let read = exported(&origin, "vod", &[format]).await.unwrap();
			assert_eq!(read, whole, "{format}, {uptime} s later");
			assert!(
				started.elapsed() < Duration::from_secs(5),
				"{format} was paced: {:?}",
				started.elapsed()
			);
			let live = exported(&origin, "vod", &[&[format][..], &live].concat())
				.await
				.unwrap();
			assert_eq!(
				live,
				whole[whole.len() - GOP as usize..],
				"{format} live, {uptime} s later"
			);
		}
		// The last group was sent whole, so all of it but its last frame is older than the delay.
		for format in ["mkv", "flv"] {
			let err = exported(&origin, "vod", &[format, "--delay", "500ms"])
				.await
				.unwrap_err();
			assert!(
				matches!(err.downcast_ref(), Some(moq_mux::Error::EmptyTrack { .. })),
				"{format} paced, {uptime} s later: {err}"
			);
		}
	}
	import.abort();
}

/// An export of a live broadcast starts at the oldest group held and catches up to the live edge.
/// `--max-delay` and `--delay` still join at the live edge.
#[tokio::test(start_paused = true)]
async fn an_export_records_a_live_broadcast_from_the_oldest_group() {
	const JOINED: u64 = 10 * GOP;
	const FRAMES: u64 = 15 * GOP;

	for (args, start) in [
		(&["fmp4"][..], 0),
		(&["fmp4", "--max-delay", "500ms"], JOINED - GOP),
		(&["mkv"], 0),
		(&["mkv", "--delay", "0s"], JOINED - GOP),
		(&["flv"], 0),
		(&["flv", "--delay", "0s"], JOINED - GOP),
	] {
		let origin = moq_tokio::origin::spawn();
		let route = origin.route("live", moq_net::origin::RouteOptions::hidden()).unwrap();
		let (mut catalog, mut media) = numbered_track(route.broadcast(), Some(hang::container::MAX_AGE));
		route.announce().unwrap();
		let interval = Duration::from_millis(2000 / GOP);
		for index in 0..JOINED {
			media.write(numbered(index)).unwrap();
			kio::clock::sleep(interval).await;
		}
		let rest = async {
			for index in JOINED..FRAMES {
				kio::clock::sleep(interval).await;
				media.write(numbered(index)).unwrap();
			}
			catalog.finish().unwrap();
			// Held so the finished track stays servable.
			media.finish().unwrap()
		};
		let (read, _media) = tokio::join!(exported(&origin, "live", args), rest);
		assert_eq!(read.unwrap(), (start..FRAMES).collect::<Vec<_>>(), "{args:?}");
	}
}

/// An export joins the catalog subscription that showed its broadcast is served, rather than
/// asking the relay for the catalog again.
#[tokio::test(start_paused = true)]
async fn an_export_asks_for_the_catalog_once() {
	use crate::args::{Command, Invocation};
	use moq_net::stats;

	for argv in [&["ts"][..], &["ts", "--passthrough"], &["fmp4"]] {
		let relay = moq_tokio::origin::spawn();
		let route = relay.route("demo", moq_net::origin::RouteOptions::default()).unwrap();
		let _catalog = catalog::Producer::<()>::new(&mut route.broadcast().clone(), Default::default()).unwrap();
		route.announce().unwrap();
		let registry = stats::Registry::new(Default::default());
		let session = stats::SessionInfo::new(moq_net::Path::from_static(""));
		let session = registry.tier(stats::Tier::default()).session(session);
		let (origin, _sessions) = crate::follow::test::relayed(&relay, session).await;

		let path = moq_net::Path::from_static("demo");
		let format = CatalogFormat::Hang;
		let (source, probe) = crate::follow::serving(&origin.consume(), path, format, std::future::pending())
			.await
			.unwrap()
			.unwrap();
		let invocation =
			Invocation::try_parse_from([&["moq", "export", "--broadcast", "demo"][..], argv].concat()).unwrap();
		let Command::Export(export) = &invocation.stages[0] else {
			panic!("expected export")
		};
		let args = export
			.sink
			.subscribe(export.catalog_format, export.select.clone())
			.unwrap();
		let export = Subscribe::new(source, format).with_probe(probe);
		// The session runs before the export opens its catalog, as it can on another thread.
		kio::clock::sleep(Duration::from_secs(1)).await;
		// The empty catalog lists nothing to write, so the export waits on it.
		assert!(
			kio::clock::timeout(Duration::from_secs(1), export.run(args, tokio::io::sink()))
				.await
				.is_err(),
			"{argv:?}"
		);

		let traffic = registry.snapshot().traffic();
		let subscriptions: u64 = (traffic.iter())
			.filter(|(_, role, _)| *role == stats::Role::Publisher)
			.map(|(_, _, traffic)| traffic.subscriptions_started)
			.sum();
		assert_eq!(subscriptions, 1, "{argv:?}");
	}
}

/// Without a max delay an export writes every track the catalog listed, each up to where it was
/// replaced or removed. With one it joins what the catalog lists last.
#[tokio::test(start_paused = true)]
async fn an_export_follows_the_catalog_through_a_recording() {
	for removed in [false, true] {
		follow_the_catalog(removed).await;
	}
}

async fn follow_the_catalog(removed: bool) {
	const SWAP: u64 = 3 * GOP;
	const REMOVED: u64 = 6 * GOP;
	const FRAMES: u64 = 8 * GOP;

	let origin = moq_tokio::origin::spawn();
	let route = origin.route("vod", moq_net::origin::RouteOptions::hidden()).unwrap();
	let mut catalog = catalog::Producer::<()>::new(&mut route.broadcast().clone(), Default::default()).unwrap();
	let mut kept = Vec::new();
	let codecs: [(&str, hang::catalog::VideoCodec); 2] = [
		(
			"h264",
			H264 {
				profile: 0x42,
				constraints: 0xc0,
				level: 0x1f,
				in_band: true,
			}
			.into(),
		),
		("h265", "hev1.1.6.L93.B0".parse().unwrap()),
	];
	// Each codec's first track, then the one that replaces it, whose frames number on from `FRAMES`.
	// Both go on past where the catalog drops them.
	for (codec, _) in &codecs {
		for (index, base) in [("0", 0), ("1", FRAMES)] {
			let info = hang::container::track_info(hang::catalog::PRIORITY.video);
			let track = (route.broadcast())
				.create_track(format!("{codec}/{index}"), info)
				.unwrap();
			let wire = moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video);
			let mut media = moq_mux::container::Producer::new(track, wire);
			for index in 0..FRAMES {
				let named = numbered(base + index);
				let timestamp = numbered(index).timestamp;
				let frame = moq_mux::container::Frame::new(timestamp, named.payload).with_keyframe(named.keyframe);
				media.write(frame).unwrap();
			}
			kept.push(media.finish().unwrap());
		}
	}
	let snapshots = [(0, Some("0")), (SWAP, Some("1")), (REMOVED, None)];
	for (frame, index) in snapshots.into_iter().take(if removed { 3 } else { 2 }) {
		let edit = |catalog: &mut Catalog| {
			catalog.video.renditions.clear();
			for (name, codec) in &codecs {
				let Some(index) = index else { continue };
				let mut config = VideoConfig::new(codec.clone());
				(config.coded_width, config.coded_height) = (Some(320), Some(240));
				config.framerate = Some(2.0);
				config.track = Some(format!("{name}/{index}"));
				catalog.video.renditions.insert(name.to_string(), config);
			}
		};
		catalog.mutate(edit, numbered(frame).timestamp).unwrap();
	}
	catalog.finish().unwrap();
	route.announce().unwrap();

	let end = if removed { REMOVED } else { FRAMES };
	let whole: Vec<u64> = (0..SWAP).chain(FRAMES + SWAP..FRAMES + end).collect();
	// The two containers take one video rendition, the best ranked.
	for format in ["fmp4", "mp4", "h264", "h265"] {
		let export = async |args: &[&str]| {
			let mut read = exported(&origin, "vod", args).await.unwrap();
			read.sort();
			read
		};
		assert_eq!(export(&[format]).await, whole, "{format}, {removed}");
		// The last catalog of the other recording lists nothing to join.
		if !removed {
			let newest = &whole[whole.len() - GOP as usize..];
			let live = export(&[format, "--max-delay", "500ms"]).await;
			assert_eq!(live, newest, "{format} live");
		}
	}
}
