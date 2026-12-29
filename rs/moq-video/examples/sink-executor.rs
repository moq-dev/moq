//! Measure how much of a host executor several real-time decode [`Sink`]s use.
//!
//! Encodes a synthetic 1080p60 H.264 clip once, then decodes it as `streams`
//! concurrent 60 fps streams, every one driven by a single-threaded tokio
//! runtime standing in for a binding's host executor. Reports the executor
//! thread's CPU time per picture and how late its 60 fps ticks ran (p50 / p99 /
//! max): a sink that decodes on the caller's thread spends the codec's time
//! there and starves everything else the executor runs.
//!
//! ```sh
//! cargo run --release -p moq-video --features openh264 --example sink-executor -- 4 native
//! cargo run --release -p moq-video --features openh264 --example sink-executor -- 4 cpu
//! ```
#![expect(
	clippy::disallowed_methods,
	clippy::disallowed_types,
	reason = "the example reads the host clock"
)]

use std::time::{Duration, Instant};

use bytes::Bytes;
use moq_video::decode::{Config as DecodeConfig, Sink};
use moq_video::encode::{Codec, Config as EncodeConfig, Encoder};
use moq_video::{Frame, FrameRate, I420, Output, Size, Surface};

const SIZE: Size = Size {
	width: 1920,
	height: 1080,
};
const FPS: u32 = 60;
const FRAMES: u64 = 600;

fn main() -> anyhow::Result<()> {
	// A zero CPU time would read as a perfect result rather than an unmeasured one.
	anyhow::ensure!(
		cfg!(unix),
		"sink-executor reads a per-thread CPU clock, which only Unix has"
	);
	let args: Vec<String> = std::env::args().skip(1).collect();
	let [streams, output] = args.as_slice() else {
		anyhow::bail!("usage: sink-executor <streams> <native|cpu>");
	};
	let streams: usize = streams.parse()?;
	let output = match output.as_str() {
		"native" => Output::Native,
		"cpu" => Output::Cpu,
		other => anyhow::bail!("unknown output {other}"),
	};

	let clip = encode()?;
	let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
	let report = runtime.block_on(decode(&clip, streams, output))?;

	let mut lateness = report.lateness;
	lateness.sort();
	let pick = |q: f64| lateness[((lateness.len() - 1) as f64 * q).round() as usize].as_secs_f64() * 1e3;
	println!("decoder\tstreams\toutput\tpictures\thost us/picture\tlate p50 ms\tlate p99 ms\tlate max ms\tfps/stream");
	println!(
		"{}\t{streams}\t{output:?}\t{}\t{:.1}\t{:.2}\t{:.2}\t{:.2}\t{:.1}",
		report.name,
		report.pictures,
		report.host.as_secs_f64() * 1e6 / report.pictures as f64,
		pick(0.5),
		pick(0.99),
		pick(1.0),
		report.pictures as f64 / streams as f64 / report.wall.as_secs_f64(),
	);
	Ok(())
}

/// One access unit of the clip.
struct Unit {
	payload: Bytes,
	timestamp: moq_net::Timestamp,
	keyframe: bool,
}

/// Encode [`FRAMES`] moving pictures with the platform's default encoder.
fn encode() -> anyhow::Result<Vec<Unit>> {
	let mut config = EncodeConfig::new(SIZE.width, SIZE.height, FrameRate::new(FPS, 1)?);
	config.codec = Codec::H264;
	let mut encoder = Encoder::new(&config)?;

	let mut clip = Vec::new();
	let mut collect = |encoder: &mut Encoder| -> anyhow::Result<()> {
		while let Some(encoded) = encoder.receive()? {
			clip.push(Unit {
				payload: encoded.payload,
				timestamp: encoded.timestamp,
				keyframe: encoded.keyframe,
			});
		}
		Ok(())
	};
	for index in 0..FRAMES {
		let mut pixels = vec![0x80u8; I420::len(SIZE)?];
		let luma = (SIZE.width * SIZE.height) as usize;
		for (offset, pixel) in pixels[..luma].iter_mut().enumerate() {
			let (x, y) = (offset as u64 % SIZE.width as u64, offset as u64 / SIZE.width as u64);
			*pixel = ((x + y + index * 8) % 256) as u8;
		}
		let timestamp = moq_net::Timestamp::from_micros(index * 1_000_000 / FPS as u64)?;
		encoder.encode(&Frame::new(timestamp, Surface::I420(I420::new(SIZE, pixels)?)))?;
		collect(&mut encoder)?;
	}
	encoder.flush()?;
	collect(&mut encoder)?;
	anyhow::ensure!(
		clip.first().is_some_and(|unit| unit.keyframe),
		"the clip opens on a keyframe"
	);
	Ok(clip)
}

struct Report {
	name: String,
	pictures: u64,
	/// CPU time the executor thread spent while the streams ran.
	host: Duration,
	/// Per tick, how long after its deadline the stream's task ran.
	lateness: Vec<Duration>,
	wall: Duration,
}

/// Decode `clip` as `streams` concurrent 60 fps streams on the current-thread runtime.
async fn decode(clip: &[Unit], streams: usize, output: Output) -> anyhow::Result<Report> {
	let mut catalog = hang::catalog::VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x64,
		constraints: 0,
		level: 42,
	});
	catalog.coded_width = Some(SIZE.width);
	catalog.coded_height = Some(SIZE.height);
	let mut config = DecodeConfig::new();
	config.output = output;

	let mut sinks = Vec::with_capacity(streams);
	for _ in 0..streams {
		sinks.push(Sink::open(&catalog, &config).await?);
	}
	let name = sinks[0].name().to_owned();

	let start = Instant::now();
	let host = thread_cpu();
	let tasks = sinks.into_iter().map(|mut sink| async move {
		let mut interval = tokio::time::interval(Duration::from_micros(1_000_000 / FPS as u64));
		let mut lateness = Vec::with_capacity(clip.len());
		let mut pictures = 0u64;
		for unit in clip {
			let due = interval.tick().await;
			lateness.push(tokio::time::Instant::now() - due);
			sink.decode(unit.payload.clone(), unit.timestamp, unit.keyframe).await?;
			while sink.receive()?.is_some() {
				pictures += 1;
			}
		}
		sink.flush().await?;
		while sink.receive()?.is_some() {
			pictures += 1;
		}
		anyhow::Ok((pictures, lateness))
	});
	let results = futures_util::future::try_join_all(tasks).await?;
	let (host, wall) = (thread_cpu() - host, start.elapsed());

	let mut report = Report {
		name,
		pictures: 0,
		host,
		lateness: Vec::new(),
		wall,
	};
	for (pictures, lateness) in results {
		report.pictures += pictures;
		report.lateness.extend(lateness);
	}
	Ok(report)
}

/// CPU time the calling thread has used.
#[cfg(unix)]
fn thread_cpu() -> Duration {
	let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
	// SAFETY: `now` is a valid out-pointer for the duration of the call.
	unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now) };
	Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}

/// Never called: `main` refuses to run off Unix.
#[cfg(not(unix))]
fn thread_cpu() -> Duration {
	Duration::ZERO
}
