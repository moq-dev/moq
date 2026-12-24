#![cfg_attr(
	not(feature = "openh264"),
	expect(dead_code, unused_imports, reason = "only the `openh264` feature uses it")
)]

use moq_mux::catalog::Stream as _;

use super::*;
use crate::encode::Config;

/// A producer for `config` on `track`, publishing the rendition the software encoder probes,
/// with no encoder open until the capture opens one.
async fn producer(
	track: moq_net::track::Producer,
	catalog: &moq_mux::catalog::Producer,
	config: Config,
	bandwidth: moq_net::bandwidth::Allocator,
) -> Producer {
	let mut probe = config.clone();
	probe.backend = encoder::Backend::Software;
	let rendition = probe.probe().await.unwrap();
	Producer::with_track(track, catalog, config, rendition, bandwidth, None).unwrap()
}

/// The ladder's encoders run smallest first with the captured size last, each scaled one at
/// its own default bitrate in the source's color space, and a captured ceiling that a scaled
/// one reaches is refused.
#[test]
fn the_ladder_derives_each_rung() {
	let framerate = crate::FrameRate::new(30, 1).unwrap();
	let source = Size::new(1920, 1080);
	let mut options = Capture {
		bitrate: Some(moq_net::bandwidth::Rate::from_mbps(5)),
		renditions: vec![Rendition::new("ld", 0.1).unwrap(), Rendition::new("sd", 0.25).unwrap()],
		..Capture::default()
	};
	let configs = options.encoders(source, framerate, None).unwrap();
	let sizes: Vec<_> = configs.iter().map(encoder::Config::size).collect();
	assert_eq!(sizes, [Size::new(606, 340), Size::new(960, 540), source]);
	let sd = &configs[1];
	assert_eq!(sd.bitrate, None);
	assert!(sd.resize.is_some());
	// 540 lines would infer standard definition, but the pixels are the HD source's.
	assert_eq!(sd.color, Some(Color::infer(source)));
	assert_eq!(configs[2].resolved_bitrate(), moq_net::bandwidth::Rate::from_mbps(5));

	// The quarter's default at 540p30 tops this ceiling.
	options.bitrate = Some(moq_net::bandwidth::Rate::from_kbps(500));
	let err = options.encoders(source, framerate, None).unwrap_err();
	assert!(format!("{err}").contains("video/sd"), "{err}");
}

/// Two renditions under one name would publish one track twice.
#[tokio::test(start_paused = true)]
async fn a_repeated_rendition_name_is_refused() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let options = Capture {
		renditions: vec![Rendition::new("sd", 0.25).unwrap(), Rendition::new("sd", 0.5).unwrap()],
		..Capture::default()
	};
	assert!(publish_capture(broadcast, catalog, options).is_err());
}

/// Frames without the cursor and no word of it would lose the pointer silently.
#[tokio::test(start_paused = true)]
async fn a_separate_cursor_is_refused() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut options = Capture::default();
	options.capture.cursor = capture::Cursor::Separate;
	let Err(error) = publish_capture(broadcast, catalog, options) else {
		panic!("published without the cursor");
	};
	assert!(matches!(error, Error::UnsupportedConfig(_)), "{error}");
}

/// The ladder registers in order: each scaled track at `video/<name>`, smallest first and
/// funded first, then the captured one.
#[tokio::test(start_paused = true)]
async fn the_ladder_registers_smallest_first() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut options = Capture {
		renditions: vec![Rendition::new("sd", 0.25).unwrap(), Rendition::new("ld", 0.1).unwrap()],
		..Capture::default()
	};
	options.renditions.sort_by(|a, b| a.scale().total_cmp(&b.scale()));
	let tracks = capture_tracks(broadcast, &catalog, &options).unwrap();
	let names: Vec<_> = tracks.iter().map(|track| track.name().to_string()).collect();
	assert_eq!(&names[..2], ["video/ld", "video/sd"]);
	assert!(names[2].ends_with(".avc3"), "{names:?}");
	let priorities: Vec<_> = tracks.iter().map(|track| track.info().priority).collect();
	let video = hang::catalog::PRIORITY.video;
	assert_eq!(priorities, [video, video - 1, video - 2]);
}

#[test]
fn a_capture_before_pts_zero_maps_to_zero() {
	assert_eq!(map_capture_timestamp(-5).unwrap().as_micros().unwrap(), 0);
}

/// Clock fixtures: the real capture loop, fed by a synthetic camera against a pinned
/// broadcast clock, graded on the timestamps a subscriber reads back. The fixture installs a
/// manual clock, since paused tokio time would skip ahead while the encoder thread works:
/// time passes only where a test advances it, so a slow runner moves nothing.
///
/// Each expectation is the acquisition instant measured on the broadcast clock. The loop
/// samples the broadcast clock and then the camera's timeline for each frame, so a published
/// timestamp may land up to `SAMPLING` early, never late.
#[cfg(feature = "openh264")]
mod clock {
	use kio::clock::Wall;
	use std::time::Duration;

	use kio::clock::{Instant, Manual};

	use super::*;
	use crate::capture::Synthetic;

	/// How early a mapped timestamp may land: the gap between the loop's two clock samples.
	const SAMPLING: Duration = Duration::from_millis(250);
	/// Rounding slack on the late side: each clock reading truncates to a microsecond.
	const ROUNDING: u64 = 2;
	/// Retain every fixture group, so a slow runner never evicts one before it is read.
	const RETAIN: Duration = Duration::from_secs(600);

	/// Hands the loop one fixture-supplied stream per camera open.
	struct Opens(tokio::sync::mpsc::UnboundedReceiver<capture::Stream>);

	impl CaptureSource for Opens {
		async fn open(&mut self, _config: &capture::Config) -> Result<capture::Stream, Error> {
			self.0
				.recv()
				.await
				.ok_or_else(|| Error::SourceUnavailable("the fixture stopped opening cameras".to_string()))
		}
	}

	struct Fixture {
		time: kio::clock::Installed,
		epoch: Instant,
		clock: moq_mux::Clock,
		catalog: moq_mux::catalog::Producer,
		consumer: moq_net::broadcast::Consumer,
		_broadcast: moq_net::broadcast::Producer,
		opens: tokio::sync::mpsc::UnboundedSender<capture::Stream>,
		stop: Option<tokio::sync::oneshot::Sender<()>>,
		task: tokio::task::JoinHandle<Result<(), Error>>,
	}

	impl Fixture {
		/// Start the capture loop on a broadcast whose clock began `behind` ago, at `wall`.
		async fn start(behind: Duration, wall: Wall) -> Self {
			Self::start_on(behind, wall, encoder::Backend::Software).await
		}

		/// [`start`](Self::start), capturing through the encoder `kind`.
		async fn start_on(behind: Duration, wall: Wall, kind: encoder::Backend) -> Self {
			let time = Manual::new().install(&tokio::runtime::Handle::current());
			time.advance(behind).unwrap();
			let epoch = kio::clock::now()
				.checked_sub(behind)
				.expect("a monotonic clock that far back");
			let clock = moq_mux::Clock::at(epoch, wall).unwrap();
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let config = moq_mux::catalog::Config::default()
				.with_clock(clock.clone())
				.with_max_age(RETAIN);
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config).unwrap();
			let track = broadcast
				.create_track(
					"video",
					catalog.track_info(hang::catalog::PRIORITY.video).with_max_age(RETAIN),
				)
				.unwrap();

			let mut probe = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
			probe.backend = encoder::Backend::Software;
			let mut producer =
				super::producer(track, &catalog, probe, moq_net::bandwidth::Allocator::unlimited()).await;

			let (opens, rx) = tokio::sync::mpsc::unbounded_channel();
			let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
			let mut capturing = catalog.clone();
			let task = tokio::task::spawn_local(async move {
				let mut source = Opens(rx);
				// Each subscription opens the camera, so a fixture can idle and restart it.
				let options = Capture {
					backend: kind,
					on_demand: true,
					..Capture::default()
				};
				let state = starting();
				let finish = moq_mux::Stop::default();
				tokio::select! {
					res = capture_loop(std::slice::from_mut(&mut producer), &mut source, &options, &mut capturing, &state, None, &finish) => res?,
					_ = stopped => {}
				}
				producer.finish().await.map(drop)
			});

			Self {
				time,
				epoch,
				clock,
				catalog,
				consumer,
				_broadcast: broadcast,
				opens,
				stop: Some(stop),
				task,
			}
		}

		/// Subscribe to the video track, which is what opens the camera.
		async fn subscribe(&self) -> moq_mux::container::Consumer<moq_mux::catalog::hang::Wire> {
			let snapshot = self.catalog.snapshot();
			let (name, rendition) = snapshot.video.renditions.iter().next().expect("the probed rendition");
			let container = moq_mux::catalog::hang::Wire::try_from(rendition).unwrap();
			let track = self
				.consumer
				.track(name)
				.unwrap()
				.subscribe(
					moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
						moq_net::track::Start::Live {
							min: Some(RETAIN),
							max: Some(RETAIN),
						},
					)]),
				)
				.await
				.unwrap();
			moq_mux::container::Consumer::new(track, container)
		}

		/// Plug in the camera the loop opens next.
		fn camera(&self) -> Synthetic {
			self.camera_sized(320, 240)
		}

		/// Plug in a camera that reports its turn, as an iPhone's does, for the loop to open next.
		fn camera_turning(&self) -> Synthetic {
			let (camera, stream) =
				Synthetic::open_turning(crate::Size::new(320, 240), crate::FrameRate::new(30, 1).unwrap());
			self.opens.send(stream).unwrap();
			camera
		}

		/// Plug in a camera of another mode for the loop to open next.
		fn camera_sized(&self, width: u32, height: u32) -> Synthetic {
			let (camera, stream) =
				Synthetic::open(crate::Size::new(width, height), crate::FrameRate::new(30, 1).unwrap());
			self.opens.send(stream).unwrap();
			camera
		}

		/// `instant` on the broadcast clock, in microseconds.
		fn at(&self, instant: Instant) -> u64 {
			u64::try_from(instant.duration_since(self.epoch).as_micros()).unwrap()
		}

		/// Stop the loop and finalize the track, as a clean end of capture does.
		async fn finish(mut self) -> (moq_mux::catalog::Producer, moq_net::broadcast::Consumer) {
			let _ = self.stop.take().expect("finished once").send(());
			self.task.await.unwrap().unwrap();
			(self.catalog, self.consumer)
		}

		/// A frame acquired at `captured` publishes at that instant on the broadcast clock.
		fn assert_acquired(&self, published: u64, captured: Instant) {
			let exact = self.at(captured);
			let early = u64::try_from(SAMPLING.as_micros()).unwrap();
			assert!(
				published + early >= exact && published <= exact + ROUNDING,
				"published {published}us, acquired at {exact}us on the broadcast clock"
			);
		}
	}

	pub(super) fn surface() -> crate::frame::Surface {
		surface_sized(320, 240)
	}

	fn surface_sized(width: u32, height: u32) -> crate::frame::Surface {
		crate::frame::Surface::I420(crate::frame::I420 {
			width,
			height,
			data: vec![0x80; usize::try_from(width * height * 3 / 2).unwrap()],
			color: None,
		})
	}

	pub(super) fn us(micros: u64) -> Timestamp {
		Timestamp::from_micros(micros).unwrap()
	}

	async fn read(track: &mut moq_mux::container::Consumer<moq_mux::catalog::hang::Wire>) -> u64 {
		loop {
			let read = track.read().await.unwrap().expect("a published frame");
			if let moq_mux::container::Read::Frame { frame, .. } = read {
				return u64::try_from(frame.timestamp.as_micros().unwrap()).unwrap();
			}
		}
	}

	/// Read the next frame not already in `seen`: a resubscription replays retained groups first.
	async fn read_new(track: &mut moq_mux::container::Consumer<moq_mux::catalog::hang::Wire>, seen: &[u64]) -> u64 {
		loop {
			let timestamp = read(track).await;
			if !seen.contains(&timestamp) {
				return timestamp;
			}
		}
	}

	/// Each frame maps onto the broadcast clock as it reads then, so a stream follows the clock's
	/// slew toward a stepped wall clock rather than the offset it had when the camera opened.
	#[tokio::test]
	async fn frames_follow_the_broadcast_clocks_slew() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let fixture = Fixture::start(Duration::from_secs(5), Manual::WALL_START).await;
				let mut track = fixture.subscribe().await;
				let camera = fixture.camera();
				camera.push_at(surface(), Instant::now());
				let first = read(&mut track).await;

				// Ten seconds of wall step, slewed at 500 ppm: 50 ms over the next 100 s.
				fixture.time.step_wall(fixture.time.wall() + Duration::from_secs(10));
				fixture.time.advance(Duration::from_secs(100)).unwrap();
				camera.push_at(surface(), Instant::now());
				let published = read(&mut track).await;

				assert!(
					(published - first).abs_diff(100_050_000) <= ROUNDING,
					"{}us apart",
					published - first
				);
				fixture.finish().await;
			})
			.await
	}

	/// A camera whose first frame arrives long after the broadcast began stamps it at its
	/// acquisition: not zero, and not the later instant the loop dequeued it.
	#[tokio::test]
	async fn a_late_first_frame_publishes_its_acquisition() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let fixture = Fixture::start(Duration::from_secs(5), Manual::WALL_START).await;
				let mut track = fixture.subscribe().await;
				let camera = fixture.camera();

				let captured = Instant::now();
				// Delivered well after acquisition: dequeue time must not leak into the timestamp.
				fixture.time.advance(Duration::from_millis(50)).unwrap();
				camera.push_at(surface(), captured);
				let published = read(&mut track).await;

				assert!(published >= 4_000_000, "{published}us restarted the broadcast at zero");
				fixture.assert_acquired(published, captured);
				fixture.finish().await;
			})
			.await
	}

	/// The catalog's stats carry the encoder's target and every frame the camera replaced
	/// before the loop read it, once the loop has read its first.
	#[tokio::test]
	async fn stats_report_the_target_and_skipped_frames() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let fixture = Fixture::start(Duration::from_secs(1), Manual::WALL_START).await;
				let mut track = fixture.subscribe().await;
				let camera = fixture.camera();

				// Replaced before the first read, while the encoder was still opening: not a skip.
				camera.push_at(surface(), Instant::now());
				camera.push_at(surface(), Instant::now());
				read(&mut track).await;
				// Back to back once encoding, so the loop only ever sees the second.
				camera.push_at(surface(), Instant::now());
				camera.push_at(surface(), Instant::now());
				read(&mut track).await;

				let stats = fixture.catalog.stats().remove("video").expect("the video rendition");
				assert_eq!(stats.skipped, 1);
				let ceiling = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap()).resolved_bitrate();
				assert_eq!(stats.bitrate, Some(ceiling.as_bps()));
				fixture.finish().await;
			})
			.await
	}

	/// Frames the camera replaced after the last read still count when the last viewer
	/// leaves before another read.
	#[tokio::test]
	async fn stats_report_skips_left_when_the_viewer_leaves() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let fixture = Fixture::start(Duration::from_secs(1), Manual::WALL_START).await;
				let mut track = fixture.subscribe().await;
				let camera = fixture.camera();
				camera.push_at(surface(), Instant::now());
				read(&mut track).await;

				// The viewer leaves, then the camera replaces a frame before the loop runs again.
				drop(track);
				camera.push_at(surface(), Instant::now());
				camera.push_at(surface(), Instant::now());
				while !camera.released() {
					tokio::task::yield_now().await;
				}

				let stats = fixture.catalog.stats().remove("video").expect("the video rendition");
				assert_eq!(stats.skipped, 1);
				fixture.finish().await;
			})
			.await
	}

	/// A device clock that restarts at zero, mid-stream or across a reopen, continues the
	/// broadcast forward with the device's spacing instead of rewinding it.
	#[tokio::test]
	async fn a_device_clock_restart_continues_forward() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let fixture = Fixture::start(Duration::from_secs(1), Manual::WALL_START).await;
				let mut track = fixture.subscribe().await;
				let camera = fixture.camera();

				// The device numbers from zero, and the clock keeps pace with it.
				camera.push_native(surface(), us(0));
				let first = read(&mut track).await;
				fixture.time.advance(Duration::from_millis(40)).unwrap();
				camera.push_native(surface(), us(40_000));
				let second = read(&mut track).await;
				assert_eq!(second - first, 40_000, "the device's spacing survives");

				// The device restarts its clock without the stream ending, re-anchoring just past
				// the last timestamp and so ahead of the clock.
				camera.push_native(surface(), us(0));
				let restarted = read(&mut track).await;
				assert!(restarted >= second, "{restarted}us rewound behind {second}us");
				fixture.time.advance(Duration::from_millis(40)).unwrap();
				camera.push_native(surface(), us(40_000));
				let resumed = read(&mut track).await;
				assert_eq!(resumed - restarted, 40_000, "the device's spacing resumes");

				// The device goes away and comes back numbering from zero again.
				camera.close();
				let camera = fixture.camera();
				camera.push_native(surface(), us(0));
				let reopened = read(&mut track).await;
				// With the clock still pinned, the previous frame occupies its tick,
				// the discontinuity takes the next, and the keyframe follows it.
				assert_eq!(resumed, fixture.at(Instant::now()) + 1);
				assert_eq!(reopened, resumed + 2);
				fixture.finish().await;
			})
			.await
	}

	/// Releasing the camera while nobody watches keeps the broadcast clock running: the
	/// frame after a resume lands after the idle gap, at its own acquisition.
	#[tokio::test]
	async fn a_restart_after_idle_keeps_the_gap() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let idle = Duration::from_millis(300);
				let fixture = Fixture::start(Duration::from_secs(1), Manual::WALL_START).await;

				let mut track = fixture.subscribe().await;
				let camera = fixture.camera();
				let captured = Instant::now();
				camera.push_at(surface(), captured);
				let before = read(&mut track).await;
				fixture.assert_acquired(before, captured);
				drop(track);
				// The loop releases the camera before the idle gap starts.
				while !camera.released() {
					tokio::task::yield_now().await;
				}
				drop(camera);

				fixture.time.advance(idle).unwrap();

				let mut track = fixture.subscribe().await;
				let camera = fixture.camera();
				let captured = Instant::now();
				camera.push_at(surface(), captured);
				let after = read_new(&mut track, &[before]).await;
				fixture.assert_acquired(after, captured);
				assert!(
					after - before >= u64::try_from(idle.as_micros()).unwrap(),
					"the {idle:?} idle gap collapsed to {}us",
					after - before
				);
				fixture.finish().await;
			})
			.await
	}

	/// A frame that only the drain at a source end returns can still move the rendition to a
	/// new track, and capture follows it there rather than watching the ended one.
	#[tokio::test]
	#[expect(
		clippy::await_holding_lock,
		reason = "the guard only keeps other tests off the process-wide probe, and this runtime has one thread, so holding it across an await blocks nothing"
	)]
	async fn a_drained_frame_that_moves_the_track_is_followed() {
		// A failed drain another test asks for would otherwise land on this test's flush.
		let _probe = crate::encode::backend::probe::exclusive();
		tokio::task::LocalSet::new()
			.run_until(async {
				let kind = encoder::Backend::Named(crate::encode::backend::probe::PIPELINED.into());
				let fixture = Fixture::start_on(Duration::from_secs(1), Manual::WALL_START, kind).await;
				let mut track = fixture.subscribe().await;
				let camera = fixture.camera();
				camera.push_native(surface(), us(0));
				camera.close();
				read(&mut track).await;

				// Reopened four times the size, its one frame comes out of the drain alone.
				fixture.time.advance(Duration::from_millis(40)).unwrap();
				let camera = fixture.camera_sized(640, 480);
				camera.push_native(surface_sized(640, 480), us(40_000));
				camera.close();
				while track.read().await.unwrap().is_some() {}

				let mut moved = fixture.subscribe().await;
				let first = read(&mut moved).await;
				// A viewer of the new track opens the camera again.
				fixture.time.advance(Duration::from_millis(40)).unwrap();
				let camera = fixture.camera_sized(640, 480);
				camera.push_native(surface_sized(640, 480), us(80_000));
				camera.close();
				let second = read_new(&mut moved, &[first]).await;
				assert!(second > first, "the new track carries the reopened camera");
				fixture.finish().await;
			})
			.await
	}

	/// A reopen onto a mode the probed level cannot carry is a new codec string, so it moves
	/// the rendition to a new track: the old one ends, and a viewer who follows the catalog
	/// there reopens the camera on it.
	#[tokio::test]
	async fn a_reopen_onto_a_new_level_follows_the_new_track() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let fixture = Fixture::start(Duration::from_secs(1), Manual::WALL_START).await;
				let probed = fixture
					.catalog
					.snapshot()
					.video
					.renditions
					.keys()
					.next()
					.unwrap()
					.clone();
				let mut track = fixture.subscribe().await;
				let camera = fixture.camera();
				camera.push_native(surface(), us(0));
				read(&mut track).await;

				// The device goes away and comes back in a mode four times the size.
				camera.close();
				// Reopening takes the device a while, so its first frame is newer than the last.
				fixture.time.advance(Duration::from_millis(40)).unwrap();
				let camera = fixture.camera_sized(640, 480);
				camera.push_native(surface_sized(640, 480), us(40_000));
				// The probed track ends without the reopened camera's frames.
				while let Some(read) = track.read().await.unwrap() {
					assert!(
						!matches!(read, moq_mux::container::Read::Frame { .. }),
						"the reopened camera publishes on the probed track"
					);
				}

				let mut moved = fixture.subscribe().await;
				let name = fixture
					.catalog
					.snapshot()
					.video
					.renditions
					.keys()
					.next()
					.unwrap()
					.clone();
				assert_eq!(name, format!("{probed}/1"));
				// Another reopen, another while.
				fixture.time.advance(Duration::from_millis(40)).unwrap();
				let camera = fixture.camera_sized(640, 480);
				camera.push_native(surface_sized(640, 480), us(80_000));
				let first = read(&mut moved).await;
				let second = read_new(&mut moved, &[first]).await;
				assert!(second > first, "the new track carries the reopened camera");
				fixture.finish().await;
			})
			.await
	}

	/// A phone that turns writes the turn to the catalog before the frame that first shows it,
	/// and an upright phone leaves it out, as browser capture does.
	#[tokio::test]
	async fn a_turning_camera_writes_its_rotation_to_the_catalog() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let fixture = Fixture::start(Duration::from_secs(1), Manual::WALL_START).await;
				let mut track = fixture.subscribe().await;
				let camera = fixture.camera_turning();
				assert_eq!(fixture.catalog.snapshot().video.rotation, None);

				camera.turn(90.0);
				camera.push_at(surface(), Instant::now());
				read(&mut track).await;
				assert_eq!(fixture.catalog.snapshot().video.rotation, Some(90.0));

				camera.turn(270.0);
				camera.push_at(surface(), Instant::now());
				read(&mut track).await;
				assert_eq!(fixture.catalog.snapshot().video.rotation, Some(270.0));

				camera.turn(0.0);
				camera.push_at(surface(), Instant::now());
				read(&mut track).await;
				assert_eq!(fixture.catalog.snapshot().video.rotation, None);
				fixture.finish().await;
			})
			.await
	}

	/// Turn a camera to 90 over a catalog rotated 270, let the application write `edited`
	/// over it if any, end the capture, and return the rotation left behind.
	async fn rotation_after_capture(edited: Option<f64>) -> Option<f64> {
		let mut fixture = Fixture::start(Duration::from_secs(1), Manual::WALL_START).await;
		let mut set = fixture.catalog.modify(None).unwrap();
		set.video.rotation = Some(270.0);
		set.commit().unwrap();

		let mut track = fixture.subscribe().await;
		let camera = fixture.camera_turning();
		camera.turn(90.0);
		camera.push_at(surface(), Instant::now());
		read(&mut track).await;
		assert_eq!(fixture.catalog.snapshot().video.rotation, Some(90.0));
		if let Some(edited) = edited {
			let mut set = fixture.catalog.modify(None).unwrap();
			set.video.rotation = Some(edited);
			set.commit().unwrap();
		}
		let (catalog, _) = fixture.finish().await;
		catalog.snapshot().video.rotation
	}

	/// A turn a capture wrote leaves with it, so a screen share published next on the same
	/// catalog does not play sideways.
	#[tokio::test]
	async fn an_ended_capture_restores_the_rotation_it_replaced() {
		let left = tokio::task::LocalSet::new()
			.run_until(rotation_after_capture(None))
			.await;
		assert_eq!(left, Some(270.0));
	}

	/// A rotation the application wrote after the capture's stays when the capture ends.
	#[tokio::test]
	async fn an_ended_capture_keeps_a_later_rotation() {
		let left = tokio::task::LocalSet::new()
			.run_until(rotation_after_capture(Some(180.0)))
			.await;
		assert_eq!(left, Some(180.0));
	}

	/// A camera that reports no turn, as every one off iOS does, leaves the catalog's rotation
	/// to the application.
	#[tokio::test]
	async fn a_camera_without_a_turn_leaves_the_rotation_alone() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let mut fixture = Fixture::start(Duration::from_secs(1), Manual::WALL_START).await;
				let mut set = fixture.catalog.modify(None).unwrap();
				set.video.rotation = Some(180.0);
				set.commit().unwrap();

				let mut track = fixture.subscribe().await;
				let camera = fixture.camera();
				camera.push_at(surface(), Instant::now());
				read(&mut track).await;
				assert_eq!(fixture.catalog.snapshot().video.rotation, Some(180.0));
				fixture.finish().await;
			})
			.await
	}

	/// A wall step leaves the advertised mapping pinned.
	#[tokio::test]
	async fn a_wall_step_preserves_the_advertised_mapping() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let wall = Manual::WALL_START;
				let fixture = Fixture::start(Duration::from_secs(1), wall).await;
				let advertised = fixture.catalog.snapshot().sync.clock;
				assert_eq!(advertised, fixture.clock.wall());
				fixture.time.step_wall(fixture.time.wall() + Duration::from_secs(3600));

				let mut track = fixture.subscribe().await;
				let camera = fixture.camera();
				let captured = Instant::now();
				camera.push_at(surface(), captured);
				let published = read(&mut track).await;

				// Timestamps follow the monotonic epoch and map to walls under the pinned mapping.
				fixture.assert_acquired(published, captured);
				let mapped = advertised.unwrap().wall_clock(us(published)).unwrap();
				assert_eq!(mapped, wall + Duration::from_micros(published));
				assert_eq!(fixture.clock.wall(), advertised);
				assert_eq!(fixture.catalog.snapshot().sync.clock, advertised);
				fixture.finish().await;
			})
			.await
	}
}

/// Publish fixtures: the real capture publish against sources that answer, or never do, on cue.
#[cfg(feature = "openh264")]
mod publish {
	mod grant;

	use std::collections::VecDeque;
	use std::sync::Arc;
	use std::sync::atomic::{AtomicUsize, Ordering};
	use std::time::Duration;

	use super::clock::{surface, us};
	use super::*;
	use crate::capture::Synthetic;
	use crate::encode::backend::probe;

	/// Hands out one queued stream per open, then stalls like a permission prompt nobody answers.
	struct Streams {
		queued: VecDeque<capture::Stream>,
		opens: Arc<AtomicUsize>,
	}

	impl Streams {
		fn new(queued: impl IntoIterator<Item = capture::Stream>) -> Self {
			Self {
				queued: queued.into_iter().collect(),
				opens: Arc::default(),
			}
		}
	}

	impl CaptureSource for Streams {
		async fn open(&mut self, _config: &capture::Config) -> Result<capture::Stream, Error> {
			self.opens.fetch_add(1, Ordering::SeqCst);
			match self.queued.pop_front() {
				Some(stream) => Ok(stream),
				None => std::future::pending().await,
			}
		}
	}

	fn camera() -> (Synthetic, capture::Stream) {
		Synthetic::open(crate::Size::new(320, 240), crate::FrameRate::new(30, 1).unwrap())
	}

	async fn until(done: impl Fn() -> bool) {
		while !done() {
			tokio::task::yield_now().await;
		}
	}

	/// [`publish_capture`] from `source` rather than a device.
	async fn publish_from(
		broadcast: moq_net::broadcast::Producer,
		catalog: moq_mux::catalog::Producer,
		options: Capture,
		source: impl CaptureSource,
	) -> Result<(), Error> {
		let (_, driver) = publish_capture(broadcast, catalog, options)?;
		driver.run_from(source).await
	}

	async fn status(publication: &mut Publication, reached: impl Fn(&Status) -> bool) {
		while !reached(publication.state().status()) {
			publication.changed().await.expect("driver still alive");
		}
	}

	/// What the capture is fed next, one at a time.
	enum Step {
		/// A frame 10ms after the previous one, waited on until the first subscriber has it.
		Frame(crate::frame::Surface),
		/// Another subscriber joining at the live edge, held until the end.
		Join,
	}

	/// A frame of seeded noise, which no encoder can predict from the one before it.
	fn noise(seed: u32) -> crate::frame::Surface {
		let mut state = seed.wrapping_mul(2_654_435_761) | 1;
		let data = (0..320 * 240 * 3 / 2)
			.map(|_| {
				state ^= state << 13;
				state ^= state >> 17;
				state ^= state << 5;
				120 + (state as u8 >> 4)
			})
			.collect();
		crate::frame::Surface::I420(crate::frame::I420 {
			width: 320,
			height: 240,
			data,
			color: None,
		})
	}

	/// Drive the real capture publish through `steps`, returning the info the track advertised and the
	/// payload size of every frame the first subscriber read, grouped as it read them.
	async fn capture_groups(steps: Vec<Step>) -> (moq_net::track::Info, Vec<Vec<usize>>) {
		use moq_mux::container::Container as _;

		let started = kio::clock::Instant::now();
		let result = local(async {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let options = Capture {
				backend: encoder::Backend::Software,
				// Room for noise, which rate control would otherwise skip frames of.
				bitrate: Some(moq_net::bandwidth::Rate::from_mbps(4)),
				..Capture::default()
			};
			// Ten nominal fps makes the default two-second GOP twenty frames, which every
			// script below stays inside. The capture keeps the probe's camera.
			let rate = crate::FrameRate::new(10, 1).unwrap();
			let (camera, stream) = Synthetic::open(crate::Size::new(320, 240), rate);
			let run = tokio::task::spawn_local(publish_from(
				broadcast.clone(),
				catalog,
				options,
				Streams::new([stream]),
			));
			let mut catalog = moq_mux::catalog::Consumer::<()>::new(&consumer, moq_mux::catalog::CatalogFormat::Hang)
				.await
				.unwrap();
			let (name, mut subscriber, format) = loop {
				let snapshot = catalog.next().await.unwrap().expect("a catalog").value;
				if let Some((name, rendition)) = snapshot.video.renditions.iter().next() {
					break (
						name.clone(),
						consumer.track(name).unwrap().subscribe(None).await.unwrap(),
						moq_mux::catalog::hang::Wire::try_from(rendition).unwrap(),
					);
				}
			};
			let info = subscriber.info().clone();

			// Each picture the subscriber reads, with the group it arrived in.
			let (published, mut received) = tokio::sync::mpsc::unbounded_channel();
			let collect = tokio::task::spawn_local(async move {
				while let Some(mut group) = subscriber.recv_group().await.unwrap() {
					while let Some(wire) = group.read_frame().await.unwrap() {
						for frame in format.decode(wire).unwrap() {
							// A discontinuity carries no encoded picture.
							if format.end(&frame).is_none() {
								published.send((group.start, frame.payload.len())).unwrap();
							}
						}
					}
				}
			});

			let mut groups: Vec<Vec<usize>> = Vec::new();
			let mut sequence = None;
			let mut joined = Vec::new();
			let mut millis = 0;
			for step in steps {
				match step {
					Step::Frame(surface) => {
						camera.push_native(surface, us(millis * 1000));
						millis += 10;
						// Wait for delivery before the next step, which also keeps the
						// capture's latest slot from being replaced.
						let (group, len) = received.recv().await.expect("the frame reached the subscriber");
						if sequence != Some(group) {
							sequence = Some(group);
							groups.push(Vec::new());
						}
						groups.last_mut().unwrap().push(len);
					}
					Step::Join => joined.push(consumer.track(&name).unwrap().subscribe(None).await.unwrap()),
				}
			}
			assert!(!run.is_finished(), "the capture ended early: {:?}", run.await);
			run.abort();
			collect.abort();
			(info, groups)
		})
		.await;
		assert_eq!(started.elapsed(), Duration::ZERO);
		result
	}

	/// A capture whose encoder always cuts advertises the refresh ratio, and a join opens a
	/// group at the next frame only once the deltas outweigh it, well within 500ms of the
	/// keyframe before.
	#[tokio::test(start_paused = true)]
	async fn a_join_over_the_refresh_ratio_forces_a_keyframe() {
		let mut steps = vec![
			Step::Frame(noise(0)),
			Step::Frame(surface()),
			Step::Frame(surface()),
			// Two flat deltas cost next to nothing against a noise keyframe.
			Step::Join,
			Step::Frame(surface()),
		];
		steps.extend((1..=10).map(|seed| Step::Frame(noise(seed))));
		steps.extend([Step::Join, Step::Frame(surface()), Step::Frame(surface())]);
		let (info, groups) = capture_groups(steps).await;
		assert_eq!(info.refresh.ratio, Some(REFRESH));

		let lengths: Vec<_> = groups.iter().map(Vec::len).collect();
		assert_eq!(lengths, [14, 2], "only the second join cut, at the frame after it");
		let ratio = usize::try_from(REFRESH).unwrap();
		let first = &groups[0];
		assert!(
			first[1..3].iter().sum::<usize>() <= ratio * first[0],
			"the first join was under the ratio: {first:?}"
		);
		assert!(
			first[1..].iter().sum::<usize>() > ratio * first[0],
			"the second join was over the ratio: {first:?}"
		);
	}

	/// Refresh is advertised only when every backend the encoder may open honors a cut, since
	/// the track info is fixed before the capture learns which one it got.
	#[tokio::test(start_paused = true)]
	async fn a_backend_that_may_refuse_cuts_advertises_no_refresh() {
		for (kind, refresh) in [
			(encoder::Backend::Software, Some(REFRESH)),
			(encoder::Backend::Named(probe::NO_CUT.into()), None),
		] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let options = Capture {
				backend: kind,
				..Capture::default()
			};
			let track = capture_tracks(broadcast.clone(), &catalog, &options)
				.unwrap()
				.pop()
				.unwrap();
			assert_eq!(track.info().refresh.ratio, refresh);
		}
	}

	/// Run the test and its locally spawned capture tasks together.
	///
	/// Off Apple, encoding waits on an OS thread, so a blocking task keeps Tokio from
	/// auto-advancing the paused clock to a timer deadline while that thread answers.
	async fn local<T>(test: impl std::future::Future<Output = T>) -> T {
		let (hold, released) = tokio::sync::oneshot::channel::<()>();
		let clock = tokio::task::spawn_blocking(move || {
			let _ = released.blocking_recv();
		});
		let result = tokio::task::LocalSet::new().run_until(test).await;
		drop(hold);
		clock.await.unwrap();
		result
	}

	/// The name of the first video rendition `consumer`'s catalog publishes.
	async fn rendition_name(consumer: &moq_net::broadcast::Consumer) -> String {
		let mut catalog = moq_mux::catalog::Consumer::<()>::new(consumer, moq_mux::catalog::CatalogFormat::Hang)
			.await
			.unwrap();
		loop {
			let snapshot = catalog.next().await.unwrap().expect("a catalog").value;
			if let Some(name) = snapshot.video.renditions.keys().next() {
				return name.clone();
			}
		}
	}

	/// Nobody watching, the capture still encodes, from the probe's camera rather than a
	/// second open, and a subscriber arriving later reads what it wrote meanwhile.
	#[tokio::test(start_paused = true)]
	async fn an_unwatched_capture_keeps_its_past() {
		local(async {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let mut options = Capture {
				backend: encoder::Backend::Software,
				..Capture::default()
			};
			// Half a frame per second rounds the default two-second GOP down to one frame, so
			// every frame opens a group.
			options.capture.framerate = Some(crate::FrameRate::new(1, 2).unwrap());
			let (camera, stream) = camera();
			let source = Streams::new([stream]);
			let opens = source.opens.clone();
			let run = tokio::task::spawn_local(publish_from(broadcast.clone(), catalog, options, source));

			let name = rendition_name(&consumer).await;
			let mut track = consumer.track(&name).unwrap();
			// Each frame opens a group of its own, starting at the frame's pts.
			camera.push_native(surface(), us(0));
			let first = track.largest().await.expect("the track is live").group;
			camera.push_native(surface(), us(2_000_000));
			while track.largest().await.expect("the track is live").group < first + 2_000_000 {}
			assert_eq!(
				opens.load(Ordering::SeqCst),
				1,
				"the capture reopened the probe's camera"
			);
			assert!(!camera.released(), "the capture released its camera");

			let mut subscriber = consumer
				.track(&name)
				.unwrap()
				.subscribe(
					moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
						moq_net::track::Start::Live {
							min: Some(Duration::from_secs(5)),
							max: Some(Duration::from_secs(5)),
						},
					)
					.with_order(moq_net::track::Order::Ascending)]),
				)
				.await
				.unwrap();
			// The groups start their frames' pts apart, wherever the capture's timeline begins.
			let first = subscriber.recv_group().await.unwrap().expect("a cached group").start;
			let second = subscriber.recv_group().await.unwrap().expect("a cached group").start;
			assert_eq!(second - first, 2_000_000);

			assert!(!run.is_finished(), "the capture ended early: {:?}", run.await);
			run.abort();
		})
		.await
	}

	/// The driver holds the catalog from [`publish_capture`] until its probe registers the
	/// rendition, so the lone hinted video opens it with its join interval declared at once, before
	/// any frame is captured, rather than waiting a window it won't fill without a viewer.
	#[tokio::test(start_paused = true)]
	async fn a_capture_declares_its_join_interval_in_the_first_catalog() {
		local(async {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let options = Capture {
				backend: encoder::Backend::Software,
				on_demand: true,
				..Capture::default()
			};
			let (_probed, probe) = camera();
			let source = Streams::new([probe]);
			let (mut publication, driver) = publish_capture(broadcast.clone(), catalog.clone(), options).unwrap();
			let run = tokio::task::spawn_local(driver.run_from(source));
			status(&mut publication, |status| matches!(status, Status::Waiting)).await;
			let snapshot = catalog.snapshot();
			assert_eq!(snapshot.video.renditions.len(), 1);
			assert!(
				snapshot.sync.interval.is_some(),
				"the join interval waits for no window"
			);
			run.abort();
		})
		.await;
	}

	/// Cancelling the driver while its probe waits on a camera nobody grants releases the catalog it
	/// held: a viewer's first catalog lists the audio published meanwhile, and no video.
	#[tokio::test(start_paused = true)]
	async fn cancelling_a_stalled_probe_releases_the_catalog_to_concurrent_audio() {
		local(async {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let options = Capture {
				backend: encoder::Backend::Software,
				on_demand: true,
				..Capture::default()
			};
			let source = Streams::new([]);
			let opens = source.opens.clone();
			let (_publication, driver) = publish_capture(broadcast.clone(), catalog.clone(), options).unwrap();
			let run = tokio::task::spawn_local(driver.run_from(source));
			until(|| opens.load(Ordering::SeqCst) == 1).await;

			// Audio joins while the probe stalls.
			let reserved = catalog.reserve().with_interval(Duration::from_millis(20));
			let track = broadcast
				.create_track("audio", catalog.track_info(hang::catalog::PRIORITY.audio))
				.unwrap();
			let _audio = reserved
				.audio(
					track,
					moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
					hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2),
				)
				.unwrap();
			drop(reserved);

			let first = tokio::task::spawn_local(async move {
				let mut catalogs =
					moq_mux::catalog::Consumer::<()>::new(&consumer, moq_mux::catalog::CatalogFormat::Hang)
						.await
						.unwrap();
				catalogs.next().await.unwrap().expect("a catalog").value
			});
			for _ in 0..100 {
				tokio::task::yield_now().await;
			}
			assert!(!first.is_finished(), "the stalled probe withholds the catalog");

			run.abort();
			assert!(run.await.unwrap_err().is_cancelled());
			let first = first.await.unwrap();
			assert_eq!(
				first.audio.renditions.keys().collect::<Vec<_>>(),
				["audio"],
				"the first catalog lists the audio"
			);
			assert!(first.video.renditions.is_empty(), "and no video: {:?}", first.video);
		})
		.await;
	}

	/// Finishing a live capture ends its track cleanly after what it already encoded, and
	/// repeating the request changes nothing.
	#[tokio::test(start_paused = true)]
	async fn a_finished_capture_ends_its_track_cleanly() {
		local(async {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let options = Capture {
				backend: encoder::Backend::Software,
				..Capture::default()
			};
			let (camera, stream) = camera();
			let (publication, driver) = publish_capture(broadcast.clone(), catalog, options).unwrap();
			let run = tokio::task::spawn_local(driver.run_from(Streams::new([stream])));

			let name = rendition_name(&consumer).await;
			let mut subscriber = consumer.track(&name).unwrap().subscribe(None).await.unwrap();
			camera.push_native(surface(), us(0));
			assert!(subscriber.recv_group().await.unwrap().is_some());

			publication.finish();
			publication.finish();
			run.await.unwrap().unwrap();
			while subscriber.recv_group().await.expect("finished cleanly").is_some() {}
		})
		.await
	}

	/// Finishing a capture whose camera never opens ends it at once rather than waiting on
	/// the open.
	#[tokio::test(start_paused = true)]
	async fn finishing_a_stalled_open_ends_the_capture() {
		local(async {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let options = Capture {
				backend: encoder::Backend::Software,
				..Capture::default()
			};
			let (publication, driver) = publish_capture(broadcast, catalog, options).unwrap();
			let run = tokio::task::spawn_local(driver.run_from(Streams::new([])));
			tokio::task::yield_now().await;
			publication.finish();
			run.await.unwrap().unwrap();
		})
		.await
	}

	#[tokio::test(start_paused = true)]
	async fn thumbnail_alone_wakes_and_releases_capture() {
		local(async {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let options = Capture {
				backend: encoder::Backend::Software,
				on_demand: true,
				thumbnail: true,
				..Capture::default()
			};
			let (probed, probe) = camera();
			let (camera, stream) =
				Synthetic::open_turning(crate::Size::new(320, 240), crate::FrameRate::new(30, 1).unwrap());
			let source = Streams::new([probe, stream]);
			let opens = source.opens.clone();
			let (mut publication, driver) = publish_capture(broadcast.clone(), catalog.clone(), options).unwrap();
			let run = tokio::task::spawn_local(driver.run_from(source));
			status(&mut publication, |s| matches!(s, Status::Waiting)).await;
			assert!(probed.released());
			assert_eq!(opens.load(Ordering::SeqCst), 1);
			let snapshot = catalog.snapshot();
			let (name, config) = snapshot.thumbnail.renditions.iter().next().unwrap();
			assert_eq!(config.mime, "image/jpeg");
			let mut reader = broadcast.consume().track(name).unwrap().subscribe(None).await.unwrap();
			status(&mut publication, |s| matches!(s, Status::Live)).await;
			camera.push_native(surface(), us(0));
			let mut group = reader.recv_group().await.unwrap().unwrap();
			assert!(
				group
					.read_frame()
					.await
					.unwrap()
					.unwrap()
					.payload
					.starts_with(&[0xff, 0xd8])
			);
			assert!(group.read_frame().await.unwrap().is_none());
			camera.turn(90.0);
			camera.push_native(surface(), us(33_333));
			assert!(reader.recv_group().await.unwrap().is_none());
			let turned = catalog.snapshot();
			assert!(!turned.thumbnail.renditions.contains_key(name));
			let preview = turned.thumbnail.renditions.values().next().unwrap();
			assert_eq!((preview.width, preview.height), (240, 320));
			drop(reader);
			status(&mut publication, |s| matches!(s, Status::Waiting)).await;
			assert!(camera.released());
			run.abort();
			assert!(run.await.unwrap_err().is_cancelled());
		})
		.await;
	}

	/// Reading the orientation follows live flips and rotations under the camera's own turn, and
	/// publishes nothing itself.
	#[tokio::test(start_paused = true)]
	async fn reading_the_preview_orientation_publishes_nothing() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut reader = catalog.consume().unwrap();
		let size = Size::new(320, 240);
		let read = |catalog: &mut moq_mux::catalog::Producer, degrees| {
			let options = Preview::options(catalog, size, degrees).unwrap();
			(options.rotation, options.flip)
		};
		use thumbnail::Rotation;

		assert_eq!(read(&mut catalog, None), (Rotation::R0, false));
		assert!(futures::poll!(std::pin::pin!(reader.next())).is_pending());

		catalog
			.mutate(
				|catalog| {
					// The video section goes out only with a rendition to describe.
					let codec: hang::catalog::VideoCodec = "avc3.42c00d".parse().unwrap();
					let config = hang::catalog::VideoConfig::new(codec);
					catalog.video.renditions.insert("video".to_string(), config);
					catalog.video.rotation = Some(180.0);
					catalog.video.flip = Some(true);
				},
				None,
			)
			.unwrap();
		assert_eq!(reader.next().await.unwrap().unwrap().value.video.flip, Some(true));

		assert_eq!(read(&mut catalog, None), (Rotation::R180, true));
		assert_eq!(read(&mut catalog, Some(90)), (Rotation::R90, true));
		// An upright camera is a turn too.
		assert_eq!(read(&mut catalog, Some(0)), (Rotation::R0, true));
		assert!(futures::poll!(std::pin::pin!(reader.next())).is_pending());
	}

	/// A flip moves the thumbnail to a fresh track mid-capture. Once the catalog has closed, the
	/// capture runs on with the track it has, even if the camera turns.
	#[tokio::test(start_paused = true)]
	async fn a_closed_catalog_keeps_the_thumbnail() {
		local(async {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let mut catalog =
				moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let options = Capture {
				backend: encoder::Backend::Software,
				thumbnail: true,
				..Capture::default()
			};
			let (camera, stream) =
				Synthetic::open_turning(crate::Size::new(320, 240), crate::FrameRate::new(30, 1).unwrap());
			let (mut publication, driver) = publish_capture(broadcast.clone(), catalog.clone(), options).unwrap();
			let run = tokio::task::spawn_local(driver.run_from(Streams::new([stream])));
			status(&mut publication, |s| matches!(s, Status::Live)).await;
			let still = |catalog: &moq_mux::catalog::Producer| {
				let snapshot = catalog.snapshot();
				assert_eq!(snapshot.thumbnail.renditions.len(), 1);
				snapshot.thumbnail.renditions.into_keys().next().unwrap()
			};

			let upright = still(&catalog);
			catalog.mutate(|catalog| catalog.video.flip = Some(true), None).unwrap();
			camera.push_native(surface(), us(0));
			until(|| still(&catalog) != upright).await;

			let flipped = still(&catalog);
			catalog.finish().unwrap();
			camera.turn(90.0);
			camera.push_native(surface(), us(33_333));
			// The loop follows the turn in the same poll that takes the frame.
			until(|| camera.taken()).await;
			assert_eq!(still(&catalog), flipped);
			assert!(matches!(publication.state().status(), Status::Live));
			let track = broadcast.consume().track(&flipped).unwrap();
			let mut reader = track.subscribe(None).await.unwrap();
			let group = reader.recv_group().await.unwrap();
			assert!(group.is_some(), "the thumbnail outlives the catalog");

			publication.finish();
			run.await.unwrap().unwrap();
		})
		.await;
	}

	/// On demand, the probe's camera closes at once, and only a viewer opens it again.
	#[tokio::test(start_paused = true)]
	async fn on_demand_opens_the_camera_for_a_viewer() {
		local(async {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let options = Capture {
				backend: encoder::Backend::Software,
				on_demand: true,
				..Capture::default()
			};
			let (probed, probe) = camera();
			let (camera, stream) = camera();
			let source = Streams::new([probe, stream]);
			let opens = source.opens.clone();
			let (mut publication, driver) = publish_capture(broadcast.clone(), catalog, options).unwrap();
			assert!(matches!(publication.state().status(), Status::Starting));
			let run = tokio::task::spawn_local(driver.run_from(source));

			let name = rendition_name(&consumer).await;
			until(|| probed.released()).await;
			assert_eq!(opens.load(Ordering::SeqCst), 1, "only the probe opened the camera");
			status(&mut publication, |status| matches!(status, Status::Waiting)).await;

			let mut subscriber = consumer.track(&name).unwrap().subscribe(None).await.unwrap();
			camera.push_native(surface(), us(0));
			subscriber.recv_group().await.unwrap().expect("a group");
			assert_eq!(opens.load(Ordering::SeqCst), 2, "the viewer opened the camera");
			assert!(matches!(publication.state().status(), Status::Live));

			drop(subscriber);
			until(|| camera.released()).await;
			status(&mut publication, |status| matches!(status, Status::Waiting)).await;
			assert!(!run.is_finished(), "the capture ended early: {:?}", run.await);
			let mut subscriber = consumer.track(&name).unwrap().subscribe(None).await.unwrap();
			run.abort();
			assert!(run.await.unwrap_err().is_cancelled());
			// Dropping the driver's future cancels the publication and drops its track unfinished,
			// though the driver and its producer each held a clone.
			let error = loop {
				match subscriber.recv_group().await {
					Ok(Some(_)) => {}
					Ok(None) => panic!("the cancelled track ended cleanly"),
					Err(error) => break error,
				}
			};
			assert!(matches!(error, moq_net::Error::Dropped), "{error:?}");
			let mut last = None;
			while let Some(state) = publication.changed().await {
				last = Some(state);
			}
			assert!(matches!(last.as_ref().map(State::status), Some(Status::Cancelled)));
			assert!(publication.is_finished());
		})
		.await
	}

	/// Finishing an on-demand capture while it is live ends directly, without returning to waiting.
	#[tokio::test(start_paused = true)]
	async fn finishing_an_on_demand_capture_ends_without_waiting() {
		local(async {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let options = Capture {
				backend: encoder::Backend::Software,
				on_demand: true,
				..Capture::default()
			};
			let (probed, probe) = camera();
			let (camera, stream) = camera();
			let source = Streams::new([probe, stream]);
			let (mut publication, driver) = publish_capture(broadcast, catalog, options).unwrap();
			let run = tokio::task::spawn_local(driver.run_from(source));

			let name = rendition_name(&consumer).await;
			until(|| probed.released()).await;
			let mut subscriber = consumer.track(&name).unwrap().subscribe(None).await.unwrap();
			camera.push_native(surface(), us(0));
			subscriber.recv_group().await.unwrap().expect("a group");
			status(&mut publication, |status| matches!(status, Status::Live)).await;

			publication.finish();
			assert!(run.await.unwrap().is_ok());
			let ended = publication.changed().await.expect("ended state");
			assert!(matches!(ended.status(), Status::Ended));
			assert!(publication.changed().await.is_none());
		})
		.await
	}

	/// A capture whose camera fails to reopen drops its track unfinished, though the driver and
	/// its producer each held a clone, so a waiting viewer learns the publish is over.
	#[tokio::test(start_paused = true)]
	async fn a_failed_source_drops_the_track() {
		struct Failing(Option<capture::Stream>);
		impl CaptureSource for Failing {
			async fn open(&mut self, _config: &capture::Config) -> Result<capture::Stream, Error> {
				self.0
					.take()
					.ok_or_else(|| Error::SourceUnavailable("unplugged".into()))
			}
		}

		local(async {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let options = Capture {
				backend: encoder::Backend::Software,
				on_demand: true,
				..Capture::default()
			};
			let (_probed, probe) = camera();
			let (publication, driver) = publish_capture(broadcast.clone(), catalog, options).unwrap();
			let run = tokio::task::spawn_local(driver.run_from(Failing(Some(probe))));

			let name = rendition_name(&consumer).await;
			// The viewer asks for the camera again, which fails.
			let mut subscriber = consumer.track(&name).unwrap().subscribe(None).await.unwrap();
			assert!(matches!(run.await.unwrap(), Err(Error::SourceUnavailable(_))));
			let error = loop {
				match subscriber.recv_group().await {
					Ok(Some(_)) => {}
					Ok(None) => panic!("the failed track ended cleanly"),
					Err(error) => break error,
				}
			};
			assert!(matches!(error, moq_net::Error::Dropped), "{error:?}");
			drop(publication);
		})
		.await
	}

	/// Feed `camera` a frame at a time and drive `run` until the bitrates the probe encoder
	/// accepted satisfy `done`, returning them. The producer follows its grant between frames.
	async fn settle(
		mut run: std::pin::Pin<&mut impl std::future::Future<Output = Result<(), Error>>>,
		camera: &Synthetic,
		micros: &mut u64,
		done: impl Fn(&[u64]) -> bool,
	) -> Vec<u64> {
		let mut accepted = Vec::new();
		loop {
			accepted.extend(probe::bitrates());
			if done(&accepted) {
				return accepted;
			}
			camera.push_native(surface(), us(*micros));
			*micros += 33_333;
			tokio::select! {
				res = &mut run => panic!("the capture ended: {res:?}"),
				() = tokio::task::yield_now() => {}
			}
		}
	}

	/// A watched capture follows its grant. Once nobody watches, it returns to its ceiling
	/// and ignores the grant, and the next viewer's grant applies afresh.
	#[tokio::test(start_paused = true)]
	#[expect(
		clippy::await_holding_lock,
		reason = "the guard only keeps other tests out of the process-wide probe log, and this runtime has one thread, so holding it across an await blocks nothing"
	)]
	async fn an_unwatched_capture_rests_at_its_ceiling() {
		use moq_net::bandwidth::Rate;

		let _probe = probe::exclusive();
		let ceiling = Rate::from_mbps(4);
		let estimate = moq_net::bandwidth::Producer::new();
		estimate.set(Some(Rate::from_mbps(1))).unwrap();
		let bandwidth = moq_net::bandwidth::Allocator::new(estimate.consume());

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let track = broadcast
			.create_track("video", catalog.track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let watched = track.clone();
		let mut rendition = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
		rendition.bitrate = Some(ceiling);
		let mut producer = producer(track, &catalog, rendition, bandwidth.clone()).await;

		let (camera, stream) = camera();
		let mut source = Streams::new([stream]);
		let options = Capture {
			backend: encoder::Backend::Named(probe::NAME.into()),
			bitrate: Some(ceiling),
			bandwidth,
			..Capture::default()
		};
		let mut capturing = catalog.clone();
		let state = starting();
		let finish = moq_mux::Stop::default();
		let mut run = std::pin::pin!(capture_loop(
			std::slice::from_mut(&mut producer),
			&mut source,
			&options,
			&mut capturing,
			&state,
			None,
			&finish
		));
		let mut micros = 0;

		let viewer = watched.subscribe(None);
		let followed = settle(run.as_mut(), &camera, &mut micros, |set| !set.is_empty()).await;
		assert!(followed.iter().all(|&bps| bps < ceiling.as_bps()), "{followed:?}");

		drop(viewer);
		let rested = settle(run.as_mut(), &camera, &mut micros, |set| {
			set.contains(&ceiling.as_bps())
		})
		.await;
		assert_eq!(rested, [ceiling.as_bps()]);

		// Unwatched, a grant change retunes nothing, however long it holds and however many
		// frames are written meanwhile.
		estimate.set(Some(Rate::from_kbps(500))).unwrap();
		for _ in 0..3 {
			camera.push_native(surface(), us(micros));
			micros += 33_333;
			tokio::select! {
				res = &mut run => panic!("the capture ended: {res:?}"),
				() = kio::clock::sleep(Duration::from_secs(20)) => {}
			}
		}
		assert_eq!(probe::bitrates(), Vec::<u64>::new());

		let _viewer = watched.subscribe(None);
		let resumed = settle(run.as_mut(), &camera, &mut micros, |set| !set.is_empty()).await;
		assert!(resumed.iter().all(|&bps| bps <= 500_000), "{resumed:?}");
	}

	/// The catalog's video renditions once it lists `count` of them.
	async fn renditions(
		consumer: &moq_net::broadcast::Consumer,
		count: usize,
	) -> std::collections::BTreeMap<String, hang::catalog::VideoConfig> {
		let mut catalog = moq_mux::catalog::Consumer::<()>::new(consumer, moq_mux::catalog::CatalogFormat::Hang)
			.await
			.unwrap();
		loop {
			let snapshot = catalog.next().await.unwrap().expect("a catalog").value;
			if snapshot.video.renditions.len() == count {
				return snapshot.video.renditions.into_iter().collect();
			}
		}
	}

	/// Subscribe to `name` with room to replay what it holds, oldest first.
	async fn watch(consumer: &moq_net::broadcast::Consumer, name: &str) -> moq_net::track::Subscriber {
		consumer
			.track(name)
			.unwrap()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: Some(Duration::from_secs(60)),
						max: Some(Duration::from_secs(60)),
					},
				)
				.with_order(moq_net::track::Order::Ascending)]),
			)
			.await
			.unwrap()
	}

	/// A scaled rendition publishes beside the captured one at its fraction of the pixels, and
	/// encodes only while watched: the captured one keeps its past, the scaled one holds only
	/// what was written while someone watched it.
	#[tokio::test(start_paused = true)]
	async fn a_scaled_rendition_encodes_only_while_watched() {
		local(async {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let mut options = Capture {
				backend: encoder::Backend::Software,
				renditions: vec![Rendition::new("sd", 0.25).unwrap()],
				..Capture::default()
			};
			// Half a frame per second rounds the default two-second GOP down to one frame, so
			// every frame opens a group starting at its pts.
			options.capture.framerate = Some(crate::FrameRate::new(1, 2).unwrap());
			let (camera, stream) = camera();
			let run = tokio::task::spawn_local(publish_from(
				broadcast.clone(),
				catalog,
				options,
				Streams::new([stream]),
			));

			let renditions = renditions(&consumer, 2).await;
			let sd = &renditions["video/sd"];
			assert_eq!((sd.coded_width, sd.coded_height), (Some(160), Some(120)));
			let (captured, full) = renditions.iter().find(|(name, _)| *name != "video/sd").unwrap();
			assert_eq!((full.coded_width, full.coded_height), (Some(320), Some(240)));
			assert!(sd.bitrate < full.bitrate, "{:?} vs {:?}", sd.bitrate, full.bitrate);

			// Unwatched, only the captured rendition encodes.
			let mut track = consumer.track(captured).unwrap();
			camera.push_native(surface(), us(0));
			let first = track.largest().await.expect("the track is live").group;
			camera.push_native(surface(), us(2_000_000));
			while track.largest().await.expect("the track is live").group < first + 2_000_000 {}

			let mut viewer = watch(&consumer, "video/sd").await;
			camera.push_native(surface(), us(4_000_000));
			let watched = viewer.recv_group().await.unwrap().expect("a group").start;
			assert_eq!(watched, first + 4_000_000, "the scaled rendition encoded unwatched");
			drop(viewer);

			// Its viewer gone, it stops again while the captured one goes on.
			camera.push_native(surface(), us(6_000_000));
			while track.largest().await.expect("the track is live").group < first + 6_000_000 {}
			let mut viewer = watch(&consumer, "video/sd").await;
			camera.push_native(surface(), us(8_000_000));
			let mut starts = Vec::new();
			while starts.last() != Some(&(first + 8_000_000)) {
				starts.push(viewer.recv_group().await.unwrap().expect("a group").start);
			}
			// The break marked when its viewer left sits just past the frame before it, and nothing
			// between: the frame at six seconds went only to the captured rendition.
			assert_eq!(starts.first(), Some(&(first + 4_000_000)), "{starts:?}");
			assert!(
				starts
					.iter()
					.all(|start| !(first + 4_000_002..first + 8_000_000).contains(start)),
				"the scaled rendition encoded unwatched: {starts:?}"
			);

			assert!(!run.is_finished(), "the capture ended early: {:?}", run.await);
			run.abort();
		})
		.await
	}

	/// A capture publishing the captured rendition and `video/sd` from a pipelined probe, which
	/// holds each frame back by one, so a frame reaches its track once the next is written.
	/// Every frame opens a group starting at its pts.
	async fn pipelined(
		on_demand: bool,
	) -> (
		moq_net::broadcast::Consumer,
		Synthetic,
		tokio::task::JoinHandle<Result<(), Error>>,
		String,
	) {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut options = Capture {
			backend: encoder::Backend::Named(probe::PIPELINED.into()),
			on_demand,
			renditions: vec![Rendition::new("sd", 0.25).unwrap()],
			..Capture::default()
		};
		options.capture.framerate = Some(crate::FrameRate::new(1, 2).unwrap());
		let (camera, stream) = camera();
		let run = tokio::task::spawn_local(publish_from(broadcast, catalog, options, Streams::new([stream])));
		let captured = renditions(&consumer, 2)
			.await
			.into_keys()
			.find(|name| name != "video/sd")
			.unwrap();
		(consumer, camera, run, captured)
	}

	/// Push a frame at `micros` and wait for the capture `run` to read it.
	async fn push(camera: &Synthetic, run: &tokio::task::JoinHandle<Result<(), Error>>, micros: u64) {
		camera.push_native(surface(), us(micros));
		until(|| {
			assert!(!run.is_finished(), "the capture ended");
			camera.taken()
		})
		.await;
	}

	/// Wait until `track` holds the group a frame at `start` opened.
	async fn reached(track: &mut moq_net::track::Consumer, start: u64) {
		while track.largest().await.expect("the track is live").group < start {}
	}

	/// A rendition whose encoder is slow to open, as a hardware one can be, misses frames
	/// itself rather than holding back the rendition already encoding.
	#[tokio::test(start_paused = true)]
	#[expect(
		clippy::await_holding_lock,
		reason = "the guards only stall the process-wide probe, and this runtime has one thread, so holding them across an await blocks nothing"
	)]
	async fn a_slow_rendition_holds_back_only_itself() {
		let _probe = probe::exclusive();
		local(async {
			let (consumer, camera, run, captured) = pipelined(false).await;
			let mut track = consumer.track(&captured).unwrap();
			push(&camera, &run, 0).await;
			camera.push_native(surface(), us(2_000_000));
			let first = track.largest().await.expect("the track is live").group;

			// The scaled rendition's viewer opens its encoder on the next frame, which stalls.
			let opening = probe::hold_opens();
			let mut viewer = watch(&consumer, "video/sd").await;
			push(&camera, &run, 4_000_000).await;
			// The captured rendition still takes the frame after it, publishing the one before.
			push(&camera, &run, 6_000_000).await;
			reached(&mut track, first + 4_000_000).await;

			// Once open, the scaled rendition encodes the frame it was opening for, then the
			// newest, which publishes it.
			drop(opening);
			let start = viewer.recv_group().await.unwrap().expect("a group").start;
			assert_eq!(start, first + 4_000_000);

			assert!(!run.is_finished(), "the capture ended early: {:?}", run.await);
			run.abort();
		})
		.await
	}

	/// A scaled rendition whose encoder fails to drain when its viewer leaves loses only the
	/// frame the encoder held: the captured rendition keeps encoding, and the next viewer
	/// opens a fresh encoder.
	#[tokio::test(start_paused = true)]
	#[expect(
		clippy::await_holding_lock,
		reason = "the guard only keeps other tests off the process-wide probe, and this runtime has one thread, so holding it across an await blocks nothing"
	)]
	async fn a_failed_drain_costs_only_its_rendition() {
		let _probe = probe::exclusive();
		local(async {
			let (consumer, camera, run, captured) = pipelined(false).await;
			let mut track = consumer.track(&captured).unwrap();
			push(&camera, &run, 0).await;
			camera.push_native(surface(), us(2_000_000));
			let first = track.largest().await.expect("the track is live").group;

			let mut viewer = watch(&consumer, "video/sd").await;
			push(&camera, &run, 4_000_000).await;
			push(&camera, &run, 6_000_000).await;
			let start = viewer.recv_group().await.unwrap().expect("a group").start;
			assert_eq!(start, first + 4_000_000);

			// Its viewer gone, the scaled rendition drains on the next frame, losing the one it holds.
			probe::lose_tail();
			drop(viewer);
			push(&camera, &run, 8_000_000).await;
			push(&camera, &run, 10_000_000).await;
			reached(&mut track, first + 8_000_000).await;
			assert!(
				!run.is_finished(),
				"the failed drain ended the capture: {:?}",
				run.await
			);

			// The drain runs on the codec thread, which nothing above waits for: the rendition
			// takes the newest frame only once it finishes, so wait for it to open its fresh
			// encoder before pushing the frame after, which it would otherwise take instead,
			// leaving the encoder nothing to publish its first frame with. Finishing after this
			// viewer subscribed, it opens on 10 s, then watched, rather than on 12 s.
			let opens = probe::pipelined_opens();
			let mut viewer = watch(&consumer, "video/sd").await;
			push(&camera, &run, 12_000_000).await;
			until(|| {
				assert!(!run.is_finished(), "the capture ended");
				probe::pipelined_opens() > opens
			})
			.await;
			camera.push_native(surface(), us(14_000_000));
			// The live backlog replays the group written before the drain; the first after it
			// must be the fresh encoder's, neither the lost frame nor the unwatched 8 s one.
			let mut before = Vec::new();
			let start = loop {
				let start = viewer.recv_group().await.unwrap().expect("a group").start;
				if start >= first + 6_000_000 {
					break start;
				}
				before.push(start);
			};
			assert!(
				(first + 10_000_000..=first + 12_000_000).contains(&start),
				"group {start} after the backlog {before:?}"
			);

			assert!(!run.is_finished(), "the capture ended early: {:?}", run.await);
			run.abort();
		})
		.await
	}

	/// On demand, a viewer of any rendition opens the camera, and only the renditions someone
	/// watches encode.
	#[tokio::test(start_paused = true)]
	async fn on_demand_opens_the_camera_for_any_rendition() {
		local(async {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let mut options = Capture {
				backend: encoder::Backend::Software,
				on_demand: true,
				renditions: vec![Rendition::new("sd", 0.25).unwrap()],
				..Capture::default()
			};
			options.capture.framerate = Some(crate::FrameRate::new(1, 2).unwrap());
			let (probed, probe) = camera();
			let (camera, stream) = camera();
			let source = Streams::new([probe, stream]);
			let opens = source.opens.clone();
			let run = tokio::task::spawn_local(publish_from(broadcast.clone(), catalog, options, source));

			let renditions = renditions(&consumer, 2).await;
			let captured = renditions.keys().find(|name| *name != "video/sd").unwrap().clone();
			until(|| probed.released()).await;

			let mut viewer = watch(&consumer, "video/sd").await;
			camera.push_native(surface(), us(0));
			let first = viewer.recv_group().await.unwrap().expect("a group").start;
			assert_eq!(
				opens.load(Ordering::SeqCst),
				2,
				"the scaled rendition's viewer opened the camera"
			);

			// The captured rendition encoded nothing while unwatched.
			let mut full = watch(&consumer, &captured).await;
			camera.push_native(surface(), us(2_000_000));
			let joined = full.recv_group().await.unwrap().expect("a group").start;
			assert_eq!(joined, first + 2_000_000);

			drop((viewer, full));
			until(|| camera.released()).await;
			assert!(!run.is_finished(), "the capture ended early: {:?}", run.await);
			run.abort();
		})
		.await
	}

	/// The ladder funds the scaled rendition first: under a tight grant the captured one above
	/// it takes only what is left, and climbs back to its ceiling once the link recovers.
	/// Disabling it needs a probed connection, which `rate`'s and the producer's tests cover.
	#[tokio::test(start_paused = true)]
	#[expect(
		clippy::await_holding_lock,
		reason = "the guard only keeps other tests out of the process-wide probe log, and this runtime has one thread, so holding it across an await blocks nothing"
	)]
	async fn the_scaled_rendition_is_funded_first() {
		use moq_net::bandwidth::Rate;

		let _probe = probe::exclusive();
		let estimate = moq_net::bandwidth::Producer::new();
		estimate.set(Some(Rate::from_mbps(4))).unwrap();
		let bandwidth = moq_net::bandwidth::Allocator::new(estimate.consume());

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let options = Capture {
			backend: encoder::Backend::Named(probe::NAME.into()),
			bandwidth: bandwidth.clone(),
			renditions: vec![Rendition::new("sd", 0.25).unwrap()],
			..Capture::default()
		};
		let framerate = crate::FrameRate::new(30, 1).unwrap();
		let configs = options.encoders(Size::new(320, 240), framerate, None).unwrap();
		let ceilings: Vec<_> = configs.iter().map(encoder::Config::resolved_bitrate).collect();
		let mut producers: Vec<Producer> = Vec::new();
		let mut viewers = Vec::new();
		for (name, config) in ["video/sd", "video"].into_iter().zip(configs) {
			let priority = hang::catalog::PRIORITY.video - i8::try_from(producers.len()).unwrap();
			let track = broadcast.create_track(name, catalog.track_info(priority)).unwrap();
			viewers.push(track.subscribe(None));
			let mut probe = config.clone();
			probe.backend = encoder::Backend::Software;
			let rendition = probe.probe().await.unwrap();
			let lower = producers.last().map(Producer::rung);
			producers.push(Producer::with_track(track, &catalog, config, rendition, bandwidth.clone(), lower).unwrap());
		}
		let ceilings: Vec<_> = ceilings.iter().map(|rate| rate.as_bps()).collect();

		let (camera, stream) = camera();
		let mut source = Streams::new([stream]);
		let mut capturing = catalog.clone();
		let state = starting();
		let finish = moq_mux::Stop::default();
		let mut run = std::pin::pin!(capture_loop(
			&mut producers,
			&mut source,
			&options,
			&mut capturing,
			&state,
			None,
			&finish
		));
		let mut micros = 0;
		let mut accepted = Vec::new();
		let mut until_accepted = async |want: u64| {
			// A minute of frames is far past anything the grant's ramp needs.
			for _ in 0..600 {
				accepted.extend(probe::bitrates());
				if accepted.last() == Some(&want) {
					return std::mem::take(&mut accepted);
				}
				tokio::time::advance(Duration::from_millis(100)).await;
				camera.push_native(surface(), us(micros));
				micros += 100_000;
				// The encoders answer on their own threads, so wait for one to take the frame.
				let mut encodes = 0;
				while encodes == 0 {
					tokio::select! {
						res = &mut run => panic!("the capture ended: {res:?}"),
						() = tokio::task::yield_now() => {}
					}
					encodes += probe::take().iter().filter(|(event, _)| *event == "encode").count();
				}
			}
			panic!("the encoders never settled at {want}: {accepted:?}");
		};

		let tight = 300_000;
		estimate.set(Some(Rate::from_bps(tight))).unwrap();
		// Only the captured rendition retunes: the scaled one keeps its whole ceiling.
		let squeezed = until_accepted(tight - ceilings[0]).await;
		assert_eq!(squeezed, [tight - ceilings[0]]);
		estimate.set(Some(Rate::from_mbps(4))).unwrap();
		let recovered = until_accepted(ceilings[1]).await;
		assert!(recovered.iter().all(|&bps| bps > tight - ceilings[0]), "{recovered:?}");
		drop(viewers);
	}

	/// A backend that cannot cut still captures, leaving every group to its cadence.
	#[tokio::test(start_paused = true)]
	#[expect(
		clippy::await_holding_lock,
		reason = "the guard only keeps other tests out of the process-wide probe log, and this runtime has one thread, so holding it across an await blocks nothing"
	)]
	async fn a_backend_that_cannot_cut_still_captures() {
		let _probe = probe::exclusive();

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let track = broadcast
			.create_track("video", catalog.track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let _subscriber = track.subscribe(None);
		let rendition = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
		let mut producer = producer(track, &catalog, rendition, moq_net::bandwidth::Allocator::unlimited()).await;

		let (camera, stream) = camera();
		let mut source = Streams::new([stream]);
		let options = Capture {
			backend: encoder::Backend::Named(probe::NO_CUT.into()),
			..Capture::default()
		};
		let mut capturing = catalog.clone();
		let state = starting();
		let finish = moq_mux::Stop::default();
		let mut run = std::pin::pin!(capture_loop(
			std::slice::from_mut(&mut producer),
			&mut source,
			&options,
			&mut capturing,
			&state,
			None,
			&finish
		));

		// The probe holds its first frame back, so this one reaches the codec but not the track.
		camera.push_native(surface(), us(0));
		tokio::select! {
			res = &mut run => panic!("the capture ended: {res:?}"),
			() = until(|| probe::take().iter().any(|(event, _)| *event == "encode")) => {}
		}
	}

	/// A camera that ends drains the encoder into the track before dropping it, so the
	/// frame a pipelining backend still holds is published rather than lost.
	#[tokio::test(start_paused = true)]
	#[expect(
		clippy::await_holding_lock,
		reason = "the guard only keeps other tests off the process-wide probe, and this runtime has one thread, so holding it across an await blocks nothing"
	)]
	async fn a_source_end_publishes_the_frames_the_encoder_holds() {
		// A failed drain another test asks for would otherwise land on this test's flush.
		let _probe = probe::exclusive();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let track = broadcast
			.create_track("video", catalog.track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let rendition = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
		let mut producer = producer(track, &catalog, rendition, moq_net::bandwidth::Allocator::unlimited()).await;
		let snapshot = catalog.snapshot();
		let container =
			moq_mux::catalog::hang::Wire::try_from(snapshot.video.renditions.get("video").unwrap()).unwrap();
		let subscriber = broadcast
			.consume()
			.track("video")
			.unwrap()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: Some(Duration::from_secs(600)),
						max: Some(Duration::from_secs(600)),
					},
				)]),
			)
			.await
			.unwrap();
		let mut published = moq_mux::container::Consumer::new(subscriber, container);

		let (camera, stream) = camera();
		let mut source = Streams::new([stream]);
		let opens = source.opens.clone();
		let options = Capture {
			backend: encoder::Backend::Named(probe::PIPELINED.into()),
			..Capture::default()
		};
		let mut capturing = catalog.clone();
		let state = starting();
		let finish = moq_mux::Stop::default();
		let run = capture_loop(
			std::slice::from_mut(&mut producer),
			&mut source,
			&options,
			&mut capturing,
			&state,
			None,
			&finish,
		);

		// Held back by one, the only frame reaches the track through the drain alone.
		camera.push_native(surface(), us(0));
		camera.close();
		// The loop reopening the camera has handled the end.
		tokio::select! {
			res = run => panic!("the capture ended: {res:?}"),
			() = until(|| opens.load(Ordering::SeqCst) == 2) => {}
		}
		let _finished = producer.finish().await.unwrap();
		loop {
			match published.read().await.unwrap() {
				Some(moq_mux::container::Read::Frame { .. }) => break,
				Some(_) => {}
				None => panic!("the encoder's last frame was never published"),
			}
		}
	}
}
