mod scene;

use std::{
	collections::VecDeque,
	net::{Ipv4Addr, SocketAddr},
	sync::Arc,
	time::Duration,
};

use anyhow::Context;
use kio::clock;
use moq_net::Timestamp;
use serde::{Deserialize, Serialize};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	sync::{Semaphore, SemaphorePermit, watch},
};

const FPS: u32 = 25;
// Each viewer owns a CPU renderer and software encoder.
const MAX_VIEWERS: usize = 4;
static VIEWERS: Semaphore = Semaphore::const_new(MAX_VIEWERS);
const CONTROL: &str = "viewer/relay-free";
const VIDEO: &str = "world.hang";
const TIMING_FRAMES: usize = 8;

#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Control {
	sequence: u32,
	keys: Vec<String>,
	// Cumulative offsets, so coalescing snapshots preserves mouse travel.
	pointer: [i32; 2],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FrameTiming {
	sequence: u32,
	timestamp_us: u64,
	wait_ms: f64,
	scene_ms: f64,
	encode_ms: f64,
	rtt_ms: Option<f64>,
}

#[derive(Serialize)]
struct TimingSnapshot {
	frames: VecDeque<FrameTiming>,
	video: VideoStats,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct VideoStats {
	width: u32,
	height: u32,
	target_fps: u32,
	generated_fps: Option<f64>,
}

trait Renderer {
	/// Render the next frame and report whether it reflects a change from the input.
	fn render(&mut self, input: &Control, seconds: f32, pixels: &mut [u32]) -> bool;
}

#[derive(Default)]
struct Grid {
	camera: scene::Camera,
	pointer: [i32; 2],
}

impl Renderer for Grid {
	fn render(&mut self, input: &Control, seconds: f32, pixels: &mut [u32]) -> bool {
		let axis = |positive, negative| {
			f32::from(input.keys.iter().any(|key| key == positive))
				- f32::from(input.keys.iter().any(|key| key == negative))
		};
		let strafe = axis("KeyD", "KeyA");
		let forward = axis("KeyW", "KeyS");
		let yaw = axis("ArrowRight", "ArrowLeft");
		let pitch = axis("ArrowUp", "ArrowDown");
		let [dx, dy] = std::array::from_fn(|i| input.pointer[i].saturating_sub(self.pointer[i]));
		self.pointer = input.pointer;
		let previous = self.camera;
		self.camera.turn(yaw, pitch, seconds);
		self.camera.turn(dx as f32, -(dy as f32), 0.002);
		self.camera.walk(strafe, forward, seconds);
		self.camera.render(pixels);
		self.camera != previous
	}
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
	let bind = parse_bind(std::env::args().nth(1).as_deref())?;
	let http = tokio::net::TcpListener::bind(bind).await?;
	let mut config = moq_tokio::server::Config::default();
	config.listen.bind = Some(moq_tokio::listen::Bind::Addr(http.local_addr()?));
	config.listen.tls.generate = vec!["localhost".into()];
	let listener = config.init()?.listen().await?;
	let addr = listener.local_addr().context("missing WebTransport address")?;
	let fingerprint = listener
		.certificates()
		.fingerprints()
		.into_iter()
		.next()
		.context("missing certificate")?;
	println!("Relay-free producer listening on http://{addr}");

	tokio::select! {
		result = serve_fingerprint(&http, fingerprint) => result?,
		result = accept(listener) => result?,
	}
	Ok(())
}

fn parse_bind(arg: Option<&str>) -> anyhow::Result<SocketAddr> {
	let Some(arg) = arg else {
		return Ok(SocketAddr::from((Ipv4Addr::LOCALHOST, 4444)));
	};
	if let Ok(port) = arg.parse::<u16>() {
		return Ok(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
	}
	arg.parse::<SocketAddr>()
		.with_context(|| format!("expected a port or socket address, got {arg:?}"))
}

async fn serve_fingerprint(listener: &tokio::net::TcpListener, fingerprint: String) -> anyhow::Result<()> {
	let body = fingerprint.into_bytes();
	let headers = format!(
		"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\naccess-control-allow-origin: *\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
		body.len()
	);
	let head: Arc<[u8]> = headers.as_bytes().into();
	let get: Arc<[u8]> = [headers.as_bytes(), &body].concat().into();
	let not_found: Arc<[u8]> = b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
		.as_slice()
		.into();

	// Reserve one lookup per potential viewer without consuming QUIC session slots.
	let handlers = Arc::new(Semaphore::new(MAX_VIEWERS));
	loop {
		let permit = handlers.clone().acquire_owned().await?;
		let (mut stream, _) = match listener.accept().await {
			Ok(connection) => connection,
			Err(err) => {
				eprintln!("Warning: fingerprint accept failed: {err}");
				clock::sleep(Duration::from_millis(100)).await;
				continue;
			}
		};
		let (head, get, not_found) = (head.clone(), get.clone(), not_found.clone());
		tokio::spawn(async move {
			let _permit = permit;
			let mut buf = [0_u8; 4096];
			let read_line = async {
				let mut n = 0;
				loop {
					if let Some(end) = buf[..n].iter().position(|&b| b == b'\n') {
						break Ok::<_, std::io::Error>(Some(end));
					}
					if n == buf.len() {
						break Ok::<_, std::io::Error>(None);
					}
					let read = stream.read(&mut buf[n..]).await?;
					if read == 0 {
						break Ok::<_, std::io::Error>(None);
					}
					n += read;
				}
			};
			let Ok(Ok(Some(end))) = clock::timeout(Duration::from_secs(5), read_line).await else {
				return;
			};
			let line = &buf[..end];
			let reply = if line.starts_with(b"GET /certificate.sha256 ") {
				&get[..]
			} else if line.starts_with(b"HEAD /certificate.sha256 ") {
				&head[..]
			} else {
				&not_found[..]
			};
			let _ = stream.write_all(reply).await;
		});
	}
}

async fn accept(mut listener: moq_tokio::server::Listener) -> anyhow::Result<()> {
	loop {
		let request = listener.accept().await?;
		let Ok(permit) = VIEWERS.try_acquire() else {
			request.reject(moq_net::SessionError::TooManyRequests);
			continue;
		};
		tokio::spawn(async move {
			if let Err(err) = serve(request, permit).await {
				eprintln!("Viewer session ended: {err:#}");
			}
		});
	}
}

async fn serve(request: moq_tokio::server::Request, _permit: SemaphorePermit<'static>) -> anyhow::Result<()> {
	let publish = moq_tokio::origin::spawn();
	let controls = moq_tokio::origin::spawn();
	let incoming = controls.consume();
	let route = publish.route(VIDEO, Default::default())?;
	let session = request
		.with_publisher(publish.consume())
		.with_subscriber(controls)
		.ok()
		.await?;
	let (input_tx, input_rx) = watch::channel((Control::default(), clock::now()));

	tokio::select! {
		_ = session.closed() => Ok(()),
		result = read_control(incoming, input_tx) => result,
		result = publish_video(route.broadcast().clone(), Grid::default(), input_rx, session.clone()) => result,
	}
}

async fn read_control(
	origin: moq_net::origin::Consumer,
	sender: watch::Sender<(Control, clock::Instant)>,
) -> anyhow::Result<()> {
	let mut following = origin.follow(CONTROL, None)?;
	let broadcast = loop {
		if let Some(broadcast) = following.available().await? {
			break broadcast;
		}
	};
	// A snapshot carries eight key codes, two pointer coordinates, and a sequence number.
	let mut config = moq_json::snapshot::consumer::Config::default();
	config.max_size = Some(1024);
	let mut track = moq_json::snapshot::Consumer::<Control>::new(broadcast.track("control")?, config);
	while let Some(sample) = track.latest().await? {
		sender.send_if_modified(|current| {
			if sample.value.sequence <= current.0.sequence {
				return false;
			}
			*current = (sample.value, clock::now());
			true
		});
	}
	Ok(())
}

async fn publish_video(
	mut broadcast: moq_net::broadcast::Producer,
	mut renderer: impl Renderer + Send + 'static,
	mut input: watch::Receiver<(Control, clock::Instant)>,
	session: moq_net::Session,
) -> anyhow::Result<()> {
	let catalog = moq_mux::catalog::Producer::<()>::new(&mut broadcast, Default::default())?;
	let timing_track = broadcast
		.create_track(
			"frame-timing",
			moq_net::track::Info::default().with_timescale(moq_net::Timescale::MICRO),
		)
		.context("duplicate frame timing track")?;
	let mut timing =
		moq_json::snapshot::Producer::new(timing_track, moq_json::snapshot::Config::default().with_deltas(false));
	// Request transport statistics before the first input arrives.
	session.stats();
	let (width, height) = (scene::WIDTH as u32, scene::HEIGHT as u32);
	let mut config = moq_video::encode::Config::new(width, height, moq_video::FrameRate::new(FPS, 1).unwrap());
	config.backend = moq_video::encode::Backend::Software;
	let mut video =
		moq_video::encode::Producer::new(&broadcast, catalog, moq_video::encode::Options::new(config)).await?;
	let mut pixels = vec![0; scene::WIDTH * scene::HEIGHT];
	let mut rgba = vec![0; pixels.len() * 4];
	let mut applied = None;
	let mut remaining_samples = 0;
	let mut samples = TimingSnapshot {
		frames: VecDeque::new(),
		video: VideoStats {
			width,
			height,
			target_fps: FPS,
			generated_fps: None,
		},
	};
	let start = clock::now();
	let mut previous = None;
	let mut rate_sample = None;
	let mut generated_frames = 0_u64;
	let mut ticker = clock::interval_at(start, Duration::from_millis(1000 / u64::from(FPS)));
	ticker.set_missed_tick_behavior(clock::MissedTickBehavior::Skip);
	loop {
		ticker.tick().await;
		let (control, received_at) = input.borrow_and_update().clone();
		let frame_start = clock::now();
		let timestamp_us = frame_start.saturating_duration_since(start).as_micros() as u64;
		let timestamp = Timestamp::from_micros(timestamp_us)?;
		let elapsed = previous
			.replace(frame_start)
			.map(|last| frame_start.saturating_duration_since(last));
		let sequence = control.sequence;
		// Await just one render at a time. Control reads continue during CPU work,
		// and the next tick picks up the latest snapshot with its receipt time.
		let changed;
		(renderer, pixels, changed) = tokio::task::spawn_blocking(move || {
			let changed = renderer.render(&control, step_seconds(elapsed), &mut pixels);
			(renderer, pixels, changed)
		})
		.await?;
		if changed && applied.is_none_or(|(applied, _)| applied != sequence) {
			applied = Some((sequence, received_at));
			remaining_samples = TIMING_FRAMES;
		}
		mark_frame(&mut pixels, applied.map_or(0, |(sequence, _)| sequence));
		for (&rgb, pixel) in pixels.iter().zip(rgba.as_chunks_mut::<4>().0) {
			let [_, r, g, b] = rgb.to_be_bytes();
			*pixel = [r, g, b, 255];
		}
		let surface = moq_video::Surface::rgba(&rgba, moq_video::Size::new(width, height))?;
		let encode_start = clock::now();
		generated_frames += 1;
		let (sampled_at, sampled_frames) = *rate_sample.get_or_insert((encode_start, generated_frames));
		let elapsed = encode_start.saturating_duration_since(sampled_at);
		let report_rate = elapsed >= Duration::from_secs(1);
		if report_rate {
			samples.video.generated_fps = Some((generated_frames - sampled_frames) as f64 / elapsed.as_secs_f64());
			rate_sample = Some((encode_start, generated_frames));
		}
		video.write(moq_video::Frame::new(timestamp, surface)).await?;
		let report_frame = remaining_samples > 0;
		if let Some((sequence, received_at)) = applied
			&& report_frame
		{
			remaining_samples -= 1;
			if samples.frames.len() == TIMING_FRAMES {
				samples.frames.pop_front();
			}
			samples.frames.push_back(FrameTiming {
				sequence,
				timestamp_us,
				wait_ms: millis(frame_start.saturating_duration_since(received_at)),
				scene_ms: millis(encode_start.saturating_duration_since(frame_start)),
				encode_ms: millis(encode_start.elapsed()),
				rtt_ms: session.stats().rtt.map(millis),
			});
		}
		if report_rate || report_frame {
			timing.update(&samples, timestamp)?;
		}
		// Rendering past the frame interval can leave the next tick immediately ready.
		// Give the session driver a turn even when the encoder also writes without waiting.
		tokio::task::yield_now().await;
	}
}

// Advance by wall time at low frame rates, but don't replay a long suspension.
fn step_seconds(elapsed: Option<Duration>) -> f32 {
	elapsed.map_or(1.0 / FPS as f32, |dt| dt.min(Duration::from_millis(250)).as_secs_f32())
}

fn millis(duration: Duration) -> f64 {
	duration.as_secs_f64() * 1_000.0
}

// Two reference cells followed by 32 sequence bits, all embedded in the actual video.
fn mark_frame(pixels: &mut [u32], sequence: u32) {
	const CELL: usize = 6;
	const COLUMNS: usize = 17;
	for (index, white) in [true, false]
		.into_iter()
		.chain((0..32).map(|bit| sequence & (1 << bit) != 0))
		.enumerate()
	{
		let x = CELL * (index % COLUMNS);
		let y = CELL * (index / COLUMNS);
		let color = if white { 0xffffff } else { 0 };
		for row in y..y + CELL {
			let start = row * scene::WIDTH + x;
			pixels[start..start + CELL].fill(color);
		}
	}
}

#[cfg(test)]
mod test;
