// Measure transcription latency against Deepgram, in process: no relay needed.
//
// Plays a 16-bit PCM WAV file as a live hang broadcast in real time, subscribes to the transcript,
// and reports how long after the audio of a segment's last word was published its first interim
// and its final arrived. With `--unheard`, that many seconds are published up front with nobody
// listening, then fetched back with a time start once playback ends, which exercises a past run.
//
//     say -o speech.wav --data-format=LEI16@16000 "Hello there. This is a test."
//     DEEPGRAM_API_KEY=... cargo run -p moq-transcribe --example latency -- --wav speech.wav

use std::collections::BTreeMap;
use std::time::Duration;

use kio::clock::Instant;

use anyhow::Context;
use bytes::{BufMut, BytesMut};
use moq_mux::catalog::Stream as _;

#[derive(usage_rs::Cli)]
#[usage(bin = "latency", unknown_flags = "error", args_override_self = false)]
struct Args {
	/// A mono or stereo 16-bit PCM WAV file.
	#[usage(long)]
	wav: std::path::PathBuf,

	/// Seconds of the file published before anyone subscribes, fetched back afterwards.
	#[usage(long, default = "0")]
	unheard: f64,
}

/// Each published packet plays this long.
const PACKET: Duration = Duration::from_millis(20);

/// Mono samples from a 16-bit PCM WAV file, and its sample rate.
fn read_wav(path: &std::path::Path) -> anyhow::Result<(Vec<f32>, u32)> {
	let data = std::fs::read(path)?;
	anyhow::ensure!(
		data.len() > 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WAVE",
		"not a WAV file"
	);
	let (mut rate, mut channels, mut at) = (0u32, 0usize, 12);
	while at + 8 <= data.len() {
		let id = &data[at..at + 4];
		let len = u32::from_le_bytes(data[at + 4..at + 8].try_into()?) as usize;
		let body = data.get(at + 8..at + 8 + len).context("truncated chunk")?;
		match id {
			b"fmt " => {
				anyhow::ensure!(u16::from_le_bytes(body[0..2].try_into()?) == 1, "not PCM");
				channels = u16::from_le_bytes(body[2..4].try_into()?) as usize;
				rate = u32::from_le_bytes(body[4..8].try_into()?);
				anyhow::ensure!(u16::from_le_bytes(body[14..16].try_into()?) == 16, "not 16-bit");
			}
			b"data" => {
				anyhow::ensure!(channels > 0, "data before fmt");
				let samples = body
					.chunks_exact(2 * channels)
					.map(|frame| {
						let sum: f32 = frame
							.as_chunks::<2>()
							.0
							.iter()
							.map(|s| f32::from(i16::from_le_bytes([s[0], s[1]])) / f32::from(i16::MAX))
							.sum();
						sum / channels as f32
					})
					.collect();
				return Ok((samples, rate));
			}
			_ => {}
		}
		at += 8 + len + (len & 1);
	}
	anyhow::bail!("no data chunk")
}

fn percentile(values: &mut [Duration], p: f64) -> Duration {
	values.sort();
	values
		.get(((values.len() as f64 - 1.0) * p).round() as usize)
		.copied()
		.unwrap_or_default()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
	moq_tokio::Log::new(tracing::Level::WARN).init()?;
	let args = Args::parse();
	let key = std::env::var("DEEPGRAM_API_KEY").context("set DEEPGRAM_API_KEY")?;
	let (samples, rate) = read_wav(&args.wav)?;
	let per_packet = (rate as u128 * PACKET.as_micros() / 1_000_000) as usize;

	// The source: one mono PCM rendition, one group per packet.
	let mut broadcast = moq_net::broadcast::Info::default().produce();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default())?;
	let track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.context("audio track")?;
	catalog.mutate(
		|catalog| {
			let config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, rate, 1);
			catalog.audio.insert("audio", config).expect("one rendition");
		},
		None,
	)?;
	let mut published: BTreeMap<u64, Instant> = BTreeMap::new();
	let mut publish = |index: usize, chunk: &[f32]| -> anyhow::Result<()> {
		let at = (index * per_packet) as u64 * 1_000_000 / u64::from(rate);
		let mut pcm = BytesMut::with_capacity(chunk.len() * 4);
		for sample in chunk {
			pcm.put_f32_le(*sample);
		}
		let timestamp = moq_net::Timestamp::from_micros(at)?;
		let mut buf = BytesMut::new();
		hang::container::Frame {
			timestamp,
			payload: pcm.freeze(),
		}
		.encode(&mut buf)?;
		let group = track.append_group(moq_net::frame::Frame::new(timestamp, buf.freeze()))?;
		group.finish_at(at + (chunk.len() as u64 * 1_000_000 / u64::from(rate)))?;
		published.insert(at, kio::clock::now());
		Ok(())
	};

	// The transcriber.
	let output = moq_net::broadcast::Info::default().produce();
	let config = moq_transcribe::Config::new(moq_transcribe::deepgram::Config::new(key));
	let transcriber = moq_transcribe::Transcriber::new(broadcast.consume(), output.clone(), config)?;
	tokio::spawn(transcriber.run());

	// The transcript's name, from the derivative catalog.
	let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(output.consume().track(hang::Catalog::DEFAULT_NAME)?);
	let name = loop {
		let snapshot = catalogs.next().await?.context("catalog ended")?;
		if let Some((name, _)) = snapshot.value.text.renditions.iter().next() {
			break name.clone();
		}
	};

	let packets: Vec<&[f32]> = samples.chunks(per_packet).collect();
	let unheard = ((args.unheard * 1_000_000.0) as u128 / PACKET.as_micros()) as usize;
	for (index, chunk) in packets.iter().enumerate().take(unheard) {
		publish(index, chunk)?;
	}

	// Each segment: its group and id, when its first revision arrived with where it started and
	// ended, and when its final arrived with where it ended.
	type Seen = Vec<(u64, u64, Instant, u64, u64, Option<(Instant, u64)>)>;
	let seen = std::sync::Arc::new(std::sync::Mutex::new(Seen::new()));
	let mut subscriber = output.consume().track(&name)?.subscribe(None).await?;
	let reader = tokio::spawn({
		let seen = seen.clone();
		async move {
			while let Ok(Some(mut group)) = subscriber.recv_group().await {
				while let Ok(Some(frame)) = group.read_frame().await {
					let now = kio::clock::now();
					let frame = hang::container::Frame::decode(frame.payload).expect("hang framing");
					let segment: serde_json::Value = serde_json::from_slice(&frame.payload).expect("a segment");
					let id = segment["id"].as_u64().unwrap_or_default();
					let start = (segment["start"].as_f64().unwrap_or_default() * 1e6) as u64;
					let end = (segment["end"].as_f64().unwrap_or_default() * 1e6) as u64;
					let final_ = segment["final"].as_bool().unwrap_or_default();
					if final_ {
						println!("[{}] {}", segment["lang"].as_str().unwrap_or("?"), segment["text"]);
					}
					let mut seen = seen.lock().unwrap();
					match seen.iter_mut().find(|s| s.0 == group.start && s.1 == id) {
						Some(entry) => {
							if final_ {
								entry.5 = Some((now, end));
							}
						}
						None => seen.push((group.start, id, now, start, end, final_.then_some((now, end)))),
					}
				}
			}
		}
	});

	// Fetch back the span nobody heard live, with a time start into its middle, while the rest
	// plays: the source still holds it.
	let fetch = (unheard > 0).then(|| {
		let output = output.clone();
		let name = name.clone();
		let time = (args.unheard * 500_000.0) as u64;
		tokio::spawn(async move {
			let range = moq_net::track::Range::from(moq_net::track::Start::Time(time)).with_end(time);
			let fetched = kio::clock::now();
			let mut subscriber = output
				.consume()
				.track(&name)?
				.subscribe(moq_net::track::Subscription::default().with_ranges([range]))
				.await?;
			let Some(mut group) = subscriber.recv_group().await? else {
				return anyhow::Ok(format!("fetched nothing at {:.2}s", time as f64 / 1e6));
			};
			let mut text = None;
			while let Some(frame) = group.read_frame().await? {
				let frame = hang::container::Frame::decode(frame.payload)?;
				let segment: serde_json::Value = serde_json::from_slice(&frame.payload)?;
				if segment["final"] == true {
					text = Some(segment["text"].to_string());
				}
			}
			Ok(format!(
				"fetched the utterance at {:.2}s, starting {:.2}s, in {:?}: {}",
				time as f64 / 1e6,
				group.start as f64 / 1e6,
				fetched.elapsed(),
				text.unwrap_or_default()
			))
		})
	});

	// Play the rest in real time.
	let started = kio::clock::now();
	for (index, chunk) in packets.iter().enumerate().skip(unheard) {
		let due = started.saturating_add(PACKET * (index - unheard) as u32);
		kio::clock::sleep_until(due).await;
		publish(index, chunk)?;
	}
	kio::clock::sleep(Duration::from_secs(5)).await;
	reader.abort();

	// When the audio at `end` was published: with the packet holding it.
	let available = |end: u64| published.range(..=end).next_back().map(|(_, at)| *at);
	let (mut onset, mut interim, mut finals) = (Vec::new(), Vec::new(), Vec::new());
	for (_, _, first, first_start, first_end, last) in seen.lock().unwrap().iter() {
		if let Some(at) = available(*first_start) {
			onset.push(first.saturating_duration_since(at));
		}
		if let Some(at) = available(*first_end) {
			interim.push(first.saturating_duration_since(at));
		}
		if let Some((arrived, end)) = last
			&& let Some(at) = available(*end)
		{
			finals.push(arrived.saturating_duration_since(at));
		}
	}
	println!(
		"segments: {}, speech to first revision p50 {:?} p90 {:?}, its last word to it p50 {:?} p90 {:?}, last word to final p50 {:?} p90 {:?}",
		interim.len(),
		percentile(&mut onset, 0.5),
		percentile(&mut onset, 0.9),
		percentile(&mut interim, 0.5),
		percentile(&mut interim, 0.9),
		percentile(&mut finals, 0.5),
		percentile(&mut finals, 0.9),
	);
	if let Some(fetch) = fetch {
		println!("{}", fetch.await??);
	}

	Ok(())
}
