//! Audio-only ingest, live and historical demand, and playback by the native audio consumer.

use bytes::{Bytes, BytesMut};
use hang::catalog::{Audio, AudioCodec, AudioConfig};
use moq_audio::{decode, encode};
use moq_mux::catalog::Stream as _;
use moq_net::{Timestamp, broadcast, frame::Frame, track};
use moq_transcode::{AudioRung, Config, Transcoder};

const AAC: &[u8] = include_bytes!("../../moq-audio/src/decode/test_data/aac-44100-stereo.mp4");
/// 5.1 tones, one per speaker: FL 400 Hz, FR 700, FC 1000, LFE 80, SL 1300, and SR 1600.
const AC3: &[u8] = include_bytes!("../../moq-audio/src/decode/test_data/ac3-surround.ts");
const EAC3: &[u8] = include_bytes!("../../moq-audio/src/decode/test_data/eac3-surround.ts");
const OPUS: &[u8] = include_bytes!("../../moq-audio/src/decode/test_data/opus-surround.ts");

fn config() -> Config {
	let mut config = Config::default();
	config.audio.push(AudioRung::new(encode::Codec::Opus));
	config
}

struct Output {
	broadcast: broadcast::Consumer,
	catalogs: moq_mux::catalog::Consumer<()>,
	active: moq_transcode::active::Consumer,
	task: tokio::task::JoinHandle<Result<(), moq_transcode::Error>>,
}

impl Output {
	fn new(source: broadcast::Consumer, config: Config) -> Self {
		let output = broadcast::Info::new().produce();
		let broadcast = output.consume();
		let transcoder = Transcoder::new(source, output, config).unwrap();
		let active = transcoder.active();
		let task = tokio::spawn(transcoder.run());
		let catalogs = moq_mux::catalog::Consumer::hang(broadcast.track(hang::Catalog::DEFAULT_NAME).unwrap());
		Self {
			broadcast,
			catalogs,
			active,
			task,
		}
	}

	async fn audio(&mut self) -> Audio {
		let snapshot = self.catalogs.next().await.unwrap().unwrap().value;
		assert!(snapshot.video.is_empty());
		assert!(self.active.try_next().is_none());
		snapshot.audio
	}

	async fn track(&mut self) -> track::Consumer {
		let audio = self.audio().await;
		let (name, _) = audio.enabled().next().unwrap();
		self.broadcast.track(name).unwrap()
	}
}

impl Drop for Output {
	fn drop(&mut self) {
		self.task.abort();
	}
}

#[tokio::test(start_paused = true)]
async fn audio_only_aac_to_opus() {
	for cmaf in [false, true] {
		let mut input = broadcast::Info::new().produce();
		let source = input.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut input, Default::default()).unwrap();
		let mut import = moq_mux::container::fmp4::Import::new(input, catalog.reserve()).with_cmaf(cmaf);
		// Start listening in the first group. A late live join deliberately skips history.
		let split = AAC
			.windows(4)
			.enumerate()
			.filter(|(_, tag)| *tag == b"moof")
			.nth(3)
			.unwrap()
			.0 - 4;
		import.decode(&AAC[..split]).unwrap();
		let mut output = Output::new(source, config());
		let audio = output.audio().await;
		let (name, entry) = audio.enabled().next().unwrap();
		assert_eq!(entry.codec, AudioCodec::Opus);
		assert_eq!((entry.sample_rate, entry.channel_count), (48_000, 2));
		// One AAC access unit is held across the decoder, plus filter lookahead.
		assert!(entry.delay.unwrap().as_secs_f64() > 1024.0 / 44_100.0);
		let mut options = decode::Options::default();
		options.delay.max = None; // Measure the whole file even when subsequent groups arrive together.
		let mut playback = decode::Consumer::new(&output.broadcast, entry, name, options)
			.await
			.unwrap();
		let mut samples = Vec::new();
		let mut ends = Vec::new();
		let first = playback.read().await.unwrap().unwrap();
		let decode::Read::Frame(first) = first else { panic!() };
		samples.extend_from_slice(&moq_audio::Format::F32.as_interleaved_f32(&first.data, 2).unwrap());
		import.decode(&AAC[split..]).unwrap();
		let _held = import.finish().unwrap();
		while let Some(event) = playback.read().await.unwrap() {
			match event {
				decode::Read::Frame(frame) => {
					samples.extend_from_slice(&moq_audio::Format::F32.as_interleaved_f32(&frame.data, 2).unwrap())
				}
				decode::Read::End { end, .. } => ends.push(end),
				other => panic!("unexpected audio event: {other:?}"),
			}
		}
		// The fixture carries 400 ms of audio and one 1024-frame AAC priming packet.
		let frames = 17_640 + 1024;
		assert_eq!(samples.len() / 2, (frames * 48_000 + 22_050) / 44_100);
		assert_eq!(ends.len(), 1);
		// Distinct stepped tones on left and right survive conversion and encoding.
		for (channel, frequency) in [400.0, 1000.0].into_iter().enumerate() {
			for (start, hz) in [(4800, frequency), (14400, 2.0 * frequency)] {
				let power = |hz: f32| {
					let (mut re, mut im) = (0.0, 0.0);
					for n in 0..2400 {
						let (sin, cos) = (std::f32::consts::TAU * hz * n as f32 / 48_000.0).sin_cos();
						let sample = samples[(start + n) * 2 + channel];
						re += sample * cos;
						im += sample * sin;
					}
					re * re + im * im
				};
				assert!(power(hz) > power(2800.0));
			}
		}
		assert!(output.active.try_next().is_none());
	}
}

/// Power of `hz` in `channel` of interleaved stereo, over 2400 frames from `start`.
fn power(samples: &[f32], channel: usize, start: usize, hz: f32) -> f32 {
	let (mut re, mut im) = (0.0, 0.0);
	for n in 0..2400 {
		let (sin, cos) = (std::f32::consts::TAU * hz * n as f32 / 48_000.0).sin_cos();
		let sample = samples[(start + n) * 2 + channel];
		re += sample * cos;
		im += sample * sin;
	}
	re * re + im * im
}

/// Broadcast 5.1 AC-3 and E-AC-3 from MPEG-TS transcode to stereo Opus and AAC, and 5.1 Opus to
/// AAC, on every host, each side keeping its own speakers' tones.
#[tokio::test(start_paused = true)]
async fn audio_only_surround_to_stereo() {
	let aac = || AudioCodec::from(hang::catalog::AAC { profile: 2 });
	for (ts, codec, target, encoded) in [
		(AC3, AudioCodec::Ac3, encode::Codec::Opus, AudioCodec::Opus),
		(EAC3, AudioCodec::Ec3, encode::Codec::Opus, AudioCodec::Opus),
		(AC3, AudioCodec::Ac3, encode::Codec::Aac, aac()),
		(EAC3, AudioCodec::Ec3, encode::Codec::Aac, aac()),
		(OPUS, AudioCodec::Opus, encode::Codec::Aac, aac()),
	] {
		let codec = format!("{codec} to {encoded}");
		let mut input = broadcast::Info::new().produce();
		let source = input.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut input, Default::default()).unwrap();
		let mut import = moq_mux::container::ts::Import::new(input, catalog.reserve());
		// Start listening in the first group. A late live join deliberately skips history.
		let split = 188 * 34;
		import.decode_at(&ts[..split], None).unwrap();
		let mut config = Config::default();
		config.audio.push(AudioRung::new(target));
		let mut output = Output::new(source, config);
		let audio = output.audio().await;
		let (name, entry) = audio.enabled().next().unwrap();
		assert_eq!(entry.codec, encoded, "{codec}");
		assert_eq!((entry.sample_rate, entry.channel_count), (48_000, 2), "{codec}");
		let mut options = decode::Options::default();
		options.delay.max = None;
		let mut playback = decode::Consumer::new(&output.broadcast, entry, name, options)
			.await
			.unwrap();
		let mut samples = Vec::new();
		let first = playback.read().await.unwrap().unwrap();
		let decode::Read::Frame(first) = first else { panic!() };
		samples.extend_from_slice(&moq_audio::Format::F32.as_interleaved_f32(&first.data, 2).unwrap());
		import.decode_at(&ts[split..], None).unwrap();
		let _held = import.finish().unwrap();
		while let Some(event) = playback.read().await.unwrap() {
			match event {
				decode::Read::Frame(frame) => {
					samples.extend_from_slice(&moq_audio::Format::F32.as_interleaved_f32(&frame.data, 2).unwrap())
				}
				decode::Read::End { .. } => {}
				other => panic!("{codec}: unexpected audio event: {other:?}"),
			}
		}
		// Seven 1536-frame syncframes, or 21 Opus packets of 960, which AAC pads to whole packets
		// after its priming.
		let source = if ts == OPUS { 21 * 960 } else { 7 * 1536 };
		match target {
			encode::Codec::Opus => assert_eq!(samples.len() / 2, source, "{codec}"),
			_ => assert!(samples.len() / 2 >= source, "{codec}: {} frames", samples.len() / 2),
		}
		// Left takes FL and SL, right FR and SR, each at least 20 dB over the other side.
		for (left, right) in [(400.0, 700.0), (1300.0, 1600.0)] {
			assert!(
				power(&samples, 0, 4800, left) > 100.0 * power(&samples, 1, 4800, left),
				"{codec}"
			);
			assert!(
				power(&samples, 1, 4800, right) > 100.0 * power(&samples, 0, 4800, right),
				"{codec}"
			);
		}
		assert!(output.active.try_next().is_none());
	}
}

fn source() -> (broadcast::Producer, moq_mux::catalog::Producer, track::Producer) {
	source_with(AudioConfig::new(AudioCodec::Pcm, 48_000, 1))
}

fn source_with(config: AudioConfig) -> (broadcast::Producer, moq_mux::catalog::Producer, track::Producer) {
	let mut input = broadcast::Info::new().produce();
	let mut catalog = moq_mux::catalog::Producer::new(&mut input, Default::default()).unwrap();
	let track = input
		.create_track("pcm", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	catalog.modify(None).unwrap().audio.insert("pcm", config).unwrap();
	(input, catalog, track)
}

fn pcm(start: u64, frames: usize) -> Frame {
	let timestamp = Timestamp::from_micros(start).unwrap();
	let mut wire = BytesMut::new();
	let payload = (0..frames)
		.flat_map(|i| ((i as f32 * 0.1).sin() * 0.2).to_le_bytes())
		.collect::<Vec<u8>>()
		.into();
	hang::container::Frame { timestamp, payload }.encode(&mut wire).unwrap();
	Frame::new(timestamp, wire.freeze())
}

async fn live(split: bool) -> Vec<(u64, Bytes)> {
	let (input, _catalog, track) = source();
	let mut output = Output::new(input.consume(), config());
	let mut demand = track.demand();
	let rung = output.track().await;
	assert!(!demand.wanted_changed().await.unwrap());
	let mut sub = rung
		.subscribe(track::Subscription::default().with_ranges([track::Range::from(track::Start::Oldest)]))
		.await
		.unwrap()
		.ordered();
	assert!(demand.wanted_changed().await.unwrap());
	let mut group = track.append_group(pcm(0, 480)).unwrap();
	for i in 1..6 {
		let start = i * 10_000;
		if split {
			group.finish_at(start).unwrap();
			group = track.append_group(pcm(start, 480)).unwrap();
		} else {
			group.write_frame(pcm(start, 480)).unwrap();
		}
	}
	group.finish_at(60_000).unwrap();
	let _held = track.finish().unwrap();
	let mut packets = Vec::new();
	let mut groups = Vec::new();
	while let Some(mut group) = sub.next_group().await.unwrap() {
		groups.push(group.start);
		while let Some(wire) = group.read_frame().await.unwrap() {
			let frame = hang::container::Frame::decode(wire.payload).unwrap();
			packets.push((frame.timestamp.value(), frame.payload));
		}
		assert_eq!(group.end(), Some(if split { group.start + 10_000 } else { 60_000 }));
	}
	assert_eq!(groups, if split { vec![10_000, 30_000, 50_000] } else { vec![0] });
	packets
}

#[tokio::test(start_paused = true)]
async fn short_groups_keep_the_same_opus_stream() {
	let packets = live(true).await;
	assert_eq!(packets, live(false).await);
	assert_eq!(
		packets.iter().map(|p| p.0).collect::<Vec<_>>(),
		[0, 20_000, 40_000, 60_000, 60_000]
	);
	assert!(packets[3].1.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_past_fetch_trims_padding_and_releases_demand() {
	let (input, _catalog, track) = source();
	track.append_group(pcm(0, 480)).unwrap().finish_at(10_000).unwrap();
	let _live = track.append_group(pcm(10_000, 960)).unwrap();
	let mut output = Output::new(input.consume(), config());
	let rung = output.track().await;
	let mut group = rung.fetch_group(0, None).await.unwrap();
	assert_eq!(group.start, 0);
	let mut packets = Vec::new();
	while let Some(wire) = group.read_frame().await.unwrap() {
		assert!(wire.timestamp.value() < 10_000);
		let packet = hang::container::Frame::decode(wire.payload).unwrap();
		packets.push((packet.timestamp.value(), packet.payload.is_empty()));
	}
	assert_eq!(packets, [(10_000, true), (0, false)]);
	assert_eq!(group.end(), Some(10_000));
	let mut demand = track.demand();
	while demand.wanted_changed().await.unwrap() {
		assert!(track.subscription().is_none());
	}
}

#[tokio::test(start_paused = true)]
async fn two_rungs_share_demand_outside_the_video_budget() {
	let (input, _catalog, track) = source();
	let mut config = config();
	config.sessions = moq_transcode::Sessions::new(std::num::NonZeroUsize::MIN);
	let mut second = AudioRung::new(encode::Codec::Opus);
	second.layout = Some(moq_audio::Layout::Stereo);
	config.audio.push(second);
	let mut output = Output::new(input.consume(), config);
	let audio = output.audio().await;
	let mut demand = track.demand();
	assert!(!demand.wanted_changed().await.unwrap());
	let mut subs = Vec::new();
	for (name, _) in audio.enabled() {
		subs.push(output.broadcast.track(name).unwrap().subscribe(None).await.unwrap());
	}
	assert_eq!(subs.len(), 2);
	assert!(demand.wanted_changed().await.unwrap());
	track.append_group(pcm(0, 960)).unwrap().finish_at(20_000).unwrap();
	for sub in &mut subs {
		let mut group = sub.recv_group().await.unwrap().unwrap();
		assert!(group.read_frame().await.unwrap().is_some());
	}
	assert!(output.active.try_next().is_none());
	subs.clear();
	let left = kio::clock::now();
	assert!(!demand.wanted_changed().await.unwrap());
	assert_eq!(kio::clock::now(), left);
}

/// A bounded live join loses interest as the edge advances. Its last
/// packet and the following group's tail are still encoded during linger.
#[tokio::test]
async fn audio_linger_drains_the_tail_when_the_edge_passes_the_viewer() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let (input, _catalog, track) = source();
	let mut config = config();
	let linger = std::time::Duration::from_secs(1);
	config.linger = linger;
	let mut output = Output::new(input.consume(), config);
	let mut rung = output.track().await;
	let mut demand = track.demand();
	let _viewer = rung
		.subscribe(track::Subscription::default().with_ranges([track::Range::from(track::Start::LATEST).with_end(0)]))
		.await
		.unwrap();
	while !demand.wanted_changed().await.unwrap() {}
	track.append_group(pcm(0, 960)).unwrap().finish_at(20_000).unwrap();
	assert_eq!(rung.largest().await.unwrap().group, 0);
	track.append_group(pcm(20_000, 960)).unwrap().finish_at(40_000).unwrap();
	tokio::select! {
		_ = demand.wanted_changed() => panic!("released the source before expiry"),
		position = rung.largest() => assert_eq!(position.unwrap().group, 20_000),
	}
	clock.advance(linger).unwrap();
	assert!(!demand.wanted_changed().await.unwrap());
	let mut tail = rung.fetch_group(20_000, None).await.unwrap();
	while tail.read_frame().await.unwrap().is_some() {}
	assert!(tail.finished().await.unwrap() > 0);
	assert_eq!(tail.end(), Some(40_000));
}

#[tokio::test(start_paused = true)]
async fn languages_labels_and_revisions() {
	let (input, mut catalog, _track) = source();
	let mut config = config();
	config.source = Some(moq_net::path::Relative::new(".").unwrap());
	let mut output = Output::new(input.consume(), config);
	let first = output.audio().await;
	let (original, _) = first.enabled().find(|(_, entry)| entry.broadcast.is_none()).unwrap();
	{
		let mut edit = catalog.modify(None).unwrap();
		let pcm = edit.audio.renditions.get_mut("pcm").unwrap();
		pcm.lang = Some("fr".into());
		let mut other = pcm.clone();
		other.label = Some("Commentary".into());
		edit.audio.insert("commentary", other).unwrap();
		let mut english = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		english.lang = Some("en".into());
		edit.audio.insert("english", english).unwrap();
	}
	let next = output.audio().await;
	assert_eq!(next.renditions.len(), 5);
	assert_eq!(next.renditions[original].lang.as_deref(), Some("fr"));
	assert!(
		next.enabled()
			.any(|(_, entry)| entry.broadcast.is_none() && entry.label.as_deref() == Some("Commentary"))
	);
	{
		let mut edit = catalog.modify(None).unwrap();
		edit.audio.remove("commentary");
		edit.audio.remove("pcm");
		edit.audio
			.insert(original, AudioConfig::new(AudioCodec::Pcm, 44_100, 2))
			.unwrap();
	}
	let last = output.audio().await;
	assert!(last.renditions[original].broadcast.is_some());
	let (replacement, entry) = last.enabled().find(|(_, entry)| entry.broadcast.is_none()).unwrap();
	assert_ne!(replacement, original);
	assert_eq!(entry.channel_count, 2);
	catalog.modify(None).unwrap().audio = Audio::default();
	assert!(output.audio().await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn unavailable_sources_fail_resolution() {
	let (input, mut catalog, _track) = source();
	let mut unsupported = AudioConfig::new(AudioCodec::Unknown("unsupported".into()), 48_000, 2);
	unsupported.bitrate = Some(10_000_000);
	catalog
		.modify(None)
		.unwrap()
		.audio
		.insert("unknown", unsupported)
		.unwrap();
	let mut output = Output::new(input.consume(), config());
	assert_eq!(output.audio().await.enabled().count(), 1);
	catalog.modify(None).unwrap().audio.remove("pcm");
	assert!((&mut output.task).await.unwrap().is_err());
}

#[test]
fn unavailable_targets_fail_before_publication() {
	let source = broadcast::Info::new().produce();
	let output = broadcast::Info::new().produce();
	let mut config = config();
	config.audio[0].layout = Some(moq_audio::Layout::FivePointOne);
	assert!(Transcoder::new(source.consume(), output, config).is_err());
}

/// A pause discards the unfinished 10 ms from the first group. The first complete
/// packet after the pause must be identical to a fresh encoder's.
#[tokio::test(start_paused = true)]
async fn a_pause_resets_partial_audio() {
	let (input, _catalog, track) = source();
	let mut output = Output::new(input.consume(), config());
	let mut sub = output.track().await.subscribe(None).await.unwrap();
	let mut demand = track.demand();
	while !demand.wanted_changed().await.unwrap() {}
	track.append_group(pcm(0, 480)).unwrap().finish_at(10_000).unwrap();
	track
		.append_group(pcm(100_000, 960))
		.unwrap()
		.finish_at(120_000)
		.unwrap();
	let mut group = sub.recv_group().await.unwrap().unwrap();
	assert_eq!(group.start, 100_000);
	let packet = hang::container::Frame::decode(group.read_frame().await.unwrap().unwrap().payload).unwrap();
	assert_eq!(packet.timestamp.value(), 100_000);
	let mut reference = encode::Encoder::new(&encode::Config::new(48_000, moq_audio::Layout::Mono)).unwrap();
	let wire = hang::container::Frame::decode(pcm(0, 960).payload).unwrap();
	reference
		.encode(&moq_audio::Format::F32.as_interleaved_f32(&wire.payload, 1).unwrap())
		.unwrap();
	assert_eq!(packet.payload, reference.receive().unwrap().unwrap().payload);
}

#[tokio::test(start_paused = true)]
async fn a_cached_long_group_keeps_its_head() {
	let (input, _catalog, track) = source();
	let mut group = track.append_group(pcm(0, 960)).unwrap();
	for index in 1..150 {
		group.write_frame(pcm(index * 20_000, 960)).unwrap();
	}
	group.finish_at(3_000_000).unwrap();
	let _finished = track.finish().unwrap();
	let mut config = config();
	config.audio[0].codec = encode::Codec::Pcm;
	let mut output = Output::new(input.consume(), config);
	// With no passthrough, even a matching source codec needs its own track.
	let mut sub = output.track().await.subscribe(None).await.unwrap();
	let mut group = sub.recv_group().await.unwrap().unwrap();
	for index in 0..150 {
		let frame = group.read_frame().await.unwrap().unwrap();
		assert_eq!(frame.payload, pcm(index * 20_000, 960).payload);
	}
	assert!(
		hang::container::Frame::decode(group.read_frame().await.unwrap().unwrap().payload)
			.unwrap()
			.payload
			.is_empty()
	);
	assert!(group.read_frame().await.unwrap().is_none());
	assert_eq!(group.end(), Some(3_000_000));
}

/// OpusHead trims the first decoded packet, but its encoded duration still spans
/// the full 20 ms. A false discontinuity here would reapply pre-skip every packet.
#[tokio::test(start_paused = true)]
async fn opus_pre_skip_applies_once() {
	use moq_mux::container::loc;

	let mut encoder = encode::Encoder::new(&encode::Config::new(48_000, moq_audio::Layout::Mono)).unwrap();
	let mut entry = encoder.catalog();
	entry.container = hang::catalog::Container::Loc;
	let (input, _catalog, track) = source_with(entry);
	let samples = hang::container::Frame::decode(pcm(0, 960).payload).unwrap().payload;
	let samples = moq_audio::Format::F32.as_interleaved_f32(&samples, 1).unwrap();
	let mut packet = |index| {
		encoder.encode(&samples).unwrap();
		let timestamp = Timestamp::from_micros(index * 20_000u64).unwrap();
		let payload = encoder.receive().unwrap().unwrap().payload;
		Frame::new(
			timestamp,
			loc::encode(&loc::Frame::new(timestamp.value(), payload)).unwrap(),
		)
	};
	let mut group = track.append_group(packet(0)).unwrap();
	for index in 1..6 {
		group.write_frame(packet(index)).unwrap();
	}
	group.finish_at(120_000).unwrap();
	let mut config = config();
	config.audio = vec![AudioRung::new(encode::Codec::Pcm), AudioRung::new(encode::Codec::Aac)];
	let mut output = Output::new(input.consume(), config);
	let expected = Timestamp::from_scale((6 * 960 - encoder.delay()) as u64, 48_000)
		.unwrap()
		.convert(moq_net::Timescale::MICRO)
		.unwrap();
	for (name, entry) in output.audio().await.enabled() {
		let mut group = output
			.broadcast
			.track(name)
			.unwrap()
			.fetch_group(0, None)
			.await
			.unwrap();
		let mut decoder = decode::Decoder::new(entry, &decode::Config::new()).unwrap();
		let mut ends = Vec::new();
		let mut decoded = 0;
		while let Some(wire) = group.read_frame().await.unwrap() {
			let packet = hang::container::Frame::decode(wire.payload).unwrap();
			if packet.payload.is_empty() {
				ends.push(packet.timestamp);
			} else {
				decoder.decode(&packet.payload).unwrap();
				while let Some(frame) = decoder.receive().unwrap() {
					decoded += frame.samples.len();
				}
			}
		}
		decoder.flush().unwrap();
		while let Some(frame) = decoder.receive().unwrap() {
			decoded += frame.samples.len();
		}
		assert!(decoded >= 6 * 960 - encoder.delay(), "decoded only {decoded} samples");
		// AudioToolbox leaves 64 priming samples after two whole AAC packets.
		let stop = if cfg!(target_os = "macos") && matches!(entry.codec, AudioCodec::AAC(_)) {
			expected.checked_add(Timestamp::from_micros(1334).unwrap()).unwrap()
		} else {
			expected
		};
		assert_eq!(ends, [stop]);
	}
}

#[tokio::test(start_paused = true)]
async fn disabled_passthrough_does_not_hide_a_playable_rung() {
	let (input, mut catalog, _track) = source();
	let mut original = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
	original.enabled = false;
	catalog.modify(None).unwrap().audio.insert("muted", original).unwrap();
	let mut config = config();
	config.source = Some(moq_net::path::Relative::new(".").unwrap());
	let mut output = Output::new(input.consume(), config);
	assert!(
		output
			.audio()
			.await
			.enabled()
			.any(|(_, entry)| entry.broadcast.is_none() && entry.codec == AudioCodec::Opus)
	);
}

#[tokio::test(start_paused = true)]
async fn an_expired_live_group_cannot_be_remade_as_a_cold_fill() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let (input, _catalog, track) = source();
	// The archived prefix predates live demand and must remain available to cold fills.
	track.append_group(pcm(0, 960)).unwrap().finish_at(20_000).unwrap();
	clock.advance(std::time::Duration::from_millis(20)).unwrap();
	let first = track.append_group(pcm(20_000, 960)).unwrap();
	let mut output = Output::new(input.consume(), config());
	let rung = output.track().await;
	let mut sub = rung.subscribe(None).await.unwrap();
	let mut demand = track.demand();
	while !demand.wanted_changed().await.unwrap() {}
	first.finish_at(40_000).unwrap();
	let mut group = sub.recv_group().await.unwrap().unwrap();
	assert_eq!(group.start, 20_000);
	assert!(group.read_frame().await.unwrap().is_some());
	drop(group);
	for index in 2..4 {
		let start = index * 20_000;
		track
			.append_group(pcm(start, 960))
			.unwrap()
			.finish_at(start + 20_000)
			.unwrap();
		let mut group = sub.recv_group().await.unwrap().unwrap();
		assert_eq!(group.start, start);
		assert!(group.read_frame().await.unwrap().is_some());
		clock.advance(std::time::Duration::from_millis(20)).unwrap();
	}
	drop(sub);
	while demand.wanted_changed().await.unwrap() {}
	let mut cached = rung.fetch_group(20_000, None).await.unwrap();
	assert!(cached.read_frame().await.unwrap().is_some());
	assert!(cached.read_frame().await.unwrap().is_none());
	drop(cached);
	// No live encoder ran during the archived gap.
	track
		.append_group(pcm(80_000, 960))
		.unwrap()
		.finish_at(100_000)
		.unwrap();
	let second = track.append_group(pcm(100_000, 960)).unwrap();
	let mut sub = rung.subscribe(None).await.unwrap();
	while !demand.wanted_changed().await.unwrap() {}
	second.finish_at(120_000).unwrap();
	let mut group = sub.recv_group().await.unwrap().unwrap();
	assert_eq!(group.start, 100_000);
	assert!(group.read_frame().await.unwrap().is_some());
	// Advance the live edge so the pool can evict the second session's first group.
	track
		.append_group(pcm(120_000, 960))
		.unwrap()
		.finish_at(140_000)
		.unwrap();
	assert_eq!(sub.recv_group().await.unwrap().unwrap().start, 120_000);
	drop(group);
	drop(sub);
	while demand.wanted_changed().await.unwrap() {}
	let pool = &output.broadcast.info().pool;
	pool.resize(0);
	pool.resize(None);
	assert!(
		track.consume().fetch_group(20_000, None).await.is_ok(),
		"the source is still archived"
	);
	assert!(
		rung.fetch_group(20_000, None).await.is_err(),
		"re-encoded an expired live group"
	);
	assert!(rung.fetch_group(100_000, None).await.is_err());
	let mut gap = rung.fetch_group(80_000, None).await.unwrap();
	assert!(gap.read_frame().await.unwrap().is_some());
	let mut cold = rung.fetch_group(0, None).await.unwrap();
	assert!(cold.read_frame().await.unwrap().is_some());
}

#[tokio::test(start_paused = true)]
async fn tracks_gradual_source_clock_drift() {
	for spacing in [19_950, 20_050] {
		let (input, _catalog, track) = source();
		let mut output = Output::new(input.consume(), config());
		let audio = output.audio().await;
		let (name, entry) = audio.enabled().next().unwrap();
		let rung = output.broadcast.track(name).unwrap();
		let mut sub = rung.subscribe(None).await.unwrap();
		let mut playback = decode::Consumer::new(&output.broadcast, entry, name, decode::Options::default())
			.await
			.unwrap();
		let mut demand = track.demand();
		while !demand.wanted_changed().await.unwrap() {}
		let mut group = track.append_group(pcm(0, 960)).unwrap();
		for index in 1..50 {
			group.write_frame(pcm(index * spacing, 960)).unwrap();
		}
		group.finish_at(50 * spacing).unwrap();
		let _held = track.finish().unwrap();
		let mut encoded = sub.recv_group().await.unwrap().unwrap();
		let mut previous = None;
		let mut count = 0;
		while let Some(wire) = encoded.read_frame().await.unwrap() {
			let packet = hang::container::Frame::decode(wire.payload).unwrap();
			if packet.payload.is_empty() {
				continue;
			}
			let at = packet.timestamp.value();
			if let Some(last) = previous {
				assert!(at.abs_diff(last + 20_000) <= 1001, "{last} -> {at}");
			}
			assert!(at.abs_diff(count * spacing) <= 1001, "{count} at {at}");
			previous = Some(at);
			count += 1;
		}
		assert!(count >= 50);
		let mut decoded = 0;
		while let Some(event) = playback.read().await.unwrap() {
			match event {
				decode::Read::Frame(_) => decoded += 1,
				decode::Read::End { .. } => {}
				other => panic!("unexpected playback event {other:?}"),
			}
		}
		assert!(decoded > 0);
	}
}

#[tokio::test(start_paused = true)]
async fn a_muted_source_closes_its_terminal_group_without_a_successor() {
	let (input, _catalog, track) = source();
	let mut output = Output::new(input.consume(), config());
	let mut sub = output.track().await.subscribe(None).await.unwrap();
	let mut demand = track.demand();
	while !demand.wanted_changed().await.unwrap() {}
	let mut group = track.append_group(pcm(0, 960)).unwrap();
	group.write_frame(pcm(20_000, 0)).unwrap();
	group.finish_at(20_001).unwrap();
	let mut encoded = sub.recv_group().await.unwrap().unwrap();
	let mut packets = Vec::new();
	while let Some(frame) = encoded.read_frame().await.unwrap() {
		packets.push(
			hang::container::Frame::decode(frame.payload)
				.unwrap()
				.payload
				.is_empty(),
		);
	}
	assert_eq!(packets, [false, true, false]);
	assert_eq!(encoded.end(), Some(20_001));
}

#[tokio::test(start_paused = true)]
async fn a_failed_video_probe_keeps_advertised_audio_and_retries_on_update() {
	let (input, mut catalog, track) = source();
	let _video = input
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let mut video = hang::catalog::VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	// The 120p rung would be 8192 pixels wide, beyond OpenH264's limit.
	video.coded_width = Some(16384);
	video.coded_height = Some(240);
	video.bitrate = Some(1_000_000);
	video.framerate = Some(30.0);
	catalog.modify(None).unwrap().video.insert("video", video).unwrap();
	track.append_group(pcm(0, 960)).unwrap().finish_at(20_000).unwrap();
	let _live = track.append_group(pcm(20_000, 960)).unwrap();
	let mut config = config();
	config.decoder.backend = moq_video::decode::Backend::Software;
	config.encoder.backend = moq_video::encode::Backend::Software;
	config.ladder = moq_transcode::Ladder::new([moq_transcode::Rung::new(
		120,
		moq_net::bandwidth::Rate::from_bps(100_000),
	)])
	.unwrap();
	let mut output = Output::new(input.consume(), config);
	let audio = output.track().await;
	let mut group = audio.fetch_group(0, None).await.unwrap();
	assert!(
		!hang::container::Frame::decode(group.read_frame().await.unwrap().unwrap().payload)
			.unwrap()
			.payload
			.is_empty()
	);
	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.get_mut("video")
		.unwrap()
		.coded_width = Some(320);
	loop {
		let snapshot = output.catalogs.next().await.unwrap().unwrap().value;
		assert!(snapshot.audio.renditions.contains_key(audio.name()));
		if snapshot.video.renditions.contains_key("video/120p") {
			break;
		}
	}
}

#[test]
fn duplicate_audio_targets_are_rejected() {
	let mut config = config();
	config.audio.push(config.audio[0]);
	let source = broadcast::Info::new().produce();
	assert!(Transcoder::new(source.consume(), broadcast::Info::new().produce(), config).is_err());
}

#[tokio::test(start_paused = true)]
async fn opus_passthrough_must_meet_the_requested_layout_and_rate() {
	for (channels, bitrate, expected) in [
		(2, Some(128_000), 2),
		(1, Some(128_000), 2),
		(2, Some(32_000), 2),
		(1, None, 2),
		(1, Some(24_000), 1),
	] {
		let mut original = AudioConfig::new(AudioCodec::Opus, 48_000, channels);
		original.bitrate = bitrate;
		let (input, _catalog, _track) = source_with(original);
		let mut config = config();
		config.source = Some(moq_net::path::Relative::new(".").unwrap());
		config.audio[0].layout = Some(moq_audio::Layout::Mono);
		config.audio[0].bitrate = Some(moq_net::bandwidth::Rate::from_bps(32_000));
		let mut output = Output::new(input.consume(), config);
		let audio = output.audio().await;
		assert_eq!(audio.enabled().count(), expected, "{channels} {bitrate:?}");
	}
}

#[tokio::test(start_paused = true)]
async fn muted_opus_passthrough_needs_no_derivative() {
	let mut original = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
	original.enabled = false;
	let (input, _catalog, _track) = source_with(original);
	let mut config = config();
	config.source = Some(moq_net::path::Relative::new(".").unwrap());
	let mut output = Output::new(input.consume(), config);
	assert_eq!(output.audio().await.renditions.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn undecodable_video_keeps_audio_live() {
	let (input, mut catalog, track) = source();
	let mut video = hang::catalog::VideoConfig::new(hang::catalog::H265 {
		in_band: true,
		profile_space: 0,
		profile_idc: 1,
		profile_compatibility_flags: [0x60, 0, 0, 0],
		tier: hang::catalog::Tier::Main,
		level_idc: 120,
		constraint_flags: [0x90, 0, 0, 0, 0, 0],
	});
	video.coded_width = Some(640);
	video.coded_height = Some(360);
	catalog.modify(None).unwrap().video.insert("hevc", video).unwrap();
	track.append_group(pcm(0, 960)).unwrap().finish_at(20_000).unwrap();
	let mut config = config();
	config.decoder.backend = moq_video::decode::Backend::Named("openh264".into());
	let mut output = Output::new(input.consume(), config);
	let mut group = output.track().await.fetch_group(0, None).await.unwrap();
	assert!(group.read_frame().await.unwrap().is_some());
}

/// Audio is repacketized. An index can follow group timing, but no source
/// frame number is a promise about which Opus packet will have that number.
#[tokio::test(start_paused = true)]
async fn metadata_reports_audio_boundaries_without_packets() {
	let (input, _catalog, track) = source();
	let mut output = Output::new(input.consume(), config());
	let rung = output.track().await;
	let mut reader = output
		.broadcast
		.timestamps(rung.name())
		.unwrap()
		.subscribe(None)
		.await
		.unwrap()
		.ordered();
	for start in [0, 20_000] {
		let mut group = track.append_group(pcm(start, 480)).unwrap();
		group.write_frame(pcm(start + 10_000, 480)).unwrap();
		group.finish_at(start + 20_000).unwrap();
		let mut timing = reader.next_group().await.unwrap().unwrap();
		assert_eq!(timing.start, start);
		assert!(timing.next_frame().await.unwrap().is_none());
		assert_eq!(timing.end(), Some(start + 20_000));
	}
	drop(reader);
	let mut demand = track.demand();
	while demand.wanted_changed().await.unwrap() {}
}
