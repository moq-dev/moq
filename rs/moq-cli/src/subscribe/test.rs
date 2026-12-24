use super::*;
use hang::catalog::{AAC, AudioCodec, AudioConfig, Catalog, H264, VideoConfig};

const FORMATS: [SubscribeFormat; 3] = [SubscribeFormat::Mp4, SubscribeFormat::Fmp4, SubscribeFormat::Mkv];

async fn snapshot(format: SubscribeFormat, mixed: bool, name: Option<&str>) -> anyhow::Result<Catalog> {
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
		format,
		max_delay: Duration::ZERO,
		delay: None,
		follow: Duration::ZERO,
		stitch: false,
		fragment_duration: None,
		mux_rate: None,
		tracks: Vec::new(),
		passthrough: false,
		rtp: None,
		output: None,
		catalog: None,
		select: SelectArgs {
			audio_name: name.map(str::to_owned),
			..Default::default()
		},
	};
	let subscribe = Subscribe::new(moq_mux::Source::new(consumer, resolved), CatalogFormat::Hang, args);
	let mut stream = subscribe.stream().await.unwrap();
	Ok(stream.next().await?.unwrap().value)
}

#[tokio::test(start_paused = true)]
async fn default_export_skips_dolby() {
	for format in FORMATS {
		let catalog = snapshot(format, true, None).await.unwrap();
		assert_eq!(catalog.audio.renditions.keys().collect::<Vec<_>>(), ["aac"]);
		assert!(catalog.video.renditions.contains_key("video"));
	}
}

#[tokio::test(start_paused = true)]
async fn explicit_dolby_fails_even_with_video() {
	for format in FORMATS {
		assert!(snapshot(format, true, Some("dolby")).await.is_err());
	}
}

#[tokio::test(start_paused = true)]
async fn dolby_alone_fails() {
	for format in FORMATS {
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
				format: SubscribeFormat::Ts,
				max_delay: Duration::ZERO,
				delay: Some(Duration::from_secs(1)),
				follow: Duration::ZERO,
				stitch: false,
				fragment_duration: None,
				mux_rate: None,
				tracks: Vec::new(),
				passthrough,
				rtp: None,
				output: None,
				catalog: None,
				select: SelectArgs::default(),
			};
			let subscribe = Subscribe::new(moq_mux::Source::new(consumer, resolved), CatalogFormat::Hang, args);
			match passthrough {
				true => subscribe.write_ts_passthrough(pipe.clone()).await,
				false => subscribe.write_ts(pipe.clone()).await,
			}
			.unwrap();
		};
		let _held = futures::future::join(publish, export).await;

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
