//! Tests for [`Release`](super::Release).
//!
//! Each imports a hardware encoder's capture or a [fixture](super::fixture) with [`Passthrough`]
//! and releases the track it publishes, either replayed whole or republished object by object on
//! a paused clock, and grades the output with the [oracle](super::oracle).

use std::time::Duration;

use crate::container::test_util::Lazy;

use bytes::Bytes;
use kio::clock::Instant;

use super::oracle::{Admitted, Loss, Object};
use super::{Ext, Passthrough, PassthroughTrack, Release, fixture};
use crate::catalog::CatalogFormat;
use crate::container::Frame;

const KYRION: &[u8] = include_bytes!("test_data/kyrion_mpeg2av_ac3.ts");
const KYRION_H264: &[u8] = include_bytes!("test_data/scte35/kyrion_dirtystart.ts");

/// Longer than either capture, so a replay reads every group.
const RECORDING: Duration = Duration::from_secs(30);
/// How long a drain waits for the next object before taking the release to have stalled.
const STALL: Duration = RECORDING.saturating_mul(2);

/// How far off its PCR time a release may write an object.
const TOLERANCE: Duration = Duration::from_millis(1);

/// A capture imported whole, with what keeps its broadcast up.
struct Imported {
	_passthrough: crate::container::ts::passthrough::Finished,
	_catalog: crate::catalog::Producer<Ext>,
	_broadcast: moq_net::broadcast::Producer,
	consumer: moq_net::broadcast::Consumer,
	objects: Vec<Object>,
}

/// A catalog carrying the `mpegts` section a passthrough lists its track in.
fn config() -> crate::catalog::Config<Ext> {
	crate::catalog::Config::default().with_catalog(hang::catalog::Catalog::<Ext>::default())
}

async fn import(data: &[u8]) -> Imported {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = crate::catalog::Producer::new(&mut broadcast, config()).unwrap();
	let consumer = broadcast.consume();
	let mut passthrough = Passthrough::new(broadcast.clone(), catalog.reserve()).unwrap();
	let name = passthrough.track().to_string();
	passthrough.decode(data).unwrap();
	let pcr_pid = passthrough.pacing_pid();
	let passthrough = passthrough.finish().unwrap();

	let mut track = consumer
		.track(&name)
		.unwrap()
		.subscribe(
			moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
				moq_net::track::Start::Live {
					min: None,
					max: Some(RECORDING),
				},
			)]),
		)
		.await
		.unwrap()
		.ordered();
	let mut objects = Vec::new();
	while let Some(mut group) = kio::clock::timeout(Duration::from_secs(1), track.next_group())
		.await
		.unwrap()
		.unwrap()
	{
		while let Some(frame) = group.read_frame().await.unwrap() {
			assert!(!frame.payload.is_empty());
			let transport = frame.timestamp;
			objects.push(Object {
				group: group.start,
				micros: frame.timestamp.as_micros().unwrap() as u64,
				transport,
				pcr_pid,
				payload: frame.payload,
			});
		}
	}
	// The importer appends each group, so nothing lies below its first or between two.
	for run in skips(&objects) {
		assert!(track.is_skipped(run.clone()), "the importer skips {run:?}");
	}
	Imported {
		_passthrough: passthrough,
		_catalog: catalog,
		_broadcast: broadcast,
		consumer,
		objects,
	}
}

/// The group starts the importer skipped: those below its first group's and between each two,
/// which no group holds.
fn skips(objects: &[Object]) -> Vec<std::ops::Range<u64>> {
	let mut starts: Vec<u64> = objects.iter().map(|object| object.group).collect();
	starts.dedup();
	let first = starts.first().map(|first| 0..*first);
	first
		.into_iter()
		.chain(starts.windows(2).map(|pair| pair[0] + 1..pair[1]))
		.collect()
}

/// Republish `objects` on a new broadcast's passthrough track, in the groups they were published in,
/// each once `at` says it is due after the start and not before the one ahead of it, as a relay
/// delivering them would, skipping the starts between them as the importer did.
fn republish(objects: Vec<Object>, at: impl Fn(usize, &Object) -> Duration + Send + 'static) -> Republished {
	let skips = skips(&objects);
	republish_cut(objects, skips, &[], at)
}

/// [`republish`], skipping `skips`, and aborting each group in `cut` once its last object in
/// `objects` is out, as a relay that evicts a group partway does. Each run of `skips` goes out
/// with the first group past it, as a relay forwarding the publisher's skips would: a group the
/// relay never delivers is not skipped, so a reader sees it missing.
fn republish_cut(
	objects: Vec<Object>,
	skips: Vec<std::ops::Range<u64>>,
	cut: &[u64],
	at: impl Fn(usize, &Object) -> Duration + Send + 'static,
) -> Republished {
	let broadcast = moq_net::broadcast::Info::new().produce();
	publish(broadcast, (), objects, skips, cut, at, Ending::Finish)
}

/// How a republished track ends once its objects are out.
enum Ending {
	/// The catalog has already ended and the recorded groups are still in flight.
	Recording,
	/// Finished, its broadcast staying up.
	Finish,
	/// Silent, as a killed publisher whose route lingers until its session times out.
	Silent,
	/// Dropped unfinished, its route withdrawn, as a relay's lost upstream.
	Drop,
}

/// [`republish`] onto the route `options` names at `live` on `origin`, ending as `ending` says.
fn republish_route(
	origin: &moq_net::origin::Producer,
	options: moq_net::origin::RouteOptions,
	objects: Vec<Object>,
	at: impl Fn(usize, &Object) -> Duration + Send + 'static,
	ending: Ending,
) -> Republished {
	let route = origin.route("live", options).unwrap();
	let skips = skips(&objects);
	publish(route.broadcast().clone(), route, objects, skips, &[], at, ending)
}

/// [`republish_cut`] onto `broadcast`, holding `keep` until the track ends as `ending` says.
fn publish(
	mut broadcast: moq_net::broadcast::Producer,
	keep: impl Send + 'static,
	objects: Vec<Object>,
	skips: Vec<std::ops::Range<u64>>,
	cut: &[u64],
	at: impl Fn(usize, &Object) -> Duration + Send + 'static,
	ending: Ending,
) -> Republished {
	let cut = cut.to_vec();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, config()).unwrap();
	let track = broadcast.unique_track(".m2ts", catalog.track_info(hang::catalog::PRIORITY.video));
	let mut passthrough = PassthroughTrack::new(track.name());
	// These recordings can omit the original tables, for example when the only
	// group with PSI is dropped. Give the synthetic publisher an explicit clock.
	passthrough.pcr_pid = objects.first().and_then(|object| object.pcr_pid);
	catalog
		.mutate(|catalog| catalog.ext.mpegts.passthrough = Some(passthrough), None)
		.unwrap();
	// A recording can still have earlier groups in flight after the last
	// group has arrived and proved the track ended.
	let mut objects = objects;
	let requests = track.requests();
	if matches!(ending, Ending::Recording) {
		let last = objects.last().unwrap().group;
		let mut tail = Lazy::creating(&track, &requests);
		for object in objects.drain(objects.partition_point(|object| object.group < last)..) {
			tail.write_frame(object.transport, object.payload).unwrap();
		}
		tail.finish().unwrap();
		for run in &skips {
			requests.skip_groups(run.clone());
		}
		let _ = track.clone().finish().unwrap();
		catalog.finish().unwrap();
	}
	let consumer = broadcast.consume();
	let start = Instant::now();
	let task = tokio::spawn(async move {
		let _keep = (&broadcast, &keep);
		let mut group: Option<(u64, Lazy)> = None;
		let mut skips = skips.into_iter().peekable();
		let mut due = Duration::ZERO;
		for (i, object) in objects.into_iter().enumerate() {
			due = due.max(at(i, &object));
			kio::clock::sleep_until(start.saturating_add(due)).await;
			if group.as_ref().map(|(sequence, _)| *sequence) != Some(object.group) {
				if let Some((sequence, group)) = group.take() {
					end(sequence, group, &cut);
				}
				while let Some(run) = skips.next_if(|run| run.end <= object.group) {
					requests.skip_groups(run);
				}
				// What the relay neither delivered nor skipped below this group it lost.
				let from = track.largest().map_or(0, |largest| largest.group + 1);
				if from < object.group {
					requests.drop_groups(from..object.group).unwrap();
				}
				group = Some((object.group, Lazy::creating(&track, &requests)));
			}
			let group = &mut group.as_mut().unwrap().1;
			group.write_frame(object.transport, object.payload).unwrap();
			// The importer keyed each group by its first frame, which recreates it at the same start.
			assert_eq!(group.start, object.group);
		}
		if let Some((sequence, group)) = group {
			end(sequence, group, &cut);
		}
		match ending {
			Ending::Finish => {
				let _finished = track.finish().unwrap();
				std::future::pending::<()>().await
			}
			// Keep the route after the last delivery.
			Ending::Silent | Ending::Recording => {
				let _track = track;
				std::future::pending::<()>().await
			}
			Ending::Drop => {
				drop(track);
				drop(catalog);
			}
		}
	});
	Republished { consumer, task }
}

/// Finish `group`, or abort it as evicted if it is one of the `cut`.
fn end(sequence: u64, group: Lazy, cut: &[u64]) {
	match cut.contains(&sequence) {
		true => group.abort(),
		false => {
			group.finish().unwrap();
		}
	}
}

struct Republished {
	consumer: moq_net::broadcast::Consumer,
	task: tokio::task::JoinHandle<()>,
}

impl Drop for Republished {
	fn drop(&mut self) {
		self.task.abort();
	}
}

/// Every object `release` writes, and when, until it ends or stalls.
async fn drain(mut release: Release) -> (Vec<(Instant, Frame)>, Release) {
	let mut released = Vec::new();
	while let Ok(next) = kio::clock::timeout(STALL, release.next()).await {
		let Some(frame) = next.expect("release error") else {
			break;
		};
		released.push((Instant::now(), frame));
	}
	(released, release)
}

/// Drain a release of `republished` with a 500 ms delay, in a task of its own so that no other
/// release waking polls it.
fn spawn_release(republished: &Republished) -> tokio::task::JoinHandle<(Vec<(Instant, Frame)>, Release)> {
	let consumer = republished.consumer.clone();
	tokio::spawn(async move {
		let source = crate::source::announced(&consumer).await;
		let release = Release::new(source, CatalogFormat::Hang, Duration::from_millis(500))
			.await
			.unwrap();
		drain(release).await
	})
}

fn bytes<'a>(payloads: impl IntoIterator<Item = &'a Bytes>) -> Vec<u8> {
	payloads
		.into_iter()
		.flat_map(|payload| payload.iter().copied())
		.collect()
}

/// Every byte `released` wrote, in order.
fn payloads(released: &[(Instant, Frame)]) -> Vec<u8> {
	bytes(released.iter().map(|(_, frame)| &frame.payload))
}

/// Assert `released` is the objects of each of `runs` in turn, each run going out on its own
/// PCR pace: every object starting its PCR step after the one before it.
fn assert_paced(released: &[(Instant, Frame)], runs: &[&[Object]]) {
	let mut released = released.iter();
	for (run, objects) in runs.iter().enumerate() {
		let mut previous: Option<(Instant, u64)> = None;
		for (i, object) in objects.iter().enumerate() {
			// An object goes out spread across its PCR interval, a run of packets at a time.
			let (at, frame) = released.next().expect("every object released");
			let mut payload = frame.payload.to_vec();
			while payload.len() < object.payload.len() {
				let (_, rest) = released.next().expect("every run of the object released");
				payload.extend_from_slice(&rest.payload);
			}
			assert!(
				payload == object.payload,
				"run {run} object {i} at {:?}, not the object at {} µs",
				frame.timestamp,
				object.micros
			);
			if let Some((then, micros)) = previous {
				let pause = at.duration_since(then).as_micros() as i64;
				let step = (object.micros - micros) as i64;
				assert!(
					(pause - step).abs() <= 10_000,
					"run {run} object {i} went out {pause} µs after the one before, not its PCR step of {step} µs"
				);
			}
			previous = Some((*at, object.micros));
		}
	}
	assert!(released.next().is_none(), "nothing past the runs");
}

/// What a release wrote, a run at a time, and when.
type Released = Vec<(Instant, Frame)>;

/// `released` less the runs a stitch added to declare its seam, and each of those with the bytes
/// that went out ahead of it. Told by their shape, which no source here shares.
fn unseam(released: &[(Instant, Frame)]) -> (Released, Vec<(usize, Bytes)>) {
	let mut source = Released::new();
	let mut markers = Vec::new();
	let mut sent = 0;
	for (at, frame) in released {
		let packets = frame.payload.as_chunks::<188>().0;
		if packets
			.iter()
			.all(|packet| packet[3] & 0x30 == 0x20 && packet[5] & 0x80 != 0)
		{
			markers.push((sent, frame.payload.clone()));
		} else {
			sent += frame.payload.len();
			source.push((*at, frame.clone()));
		}
	}
	(source, markers)
}

/// Assert `markers` declare one seam between each two of `runs`, where the later one starts: once
/// per PID, each of which went out before, the clock's first, under the counter its next packet
/// continues and with its next PCR. Returns the PIDs each seam marks, in order.
fn assert_seams(markers: &[(usize, Bytes)], runs: &[&[Object]]) -> Vec<Vec<u16>> {
	let runs: Vec<Vec<u8>> = (runs.iter())
		.map(|run| bytes(run.iter().map(|object| &object.payload)))
		.collect();
	assert_eq!(markers.len(), runs.len() - 1, "one run of markers at each seam");
	let mut before = Vec::new();
	let mut marked = Vec::new();
	for (pair, (at, markers)) in runs.windows(2).zip(markers) {
		before.extend_from_slice(&pair[0]);
		assert_eq!(*at, before.len(), "the markers open the replacement");
		let sent = pids(&before);
		let seam: Vec<u16> = (markers.as_chunks::<188>().0.iter())
			.map(|marker| {
				let pid = packet_pid(marker);
				assert!(sent.contains(&pid) && pid != 0x1fff, "{pid:#x} did not go out before");
				let mut next = (pair[1].as_chunks::<188>().0.iter()).filter(|packet| packet_pid(packet) == pid);
				let first = next.clone().next().expect("a marked PID is in the replacement");
				let counter = (first[3] & 0x0f).wrapping_sub(first[3] >> 4 & 1) & 0x0f;
				assert_eq!(marker[3] & 0x0f, counter, "{pid:#x}'s counter");
				let pcr = next.find_map(super::import::pcr);
				assert_eq!(super::import::pcr(marker), pcr, "{pid:#x}'s PCR");
				pid
			})
			.collect();
		assert_eq!(
			seam.iter().collect::<std::collections::BTreeSet<_>>().len(),
			seam.len(),
			"each PID marked once: {seam:x?}"
		);
		let first = &markers.as_chunks::<188>().0[0];
		assert!(super::import::pcr(first).is_some(), "the clock is marked first");
		marked.push(seam);
	}
	marked
}

fn packet_pid(packet: &[u8; 188]) -> u16 {
	u16::from_be_bytes([packet[1] & 0x1f, packet[2]])
}

/// Either catalog names the track: the `mpegts` section rides both.
#[tokio::test(start_paused = true)]
async fn a_capture_is_released_byte_identical_on_its_own_pcr() {
	for (data, format) in [
		(KYRION, CatalogFormat::Hang),
		(KYRION_H264, CatalogFormat::Hang),
		(KYRION, CatalogFormat::Msf),
	] {
		let imported = import(data).await;
		let source = crate::source::announced(&imported.consumer).await;
		let release = Release::new(source, format, RECORDING).await.unwrap().with_replay();
		let (released, release) = drain(release).await;

		let admitted = Admitted::new(data, &imported.objects);
		assert_eq!(admitted.grade(&released, TOLERANCE), Loss::default(), "{format:?}");
		assert_eq!(release.dropped(), 0);
	}
}

/// An external MSFTS publisher uses opaque group IDs and fixed-size objects that can
/// straddle several PCR samples. The packet positions still follow the declared clock.
#[tokio::test(start_paused = true)]
async fn untimed_msfts_uses_pcr_inside_objects() {
	use moq_net::Timestamp;

	const CATALOG: &str = r#"{
		"version": "draft-01",
		"tracks": [{
			"name": "program-1",
			"packaging": "mpeg2ts",
			"isLive": true,
			"role": "video",
			"mimeType": "video/mp2t",
			"mpeg2tsMode": "unmodified-program",
			"mpeg2tsPacketSize": 188,
			"mpeg2tsProgramNumber": 1
		}]
	}"#;
	let broadcast = moq_net::broadcast::Info::new().produce();
	let mut catalog = broadcast
		.create_track(moq_msf::DEFAULT_NAME, hang::Catalog::default_track_info())
		.unwrap();
	catalog
		.write_frame(moq_net::frame::Frame::new(
			Timestamp::from_micros(0).unwrap(),
			CATALOG.as_bytes(),
		))
		.unwrap();
	let track = broadcast
		.create_track("program-1", moq_net::track::Info::default().with_max_age(RECORDING))
		.unwrap();
	let mut mux = fixture::Mux::default();
	for i in 0..12 {
		if i == 3 {
			// A subscriber can join after the PSI. The next PMT identifies the PCRs
			// already present in the opening objects.
			mux.pat(&[(1, 0x20)]).pmt(0x20, 1, 0x100, &[(0x1b, 0x100)], 0);
		}
		mux.packet(0x100, fixture::Flags::pcr((i + 2) * 40 * fixture::MS));
		mux.fill(0x1fff, 7);
	}
	let expected = mux.bytes();
	let source = crate::source::announced(&broadcast.consume()).await;
	let mut release = Release::new(source, CatalogFormat::Msf, RECORDING)
		.await
		.unwrap()
		.with_replay();
	let mut older = Lazy::new(&track);
	let mut newer = Lazy::new(&track);
	let first = Timestamp::unscaled(1 << 61);
	let second = Timestamp::unscaled((1 << 61) + 1);
	let (head, tail) = expected.split_at(188 * 57);
	for object in head[..188 * 38].chunks(188 * 19) {
		older.write_frame(first, Bytes::copy_from_slice(object)).unwrap();
	}
	let publisher = async {
		// Give the ordered reader data in the next group while the first is still open.
		kio::clock::sleep(Duration::from_millis(1)).await;
		for object in tail.chunks(188 * 19) {
			newer.write_frame(second, Bytes::copy_from_slice(object)).unwrap();
		}
		let _newer = newer.finish().unwrap();
		kio::clock::sleep(Duration::from_millis(500)).await;
		older
			.write_frame(first, Bytes::copy_from_slice(&head[188 * 38..]))
			.unwrap();
		let _older = older.finish().unwrap();
		track.finish().unwrap()
	};
	let read = async {
		let mut frames = Vec::new();
		while let Some(frame) = kio::clock::timeout(STALL, release.next()).await.unwrap().unwrap() {
			frames.push((Instant::now(), frame));
		}
		frames
	};
	let (_finished, released) = tokio::join!(publisher, read);
	let actual = payloads(&released);
	assert!(
		actual == expected,
		"released {} of {} packets, first difference at packet {:?}, {} late and {} gaps",
		actual.len() / 188,
		expected.len() / 188,
		actual.chunks(188).zip(expected.chunks(188)).position(|(a, b)| a != b),
		release.dropped(),
		release.stats().gaps,
	);
	assert_eq!(release.dropped(), 0);
	assert!(released.last().unwrap().0.duration_since(released[0].0) >= Duration::from_millis(440));
}

/// One packet per object, with a run after the last PCR.
fn clock_run(start_ms: u64, tail_pid: u16) -> Vec<Object> {
	let mut mux = fixture::Mux::default();
	mux.packet(0x100, fixture::Flags::pcr(start_ms * fixture::MS))
		.packet(0x100, fixture::Flags::pcr((start_ms + 40) * fixture::MS))
		.fill(tail_pid, 1);
	mux.out
		.chunks(188)
		.enumerate()
		.map(|(i, payload)| {
			let micros = (start_ms + 40 * i as u64) * 1000;
			Object {
				group: start_ms * 1000,
				micros,
				transport: moq_net::Timestamp::from_micros(micros).unwrap(),
				pcr_pid: Some(0x100),
				payload: Bytes::copy_from_slice(payload),
			}
		})
		.collect()
}

#[tokio::test(start_paused = true)]
async fn a_live_pcr_stall_releases_the_received_tail() {
	let objects = clock_run(100, 0x1fff);
	let skipped = skips(&objects);
	let published = publish(
		moq_net::broadcast::Info::new().produce(),
		(),
		objects.clone(),
		skipped,
		&[],
		|i, _| Duration::from_millis(40 * i as u64),
		Ending::Silent,
	);
	let source = crate::source::announced(&published.consumer).await;
	let delay = Duration::from_millis(300);
	let mut release = Release::new(source, CatalogFormat::Hang, delay)
		.await
		.unwrap()
		.with_replay();
	let first = release.next().await.unwrap().unwrap();
	assert_eq!(first.payload, objects[0].payload);
	let first_due = Instant::now();
	for (i, object) in objects.iter().enumerate().skip(1) {
		let frame = kio::clock::timeout(Duration::from_millis(41), release.next())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		assert_eq!(frame.payload, object.payload);
		assert_eq!(Instant::now() - first_due, Duration::from_millis(40 * i as u64));
	}
}

#[tokio::test(start_paused = true)]
async fn a_run_after_a_lone_pcr_keeps_its_arrival_budget() {
	let mut objects = clock_run(100, 0x1fff);
	objects.remove(1);
	let interval = Duration::from_millis(20);
	let published = publish(
		moq_net::broadcast::Info::new().produce(),
		(),
		objects.clone(),
		skips(&objects),
		&[],
		move |i, _| interval * i as u32,
		Ending::Silent,
	);
	let source = crate::source::announced(&published.consumer).await;
	let mut release = Release::new(source, CatalogFormat::Hang, Duration::from_millis(10))
		.await
		.unwrap();
	let first = release.next().await.unwrap().unwrap();
	assert_eq!(first.payload, objects[0].payload);
	let due = Instant::now();
	let tail = kio::clock::timeout(STALL, release.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(tail.payload, objects[1].payload);
	assert_eq!(Instant::now() - due, interval);
	assert_eq!(release.dropped(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_stitch_drains_runs_that_are_still_waiting_on_a_pcr() {
	let origin = crate::source::produce_origin();
	let head = clock_run(100, 0x1fff);
	let tail = clock_run(40, 0x180);
	let at = |i, _: &Object| Duration::from_millis(40 * i as u64);
	let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
	let _first = republish_route(&origin, route(), head.clone(), at, Ending::Silent);
	let source = crate::source::resolved(&origin, "live").await;
	let release = Release::new(source, CatalogFormat::Hang, Duration::from_millis(300))
		.await
		.unwrap()
		.with_replay();
	let mut follower = super::Follower::new(release).unwrap().with_stitch(true);
	let restart = async {
		kio::clock::sleep(Duration::from_millis(100)).await;
		republish_route(&origin, route(), tail.clone(), at, Ending::Finish)
	};
	let read = async {
		let mut frames = Vec::new();
		while let Some(frame) = kio::clock::timeout(STALL, follower.next()).await.unwrap().unwrap() {
			frames.push((Instant::now(), frame));
		}
		frames
	};
	let (_second, released) = tokio::join!(restart, read);
	let (released, markers) = unseam(&released);
	assert_paced(&released, &[&head, &tail]);
	assert_seams(&markers, &[&head, &tail]);
	assert_eq!(follower.export().stats().gaps, 0);
}

#[tokio::test(start_paused = true)]
async fn a_withdrawn_stitch_target_does_not_discard_old_runs() {
	let origin = crate::source::produce_origin();
	let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
	let first = origin.route("live", route()).unwrap();
	let head = clock_run(100, 0x1fff);
	let later = clock_run(220, 0x1fff);
	let bytes: Bytes = head
		.iter()
		.chain(&later)
		.flat_map(|object| object.payload.iter().copied())
		.collect();
	// The entire object reaches Release at once. Its later runs still wait for room in jitter.
	let head = vec![Object {
		payload: bytes.clone(),
		..head[0].clone()
	}];
	let skipped = skips(&head);
	let _published = publish(
		first.broadcast().clone(),
		(),
		head,
		skipped,
		&[],
		|_, _| Duration::ZERO,
		Ending::Silent,
	);
	let source = crate::source::resolved(&origin, "live").await;
	let release = Release::new(source, CatalogFormat::Hang, Duration::from_millis(300))
		.await
		.unwrap()
		.with_replay();
	let mut follower = super::Follower::new(release).unwrap().with_stitch(true);
	let withdraw = async {
		kio::clock::sleep(Duration::from_millis(10)).await;
		let second = origin.route("live", route()).unwrap();
		first.withdraw();
		let mut broadcast = second.broadcast().clone();
		let mut catalog = crate::catalog::Producer::new(&mut broadcast, config()).unwrap();
		let track = broadcast.unique_track(".m2ts", catalog.track_info(hang::catalog::PRIORITY.video));
		catalog
			.mutate(
				|snapshot| snapshot.ext.mpegts.passthrough = Some(PassthroughTrack::new(track.name())),
				None,
			)
			.unwrap();
		kio::clock::sleep(Duration::from_millis(10)).await;
		second.withdraw();
		drop(track);
		drop(catalog);
	};
	let read = async {
		let mut packets = Vec::new();
		while let Ok(Some(frame)) = kio::clock::timeout(STALL, follower.next()).await.unwrap() {
			packets.extend_from_slice(&frame.payload);
		}
		packets
	};
	let ((), released) = tokio::join!(withdraw, read);
	assert_eq!(released, bytes);
}

/// A passthrough whose broadcast ends cleanly with only a route that refuses its catalog left
/// covering the path writes every packet, then ends cleanly, stitching or not.
#[tokio::test(start_paused = true)]
async fn a_release_ends_cleanly_under_a_route_that_refuses_its_catalog() {
	for stitch in [false, true] {
		let origin = crate::source::produce_origin();
		let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
		let objects = clock_run(100, 0x1fff);
		let bytes = bytes(objects.iter().map(|object| &object.payload));
		let live = origin.route("live", route()).unwrap();
		let mut broadcast = live.broadcast().clone();
		let mut catalog = crate::catalog::Producer::new(&mut broadcast, config()).unwrap();
		let track = broadcast.unique_track(".m2ts", catalog.track_info(hang::catalog::PRIORITY.video));
		let mut passthrough = PassthroughTrack::new(track.name());
		passthrough.pcr_pid = objects[0].pcr_pid;
		catalog
			.mutate(|catalog| catalog.ext.mpegts.passthrough = Some(passthrough), None)
			.unwrap();
		// The entire object reaches Release at once, whose later runs then wait on its clock.
		let mut group = Lazy::creating(&track, &track.requests());
		group
			.write_frame(moq_net::Timestamp::ZERO, Bytes::from(bytes.clone()))
			.unwrap();
		group.finish().unwrap();
		let source = crate::source::resolved(&origin, "live").await;
		let release = Release::new(source, CatalogFormat::Hang, Duration::from_millis(300))
			.await
			.unwrap()
			.with_replay();
		let mut follower = super::Follower::new(release).unwrap().with_stitch(stitch);
		let first = kio::clock::timeout(STALL, follower.next()).await.unwrap().unwrap();
		let mut packets = first.expect("the first run").payload.to_vec();

		// Nothing serves the parent's tracks, so the origin refuses them.
		let _parent = origin.route("live", route()).unwrap();
		let _finished = track.finish().unwrap();
		catalog.finish().unwrap();
		drop((catalog, broadcast, live));
		assert!(
			packets.len() < bytes.len(),
			"runs were still buffered when the route went"
		);
		while let Some(frame) = kio::clock::timeout(STALL, follower.next()).await.unwrap().unwrap() {
			packets.extend_from_slice(&frame.payload);
		}
		assert_eq!(packets, bytes, "stitch {stitch}");
	}
}

#[tokio::test(start_paused = true)]
async fn opening_packets_keep_their_spacing_across_pcr_wrap() {
	let mut mux = fixture::Mux::default();
	mux.fill(0x1fff, 1)
		.packet(0x100, fixture::Flags::pcr(0))
		.packet(0x100, fixture::Flags::pcr(40 * fixture::MS));
	let mut clock = super::release_clock::Clock::default();
	clock.declare(Some(0x100), None).unwrap();
	for payload in mux.out.chunks(188) {
		let frame = Frame {
			timestamp: moq_net::Timestamp::ZERO,
			payload: Bytes::copy_from_slice(payload),
			decode: None,
			duration: None,
			keyframe: false,
		};
		clock.push(frame, Instant::now(), false, Default::default()).unwrap();
	}
	let before = clock.next(false).unwrap().unwrap().frame.timestamp;
	let after = clock.next(false).unwrap().unwrap().frame.timestamp;
	let spacing = after.checked_sub(before).unwrap().as_micros().unwrap();
	assert_eq!(spacing, 40_000);
}

#[tokio::test(start_paused = true)]
async fn a_departure_before_the_first_pcr_preserves_the_retryable_error() {
	let mut mux = fixture::Mux::default();
	mux.fill(0x1fff, 1);
	let objects = vec![Object {
		group: 0,
		micros: 0,
		transport: moq_net::Timestamp::ZERO,
		pcr_pid: Some(0x100),
		payload: mux.bytes().into(),
	}];
	for ending in [Ending::Silent, Ending::Finish] {
		let clean = matches!(ending, Ending::Finish);
		let published = publish(
			moq_net::broadcast::Info::new().produce(),
			(),
			objects.clone(),
			vec![],
			&[],
			|_, _| Duration::ZERO,
			ending,
		);
		let source = crate::source::announced(&published.consumer).await;
		let mut release = Release::new(source, CatalogFormat::Hang, Duration::ZERO).await.unwrap();
		if !clean {
			assert!(
				kio::clock::timeout(Duration::from_millis(1), release.next())
					.await
					.is_err()
			);
			super::follower::sealed::Followed::depart(
				&mut release,
				moq_net::Error::Stream(moq_net::StreamError::Unroutable).into(),
			)
			.unwrap();
		}
		let Err(err) = kio::clock::timeout(STALL, release.next()).await.unwrap() else {
			panic!("expected the track to end with an error");
		};
		assert_eq!(super::follower::left(&err), !clean, "{err:?}");
		assert_eq!(release.stats().gaps, u64::from(!clean));
	}
}

/// A short capture whose delivered groups carry no PAT and PMT, from a publisher that declared no
/// `pcrPid`, fails with an error naming the override rather than guessing a clock.
#[tokio::test(start_paused = true)]
async fn a_capture_without_a_pmt_or_declared_pcr_pid_fails_naming_the_override() {
	let mut objects = clock_run(100, 0x1fff);
	for object in &mut objects {
		object.pcr_pid = None;
	}
	let republished = republish(objects, |_, _| Duration::ZERO);
	let source = crate::source::announced(&republished.consumer).await;
	let mut release = Release::new(source, CatalogFormat::Hang, Duration::ZERO).await.unwrap();
	let Err(err) = kio::clock::timeout(STALL, release.next()).await.unwrap() else {
		panic!("expected the release to fail without a clock PID");
	};
	let message = err.to_string();
	assert!(
		message.contains("`pcrPid`") && message.contains("--pcr-pid"),
		"{message}"
	);
	assert!(!super::follower::left(&err), "{err:?}");
}

/// A PAT that moves the PMT just before the track ends forgets the PMT's clock PID, but the clock
/// already sampled keeps pacing the tail rather than failing for want of a `pcrPid`.
#[tokio::test(start_paused = true)]
async fn a_pmt_move_just_before_the_end_releases_the_tail_on_the_sampled_clock() {
	let mut mux = fixture::Mux::default();
	fixture::program(&mut mux, 0x100);
	mux.packet(0x100, fixture::Flags::pcr(100 * fixture::MS))
		.packet(0x100, fixture::Flags::pcr(140 * fixture::MS))
		.fill(0x101, 1)
		.pat(&[(1, 0x30)])
		.fill(0x101, 1);
	let objects: Vec<Object> = mux
		.out
		.chunks(188)
		.map(|payload| Object {
			group: 0,
			micros: 0,
			transport: moq_net::Timestamp::ZERO,
			pcr_pid: None,
			payload: Bytes::copy_from_slice(payload),
		})
		.collect();
	let republished = republish(objects, |_, _| Duration::ZERO);
	let source = crate::source::announced(&republished.consumer).await;
	// A delay keeps the run after the last PCR pending until the track ends.
	let release = Release::new(source, CatalogFormat::Hang, Duration::from_millis(500))
		.await
		.unwrap();
	let (released, _) = drain(release).await;
	assert_eq!(bytes(released.iter().map(|(_, frame)| &frame.payload)), mux.bytes());
}

/// Each object goes out across its PCR interval, a UDP datagram's worth at a time, not in one
/// burst: only one whose successor is more than 100 ms on, or the last, is written whole.
#[tokio::test(start_paused = true)]
async fn an_object_is_spread_across_its_pcr_interval() {
	const RUN: usize = 7 * 188;
	let imported = import(KYRION).await;
	let source = crate::source::announced(&imported.consumer).await;
	let release = Release::new(source, CatalogFormat::Hang, RECORDING)
		.await
		.unwrap()
		.with_replay();
	let (released, _) = drain(release).await;

	let admitted = Admitted::new(KYRION, &imported.objects);
	assert_eq!(admitted.grade(&released, TOLERANCE), Loss::default());
	let spread = imported
		.objects
		.windows(2)
		.filter(|pair| pair[0].payload.len() > RUN && pair[1].micros - pair[0].micros <= 100_000)
		.count();
	assert!(spread > 0, "the capture has objects to spread");
	let bursts = released.iter().filter(|(_, run)| run.payload.len() > RUN).count();
	assert!(
		bursts <= imported.objects.len() - spread,
		"{bursts} writes over {RUN} bytes, {spread} of {} objects to spread",
		imported.objects.len()
	);
}

/// An object is spread only across a PCR interval on the source's clock, which the jitter clock's
/// drift may stretch on ours by no more than that drift: a further stretch, or a longer interval,
/// writes it whole.
#[test]
fn an_object_spreads_across_a_pcr_interval_its_drift_stretched() {
	const RUN: usize = 7 * 188;
	let start = Instant::now();
	let frame = Frame {
		timestamp: moq_net::Timestamp::from_micros(0).unwrap(),
		decode: None,
		duration: None,
		payload: Bytes::from(vec![0x47; 3 * RUN]),
		keyframe: true,
	};
	let first = |after: Duration, micros: u64| {
		let next = (
			start.saturating_add(after),
			moq_net::Timestamp::from_micros(micros).unwrap(),
		);
		super::release::Spread::new(frame.clone(), start, Some(next))
			.take(start, true)
			.unwrap()
			.payload
			.len()
	};
	assert_eq!(
		first(Duration::from_micros(100_002), 100_000),
		RUN,
		"stretched by drift"
	);
	assert_eq!(
		first(Duration::from_millis(100), 150_000),
		3 * RUN,
		"past a PCR interval"
	);
	assert_eq!(first(Duration::from_secs(1), 100_000), 3 * RUN, "stretched past drift");
}

/// Under no delay an object goes out whole as it arrives: a jump the importer did not mark
/// does not hold the output until its time.
#[tokio::test(start_paused = true)]
async fn no_delay_writes_an_object_as_it_arrives() {
	let mut objects: Vec<Object> = import(KYRION).await.objects.into_iter().take(2).collect();
	objects[1].micros = objects[0].micros + 10_000_000;
	let republished = republish(objects.clone(), |i, _| Duration::from_millis(40 * i as u64));
	let source = crate::source::announced(&republished.consumer).await;
	let mut release = Release::new(source, CatalogFormat::Hang, Duration::ZERO).await.unwrap();
	let start = Instant::now();
	for object in &objects {
		assert!(rest(&mut release, object.payload.len()).await == object.payload);
	}
	assert!(start.elapsed() < Duration::from_secs(1), "held {:?}", start.elapsed());
}

/// The oracle times each run from the source, not from its stamp: the same runs written in one
/// burst at their object's time fail it, stamped as released or with the object's time.
#[tokio::test(start_paused = true)]
async fn runs_written_in_one_burst_fail_the_grade() {
	let imported = import(KYRION).await;
	let source = crate::source::announced(&imported.consumer).await;
	let release = Release::new(source, CatalogFormat::Hang, RECORDING)
		.await
		.unwrap()
		.with_replay();
	let (released, _) = drain(release).await;
	let admitted = Admitted::new(KYRION, &imported.objects);

	for restamp in [false, true] {
		let mut burst = released.clone();
		let mut opening = burst[0].clone();
		for (at, run) in &mut burst {
			let micros = run.timestamp.as_micros().unwrap() as u64;
			if imported.objects.iter().any(|object| object.micros == micros) {
				opening = (*at, run.clone());
				continue;
			}
			*at = opening.0;
			if restamp {
				run.timestamp = opening.1.timestamp;
			}
		}
		let graded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| admitted.grade(&burst, TOLERANCE)));
		assert!(
			graded.is_err(),
			"a burst stamped {}",
			if restamp { "as its object" } else { "as released" }
		);
	}
}

/// The capture, then the capture again with its PCRs moved by `step` 90 kHz ticks around the
/// 33-bit wrap and its first PCR flagged as a discontinuity when `flagged`.
fn stepped(step: i64, flagged: bool) -> Vec<u8> {
	const WRAP: i64 = 1 << 33;
	let mut second = KYRION.to_vec();
	let mut pcrs = second
		.as_chunks_mut::<188>()
		.0
		.iter_mut()
		.filter(|pkt| pkt[3] & 0x20 != 0 && pkt[4] > 0 && pkt[5] & 0x10 != 0)
		.peekable();
	if flagged {
		pcrs.peek_mut().expect("a PCR")[5] |= 0x80;
	}
	for pkt in pcrs {
		let base = pkt[6..11].iter().fold(0u64, |base, byte| base << 8 | u64::from(*byte)) >> 7;
		let base = ((base as i64 + step).rem_euclid(WRAP) as u64) << 7 | u64::from(pkt[10] & 0x7f);
		pkt[6..11].copy_from_slice(&base.to_be_bytes()[3..]);
	}
	[KYRION, &second].concat()
}

/// Every clock break crosses the release without holding the output, and the timestamps carry on
/// past it, since the importer splices them all. The capture repeated unchanged is an encoder
/// restarting, its clock stepping back by the capture's length. Each break starts a new clock,
/// which [`Release::discontinuity`] counts.
#[tokio::test(start_paused = true)]
async fn a_clock_break_crosses_without_holding_the_output() {
	for (name, step, flagged) in [
		("flagged jump", 20 * 90_000, true),
		("unflagged back", 0, false),
		("flagged back", -90_000, true),
		("unflagged leap", 20 * 90_000, false),
	] {
		let input = stepped(step, flagged);
		let objects = import(&input).await.objects;

		// The bytes keep coming at the source's pace across the break: only the PCR moves.
		let mut arrivals = vec![Duration::from_millis(40)];
		for pair in objects.windows(2) {
			let step = Duration::from_micros(pair[1].micros - pair[0].micros).min(Duration::from_millis(100));
			arrivals.push(*arrivals.last().unwrap() + step);
		}
		let republished = republish(objects.clone(), move |i, _| arrivals[i]);
		let source = crate::source::announced(&republished.consumer).await;
		let delay = Duration::from_millis(500);
		let mut release = Release::new(source, CatalogFormat::Hang, delay).await.unwrap();
		let mut released = Vec::new();
		let mut clocks = Vec::new();
		while let Some(frame) = kio::clock::timeout(STALL, release.next()).await.unwrap().unwrap() {
			released.push((Instant::now(), frame));
			clocks.push(release.discontinuity());
		}
		clocks.dedup();
		assert_eq!(
			clocks.len(),
			2,
			"{name}: one clock on each side of the break: {clocks:?}"
		);
		assert!(clocks[0] < clocks[1], "{name}: {clocks:?}");

		assert!(
			payloads(&released) == bytes(objects.iter().map(|object| &object.payload)),
			"{name}: both sides of the break go out, byte for byte"
		);
		assert!(
			payloads(&released) == input[input.len() - payloads(&released).len()..],
			"{name}: the output is the input"
		);
		assert_eq!(release.dropped(), 0, "{name}");
		let (jump, step) = released
			.windows(2)
			.enumerate()
			.map(|(i, pair)| {
				(
					i,
					pair[1].1.timestamp.as_micros().unwrap() as i128 - pair[0].1.timestamp.as_micros().unwrap() as i128,
				)
			})
			.max_by_key(|(_, step)| *step)
			.unwrap();
		assert!(
			(0..100_000).contains(&step),
			"{name}: the timestamps carry on past the splice: {step}"
		);
		let pauses = released.windows(2).map(|pair| pair[1].0.duration_since(pair[0].0));
		let pause = pauses.max().unwrap();
		assert!(pause <= delay, "{name}: the output paused {pause:?} at {jump}");
	}
}

#[tokio::test(start_paused = true)]
async fn releases_fed_with_different_skew_write_the_same_bytes() {
	let objects = import(KYRION).await.objects;
	let first = objects[0].micros;
	let pcr = move |object: &Object| Duration::from_micros(object.micros - first);
	// Each object is complete once the next one starts, about a PCR interval after its own PCR.
	let steady = republish(objects.clone(), move |_, object| {
		pcr(object) + Duration::from_millis(40)
	});
	let skewed = republish(objects.clone(), move |i, object| {
		pcr(object) + Duration::from_millis(40 + 30 * (i as u64 % 3))
	});

	let (steady_task, skewed_task) = (spawn_release(&steady), spawn_release(&skewed));
	let (steady_out, steady_release) = steady_task.await.unwrap();
	let (skewed_out, skewed_release) = skewed_task.await.unwrap();

	assert_eq!(steady_release.dropped(), 0);
	assert_eq!(skewed_release.dropped(), 0);
	let admitted = Admitted::new(KYRION, &objects);
	assert_eq!(admitted.grade(&steady_out, TOLERANCE), Loss::default());
	assert_eq!(admitted.grade(&skewed_out, TOLERANCE), Loss::default());
	assert!(payloads(&steady_out) == payloads(&skewed_out), "the same bytes go out");
}

#[tokio::test(start_paused = true)]
async fn an_object_past_its_deadline_is_a_gap_in_that_release_only() {
	let objects = import(KYRION).await.objects;
	let first = objects[0].micros;
	let pcr = move |object: &Object| Duration::from_micros(object.micros - first);
	let steady = republish(objects.clone(), move |_, object| {
		pcr(object) + Duration::from_millis(40)
	});
	// The path stalls for 600 ms from 0.5 s in, then delivers what it held at once.
	let stalled = republish(objects.clone(), move |_, object| {
		let at = pcr(object) + Duration::from_millis(40);
		match at >= Duration::from_millis(500) && at < Duration::from_millis(1100) {
			true => Duration::from_millis(1100),
			false => at,
		}
	});

	let (steady_task, stalled_task) = (spawn_release(&steady), spawn_release(&stalled));
	let (steady_out, steady_release) = steady_task.await.unwrap();
	let (stalled_out, stalled_release) = stalled_task.await.unwrap();

	assert_eq!(steady_release.dropped(), 0);
	let admitted = Admitted::new(KYRION, &objects);
	assert_eq!(admitted.grade(&steady_out, TOLERANCE), Loss::default());

	// The stalled release writes the steady one's objects less a run of the late ones, each
	// counted, and the rest on the same clock as before the stall.
	let loss = admitted.grade(&stalled_out, TOLERANCE);
	assert_eq!(loss.first, 0);
	assert!(!loss.missing.is_empty(), "the stall makes objects late");
	assert_eq!(
		loss.missing.len() as u64,
		stalled_release.dropped(),
		"every late object is counted"
	);
	assert_eq!(stalled_release.stats().gaps, 0, "the late objects were delivered");
	assert!(
		loss.missing.windows(2).all(|pair| pair[1] == pair[0] + 1),
		"one run is missing: {:?}",
		loss.missing
	);
	assert!(payloads(&stalled_out) == admitted.expected(&loss));
}

/// The published capture, republished at its PCR pace, less the objects `omit` picks; groups in
/// `cut` end aborted, as the path evicting them partway would.
async fn release_omitting(cut: &[u64], omit: impl Fn(usize, &Object) -> bool) -> (Loss, Release) {
	let objects = import(KYRION).await.objects;
	let first = objects[0].micros;
	let skips = skips(&objects);
	let delivered = objects
		.iter()
		.enumerate()
		.filter(|(i, object)| !omit(*i, object))
		.map(|(_, object)| object.clone())
		.collect();
	let republished = republish_cut(delivered, skips, cut, move |_, object| {
		Duration::from_micros(object.micros - first) + Duration::from_millis(40)
	});
	let (released, release) = spawn_release(&republished).await.unwrap();
	let loss = Admitted::new(KYRION, &objects).grade(&released, TOLERANCE);
	(loss, release)
}

/// A group the path never delivers, as a relay that drops it whole: the rest go out on their
/// PCR time, leaving its time empty, and it is not late.
#[tokio::test(start_paused = true)]
async fn a_group_never_delivered_leaves_its_time_out() {
	let objects = import(KYRION).await.objects;
	let skipped = objects[objects.len() / 2].group;
	let (loss, release) = release_omitting(&[], |_, object| object.group == skipped).await;
	let expected: Vec<usize> = (0..objects.len()).filter(|&i| objects[i].group == skipped).collect();
	assert_eq!(
		loss,
		Loss {
			first: 0,
			missing: expected
		}
	);
	assert_eq!(release.dropped(), 0, "nothing arrived late");
	assert_eq!(release.stats().gaps, 1, "the source skipped once");
	assert!(release.gapped(), "the release clock never heard of the skip");
}

/// A group cut short loses the objects after the cut alone.
#[tokio::test(start_paused = true)]
async fn a_group_cut_short_loses_only_its_tail() {
	let objects = import(KYRION).await.objects;
	let cut = objects[objects.len() / 2].group;
	let members: Vec<usize> = (0..objects.len()).filter(|&i| objects[i].group == cut).collect();
	assert!(members.len() > 2, "a group of several objects");
	let tail = members[members.len() / 2..].to_vec();
	let (loss, release) = release_omitting(&[cut], |i, _| tail.contains(&i)).await;
	assert_eq!(
		loss,
		Loss {
			first: 0,
			missing: tail
		}
	);
	assert_eq!(release.dropped(), 0, "nothing arrived late");
	assert_eq!(release.stats().gaps, 1, "the source skipped once");
}

/// An object is never spread across a loss: with a group's last object lost, the one before it
/// goes out on its own interval, not stretched over the lost one's.
#[tokio::test(start_paused = true)]
async fn an_object_is_not_spread_across_a_loss() {
	const RUN: usize = 7 * 188;
	let objects = import(KYRION).await.objects;
	// A group whose last object a spread would otherwise cross: the one before it is over a run
	// and the next group's first is within 100 ms of it.
	let lost = (2..objects.len())
		.find(|&i| {
			objects[i].group != objects[i - 1].group
				&& objects[i - 1].group == objects[i - 2].group
				&& objects[i - 2].payload.len() > RUN
				&& objects[i].micros - objects[i - 2].micros <= 100_000
		})
		.map(|i| i - 1)
		.expect("a group to cut its last object from");
	let cut = objects[lost].group;
	let (loss, release) = release_omitting(&[cut], |i, _| i == lost).await;
	assert_eq!(
		loss,
		Loss {
			first: 0,
			missing: vec![lost]
		}
	);
	assert_eq!(release.stats().gaps, 1, "the source skipped once");
}

/// What the captures don't carry goes out at its exact position too: null packets, tables, a PID
/// no table lists, adaptation stuffing, a PES split across objects, the clock's wrap, and an MPTS
/// whose programs keep clocks and random access points of their own.
#[tokio::test(start_paused = true)]
async fn fixtures_are_released_at_their_exact_positions() {
	const GOP: u64 = 25;
	let fixtures = [
		(
			"assorted",
			fixture::assorted(fixture::WRAP - 2_000 * fixture::MS, 150, GOP),
		),
		("mpts", fixture::mpts(150, GOP)),
	];
	for (name, data) in fixtures {
		let mut objects = import(&data).await.objects;
		let mut groups: Vec<u64> = objects.iter().map(|object| object.group).collect();
		groups.dedup();
		let groups = groups.len();
		assert!(
			groups >= 5,
			"{name}: {groups} groups, one per random access point of program 1"
		);
		if name == "assorted" {
			// The first access point follows a PCR that acquisition did not publish. A receiver
			// gets the next two PCRs, 40 ms apart, and extrapolates the opening run from those.
			let [opening, first, second, ..] = &mut objects[..] else {
				panic!("expected an opening run and two PCRs");
			};
			assert_eq!(first.payload[5] & 0x10, 0x10);
			assert_eq!(second.payload[5] & 0x10, 0x10);
			opening.micros = first.micros - 40_000 * opening.payload.len() as u64 / first.payload.len() as u64;
		}
		let admitted = Admitted::new(&data, &objects);
		assert!(
			admitted.prefix() < data.len() / 150 * GOP as usize,
			"{name}: acquisition withholds {} bytes, more than a group",
			admitted.prefix()
		);

		let first = objects[0].micros;
		let skewed = republish(objects.clone(), move |i, object| {
			Duration::from_micros(object.micros - first) + Duration::from_millis(40 + 30 * (i as u64 % 3))
		});
		let (released, release) = spawn_release(&skewed).await.unwrap();
		assert_eq!(admitted.grade(&released, TOLERANCE), Loss::default(), "{name}");
		assert_eq!(release.dropped(), 0, "{name}");

		let pids = pids(&payloads(&released));
		for pid in [0x0000, 0x1fff] {
			assert!(pids.contains(&pid), "{name}: the output carries PID {pid:#x}");
		}
		if name == "assorted" {
			assert!(
				pids.contains(&0x0011) && pids.contains(&0x1abc),
				"{name}: the SDT and the unlisted PID"
			);
			let last = released.last().unwrap().1.timestamp.as_micros().unwrap() as u64;
			assert!(last > fixture::WRAP / 27, "{name}: the release crosses the wrap");
		}
	}
}

/// Every PID `data`'s packets carry.
fn pids(data: &[u8]) -> std::collections::BTreeSet<u16> {
	data.as_chunks::<188>()
		.0
		.iter()
		.map(|pkt| u16::from_be_bytes([pkt[1] & 0x1f, pkt[2]]))
		.collect()
}

/// The next `len` bytes `release` writes, run by run.
async fn rest(release: &mut Release, len: usize) -> Vec<u8> {
	let mut out = Vec::with_capacity(len);
	while out.len() < len {
		let run = kio::clock::timeout(STALL, release.next())
			.await
			.expect("every arrived object is released")
			.unwrap()
			.unwrap();
		out.extend_from_slice(&run.payload);
	}
	out
}

/// Objects received while a sink stalls stay in the source and retain their arrival bound: under
/// no delay they go out once it reads again, and under a delay, every one due meanwhile is shed
/// rather than written late.
#[tokio::test(start_paused = true)]
async fn a_backlog_stays_in_the_source_until_due() {
	let mut objects = import(KYRION).await.objects;
	// Keep the capture in one retained group: joining newer groups is a separate
	// live-edge policy, while this regression bounds an unread group itself.
	let first = objects[0].group;
	for object in &mut objects {
		object.group = first;
	}
	let origin = objects[0].micros;
	for delay in [Duration::ZERO, Duration::from_millis(100)] {
		let republished = republish(objects.clone(), move |_, object| {
			Duration::from_micros(object.micros - origin)
		});
		let source = crate::source::announced(&republished.consumer).await;
		let mut release = Release::new(source, CatalogFormat::Hang, delay).await.unwrap();
		let opened = release.next().await.unwrap().unwrap();
		let first = objects
			.iter()
			.position(|object| object.payload.starts_with(&opened.payload))
			.unwrap();
		let remainder = rest(&mut release, objects[first].payload.len() - opened.payload.len()).await;
		assert!(
			[&opened.payload[..], &remainder].concat() == objects[first].payload,
			"{delay:?}: the first object"
		);
		let acquired = release.buffered();

		// The publisher keeps its capture pace while the sink stops polling. Sleeping
		// on the paused clock lets each publication wake at its own scheduled instant.
		kio::clock::sleep(RECORDING).await;
		if !delay.is_zero() {
			let next = kio::clock::timeout(STALL, release.next()).await.unwrap().unwrap();
			assert!(next.is_none(), "{delay:?}: everything came due during the stall");
			assert!(release.dropped() > 0, "{delay:?}: the backlog is shed");
			assert_eq!(release.buffered(), 0);
			continue;
		}
		for (index, object) in objects.iter().enumerate().skip(first + 1) {
			let output = rest(&mut release, object.payload.len()).await;
			assert!(output == object.payload, "{delay:?}: object {index}");
			assert!(
				release.buffered() <= acquired.max(1),
				"{delay:?}: {} objects buffered after acquiring with {acquired}",
				release.buffered()
			);
		}
		assert_eq!(release.buffered(), 0);
		assert_eq!(
			release.dropped(),
			0,
			"the sink's stall does not make arrived objects late"
		);
	}
}

/// The identity that takes the path once the first stops, and when.
struct Restart {
	identity: moq_net::Identity,
	/// How long after the first's last object it starts.
	after: Duration,
	/// How far behind the first's last object its clock starts, or `None` to carry on from the
	/// source's own.
	back: Option<Duration>,
	/// The clip's group it opens on.
	from: usize,
}

impl Restart {
	/// `identity` a second after the first stops, on the source's clock.
	fn new(identity: moq_net::Identity) -> Self {
		Self {
			identity,
			after: Duration::from_secs(1),
			back: None,
			from: 3,
		}
	}
}

/// A clip into its second group published as identity `first`, ending as `ending` says, then
/// from a later group on as `second` says, released through a [`Follower`](super::Follower)
/// with `stitch`. Returns what it released, how it ended, and the objects each identity
/// published.
async fn follow(
	first: moq_net::Identity,
	ending: Ending,
	second: Restart,
	stitch: bool,
) -> (
	Vec<(Instant, Frame)>,
	Option<crate::Result<()>>,
	Vec<Object>,
	Vec<Object>,
) {
	// Six groups of a second each, from 10 s on the clock.
	let objects = import(&fixture::assorted(10_000 * fixture::MS, 150, 25)).await.objects;
	let mut groups: Vec<u64> = objects.iter().map(|object| object.group).collect();
	groups.dedup();
	assert!(groups.len() >= 5, "{} groups", groups.len());
	// The first identity stops partway into its second group.
	let before = objects.iter().position(|object| object.group == groups[1]).unwrap() + 2;
	let from = objects
		.iter()
		.position(|object| object.group == groups[second.from])
		.unwrap();
	let (head, mut tail) = (objects[..before].to_vec(), objects[from..].to_vec());
	if let Some(back) = second.back {
		let rewind = tail[0].micros - head.last().unwrap().micros + back.as_micros() as u64;
		for object in &mut tail {
			object.micros -= rewind;
			// The track counts microseconds, so its keys and transport times rewind with it.
			object.group -= rewind;
			object.transport = object
				.transport
				.checked_sub(moq_net::Timestamp::from_micros(rewind).unwrap())
				.unwrap();
		}
	}

	let origin = crate::source::produce_origin();
	let pcr = |base: u64| move |_: usize, object: &Object| Duration::from_micros(object.micros - base);
	let paced = pcr(head[0].micros);
	let _first = republish_route(
		&origin,
		moq_net::origin::RouteOptions::default().with_identity(first, 0),
		head.clone(),
		move |i, object| paced(i, object) + Duration::from_millis(40),
		ending,
	);
	let source = crate::source::resolved(&origin, "live").await;
	let release = Release::new(source, CatalogFormat::Hang, Duration::from_millis(500))
		.await
		.unwrap();
	let mut follower = super::Follower::new(release)
		.unwrap()
		.with_stitch(stitch)
		.with_follow(Duration::from_secs(5));
	let drain = tokio::spawn(async move {
		let mut released = Vec::new();
		loop {
			match kio::clock::timeout(STALL, follower.next()).await {
				Ok(Ok(Some(frame))) => released.push((Instant::now(), frame)),
				Ok(Ok(None)) => return (released, Some(Ok(()))),
				Ok(Err(err)) => return (released, Some(Err(err))),
				Err(_) => return (released, None),
			}
		}
	});

	// The second identity starts after the first's last object, at its own PCR pace.
	let down = Duration::from_micros(head.last().unwrap().micros - head[0].micros) + second.after;
	kio::clock::sleep(down).await;
	let paced = pcr(tail[0].micros);
	let _second = republish_route(
		&origin,
		moq_net::origin::RouteOptions::default().with_identity(second.identity, 0),
		tail.clone(),
		move |i, object| paced(i, object) + Duration::from_millis(40),
		Ending::Finish,
	);
	let (released, end) = drain.await.unwrap();
	(released, end, head, tail)
}

/// An import killed under the release leaves its route lingering, silent, while its restart, a
/// new identity, takes the path: stitching, the release switches to it at once and writes its
/// packets from its first group, after everything the first identity delivered, none of it late.
#[tokio::test(start_paused = true)]
async fn a_stitched_release_carries_on_into_a_restarted_import() {
	let (first, second) = (moq_net::Identity::random(), moq_net::Identity::random());
	let (released, end, head, tail) = follow(first, Ending::Silent, Restart::new(second), true).await;
	let (released, markers) = unseam(&released);
	assert_paced(&released, &[&head, &tail]);
	assert_seams(&markers, &[&head, &tail]);
	let pauses = released.windows(2).map(|pair| pair[1].0.duration_since(pair[0].0));
	assert!(
		pauses.max().unwrap() < Duration::from_secs(2),
		"the output resumes within the downtime and the delay"
	);
	assert!(
		matches!(end, Some(Ok(()))),
		"the second identity's finish ends it: {end:?}"
	);
}

/// A replacement's clock may start behind the first's, as a restarted encoder's does: arriving
/// while the first's last objects still wait out the delay, a step back by less than the delay
/// carries no marker of its own, yet the replacement goes out whole on a clock of its own after
/// them, on its own pace and none of it late.
#[tokio::test(start_paused = true)]
async fn a_stitched_release_carries_on_into_a_rewound_clock() {
	let (first, second) = (moq_net::Identity::random(), moq_net::Identity::random());
	// It starts at once, while the first's last objects still wait out the delay.
	let second = Restart {
		identity: second,
		after: Duration::from_millis(40),
		back: Some(Duration::from_millis(300)),
		from: 3,
	};
	let (released, end, head, tail) = follow(first, Ending::Silent, second, true).await;
	let (released, markers) = unseam(&released);
	assert_paced(&released, &[&head, &tail]);
	assert_seams(&markers, &[&head, &tail]);
	assert!(matches!(end, Some(Ok(()))), "{end:?}");
}

/// Without stitching the release stays on the silent identity, so the restart is never written.
#[tokio::test(start_paused = true)]
async fn an_unstitched_release_stays_on_the_identity_it_started_on() {
	let (first, second) = (moq_net::Identity::random(), moq_net::Identity::random());
	let (released, end, head, _) = follow(first, Ending::Silent, Restart::new(second), false).await;
	assert!(payloads(&released) == bytes(head.iter().map(|object| &object.payload)));
	assert!(end.is_none(), "still waiting on the first identity: {end:?}");
}

/// The same identity returning on a new route after its first went resumes on the same clock:
/// what it missed is a gap, and both runs go out, stitching or not. What the release buffered
/// when the route went still goes out on its pace, not in a burst once the identity returns.
#[tokio::test(start_paused = true)]
async fn the_same_identity_returning_resumes_the_release() {
	let identity = moq_net::Identity::random();
	let gone = Ending::Drop;
	let (released, end, head, tail) = follow(identity.clone(), gone, Restart::new(identity), false).await;
	assert_paced(&released, &[&head, &tail]);
	assert!(matches!(end, Some(Ok(()))), "the return's finish ends it: {end:?}");
}

/// The same identity returning, while what it last delivered still waits out the delay, with the
/// group it was reading published again from its start: the release carries on within that group
/// right after the objects it already took from it, writing none of them again and losing none
/// after them.
#[tokio::test(start_paused = true)]
async fn the_same_identity_returning_carries_on_within_the_group_it_was_reading() {
	let identity = moq_net::Identity::random();
	let gone = Ending::Drop;
	let again = Restart {
		identity: identity.clone(),
		after: Duration::from_millis(300),
		back: None,
		from: 1,
	};
	let (released, end, head, tail) = follow(identity, gone, again, false).await;
	let reading = head.last().unwrap().group;
	let taken = head.iter().filter(|object| object.group == reading).count();
	assert!(tail[..taken].iter().all(|object| object.group == reading));
	assert_paced(&released, &[&head, &tail[taken..]]);
	assert!(matches!(end, Some(Ok(()))), "{end:?}");
}

/// Each of `legs` published in turn at its own PCR pace by an identity of its own, 40 ms after the
/// last object of the one before, stitched into one release. Returns what it released, each run
/// with the bytes billed once it was out.
async fn stitch(legs: &[&[Object]], delay: Duration) -> Vec<(Instant, Frame, u64)> {
	let origin = crate::source::produce_origin();
	let publish = |objects: &[Object], ending| {
		let base = objects[0].micros;
		republish_route(
			&origin,
			moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0),
			objects.to_vec(),
			move |_, object| Duration::from_micros(object.micros - base),
			ending,
		)
	};
	let mut published = vec![publish(legs[0], Ending::Silent)];
	let registry = moq_net::stats::Registry::new(moq_net::stats::Config::new());
	let session = registry
		.tier(moq_net::stats::Tier::default())
		.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("viewer")));
	let consumer = origin.consume().with_stats(session);
	let broadcast = consumer.request("live", None).await.unwrap();
	let release = Release::new(crate::Source::new(consumer, broadcast), CatalogFormat::Hang, delay)
		.await
		.unwrap();
	let mut follower = super::Follower::new(release)
		.unwrap()
		.with_stitch(true)
		.with_follow(Duration::from_secs(5));
	let drain = tokio::spawn(async move {
		let mut released = Vec::new();
		while let Some(frame) = kio::clock::timeout(STALL, follower.next()).await.unwrap().unwrap() {
			let billed = (registry.snapshot().traffic().into_iter())
				.filter(|(_, role, _)| *role == moq_net::stats::Role::Publisher)
				.map(|(_, _, traffic)| traffic.bytes)
				.sum();
			released.push((Instant::now(), frame, billed));
		}
		released
	});
	for (i, pair) in legs.windows(2).enumerate() {
		let span = pair[0].last().unwrap().micros - pair[0][0].micros;
		kio::clock::sleep(Duration::from_micros(span) + Duration::from_millis(40)).await;
		let ending = match i + 2 == legs.len() {
			true => Ending::Finish,
			false => Ending::Silent,
		};
		published.push(publish(pair[1], ending));
	}
	drain.await.unwrap()
}

/// What `moq-mux`'s TS meter counts over `data`, a multiplex clocked on PID 0x1ff.
fn meter(data: &[u8]) -> super::stats::Snapshot {
	let mut continuity = super::health::Multiplex::default();
	let mut health = super::health::Health::default();
	health.pcr_pid(Some(0x1ff));
	let arrival = Instant::now();
	for (count, packet) in data.as_chunks::<188>().0.iter().enumerate() {
		let continuation = continuity.packet(packet);
		let count = count as u64;
		health.packet(packet, continuation, super::health::At { count, arrival });
	}
	let mut errors = continuity.errors().clone();
	errors.max(health.errors());
	let mut stats = super::stats::Snapshot::default();
	errors.report(&mut stats);
	stats
}

/// The step that ends the identity a semantic import of `data` publishes, if any.
fn semantic(data: &[u8]) -> Option<super::Step> {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut import = super::Import::new(broadcast, catalog.reserve());
	for chunk in data.chunks(7 * 188) {
		if let Some(restart) = import.decode_or_restart(chunk, None).unwrap() {
			return Some(restart.step);
		}
	}
	import.settle().unwrap().map(|restart| restart.step)
}

/// [`fixture::assorted`] from `start` ms imported, from its second group on, with its PCRs on
/// adaptation-only packets under one counter when `bare`.
async fn clip(start: u64, bare: bool) -> Vec<Object> {
	let mut data = fixture::assorted(start * fixture::MS, 150, 25);
	for packet in data.as_chunks_mut::<188>().0 {
		if bare && packet_pid(packet) == 0x1ff {
			packet[3] = 0x25;
			packet[4] = 183;
			packet[12..].fill(0xff);
		}
	}
	let objects = import(&data).await.objects;
	let second = objects.iter().position(|object| object.group != objects[0].group);
	objects[second.unwrap()..].to_vec()
}

/// `objects` into their second group, as an identity that stops there publishes.
fn cut(mut objects: Vec<Object>) -> Vec<Object> {
	let second = objects.iter().position(|object| object.group != objects[0].group);
	objects.truncate(second.unwrap() + 2);
	objects
}

/// A stitch declares its seam ahead of the replacement's first packet, whichever way the clock
/// steps, on every PID crossing it that the delay buffers: all of them when it reaches the tables a
/// second on, and otherwise the rest, the tables showing the one break left. The markers are not
/// billed. The output imports again as one spliced timeline, or semantically as a declared rewind
/// back and a continuation forward.
#[tokio::test(start_paused = true)]
async fn a_stitch_declares_its_seam_on_every_buffered_pid() {
	let head = cut(clip(10_000, false).await);
	let last = head.last().unwrap().micros;
	let offset = clip(0, false).await[0].micros;
	const TABLES: [u16; 3] = [0, 0x11, 0x20];
	const MEDIA: [u16; 4] = [0x1ff, 0x100, 0x101, 0x1abc];
	for (step, bare, delay) in [
		(-500, false, 1_500),
		(-500, true, 500),
		(1_000, true, 1_500),
		(1_000, false, 500),
	] {
		let case = format!("{step} ms, bare {bare}, delay {delay} ms");
		let start = (last - offset) as i64 / 1_000 + step;
		let tail = clip(start as u64, bare).await;
		let released = stitch(&[&head, &tail], Duration::from_millis(delay)).await;
		let tail_len: usize = tail.iter().map(|object| object.payload.len()).sum();
		let frames: Vec<_> = (released.iter()).map(|(at, frame, _)| (*at, frame.clone())).collect();
		let (source, markers) = unseam(&frames);
		assert_paced(&source, &[&head, &tail]);
		let mut marked = assert_seams(&markers, &[&head, &tail]).remove(0);
		assert_eq!(marked[0], 0x1ff, "{case}");
		marked.sort();
		let mut expected = MEDIA.to_vec();
		if delay > 1_000 {
			expected.extend(TABLES);
		}
		expected.sort();
		assert_eq!(marked, expected, "{case}");

		let seam = (frames.iter())
			.position(|(_, frame)| frame.payload == markers[0].1)
			.unwrap();
		assert_eq!(
			released[seam].2,
			released[seam - 1].2,
			"{case}: the markers go unbilled"
		);
		assert_eq!(
			released.last().unwrap().2 - released[seam].2,
			tail_len as u64,
			"{case}: the replacement is billed alone"
		);

		let sent = payloads(&frames);
		let stats = meter(&sent);
		assert_eq!(stats.pcr_discontinuity_indicator_error, 0, "{case}");
		let unmarked = (stats.streams.iter())
			.filter(|(_, stream)| stream.continuity_count_error > 0)
			.all(|(pid, _)| !marked.contains(pid));
		assert!(unmarked, "{case}: a marked PID broke its count");
		if delay > 1_000 {
			assert_eq!(stats.continuity_count_error, 0, "{case}");
		}

		let again = import(&sent).await.objects;
		for pair in again.windows(2) {
			let by = pair[1].micros.checked_sub(pair[0].micros);
			assert!(
				by.is_some_and(|by| by < 200_000),
				"{case}: imported again, steps {by:?} µs"
			);
		}
		let stepped = semantic(&sent);
		assert!(
			match stepped {
				None => step > 0,
				Some(super::Step::Rewind { flagged, .. }) => step < 0 && flagged,
				Some(_) => false,
			},
			"{case}: imported semantically, {stepped:?}"
		);
	}
}

/// Stitches one after another each declare their own seam, though the delay buffers past one of
/// them into the next.
#[tokio::test(start_paused = true)]
async fn consecutive_stitches_each_declare_their_seam() {
	let first = cut(clip(10_000, false).await);
	let second = cut(clip(5_000, true).await);
	let third = clip(20_000, false).await;
	let legs: [&[Object]; 3] = [&first, &second, &third];
	let released = stitch(&legs, Duration::from_millis(1_500)).await;
	let released: Vec<_> = (released.into_iter()).map(|(at, frame, _)| (at, frame)).collect();
	let (source, markers) = unseam(&released);
	assert_paced(&source, &legs);
	for seam in assert_seams(&markers, &legs) {
		assert_eq!(seam[0], 0x1ff);
		assert_eq!(seam.len(), 7, "{seam:x?}");
	}
	let stats = meter(&payloads(&released));
	assert_eq!(stats.continuity_count_error, 0);
	assert_eq!(stats.pcr_discontinuity_indicator_error, 0);
}

/// Under no delay a stitch has on hand the replacement's objects through the one with its first
/// PCR, here the second, so marks the PIDs in those, the clock's first though it opens on media,
/// and adds nothing for those that return later.
#[tokio::test(start_paused = true)]
async fn a_stitch_without_delay_marks_only_what_its_first_pcr_waited_on() {
	let head = cut(clip(10_000, false).await);
	let tail = clip(20_000, false).await;
	let released = stitch(&[&head, &tail], Duration::ZERO).await;
	let released: Vec<_> = (released.into_iter()).map(|(at, frame, _)| (at, frame)).collect();
	let (source, markers) = unseam(&released);
	let sent = bytes(head.iter().chain(&tail).map(|object| &object.payload));
	assert!(payloads(&source) == sent, "the source's packets are untouched");
	let marked = assert_seams(&markers, &[&head, &tail]).remove(0);
	assert_eq!(marked[0], 0x1ff);
	assert!(
		!pids(&tail[0].payload).contains(&0x1ff),
		"the replacement opens ahead of its clock"
	);
	let mut buffered = pids(&bytes(tail[..2].iter().map(|object| &object.payload)));
	buffered.remove(&0x1fff);
	assert!(!buffered.contains(&0), "the tables return later");
	assert_eq!(marked.into_iter().collect::<std::collections::BTreeSet<_>>(), buffered);
}

/// Each program of a multiplex keeps a clock of its own, whose marker carries its own first PCR.
#[tokio::test(start_paused = true)]
async fn a_stitch_declares_every_programs_clock() {
	let objects = import(&fixture::mpts(150, 25)).await.objects;
	let head = cut(objects.clone());
	let second = objects
		.iter()
		.position(|object| object.group != objects[0].group)
		.unwrap();
	let tail = &objects[second..];
	let released = stitch(&[&head, tail], Duration::from_millis(500)).await;
	let released: Vec<_> = (released.into_iter()).map(|(at, frame, _)| (at, frame)).collect();
	let (source, markers) = unseam(&released);
	assert_paced(&source, &[&head, tail]);
	let marked = assert_seams(&markers, &[&head, tail]).remove(0);
	assert_eq!(marked[0], 0x100);
	assert!(marked.contains(&0x200), "{marked:x?}");
	let clocks = (markers[0].1.as_chunks::<188>().0.iter()).filter(|marker| super::import::pcr(marker).is_some());
	assert_eq!(clocks.map(packet_pid).collect::<Vec<_>>(), [0x100, 0x200]);
}

/// `intervals` 40 ms PCR intervals of a multiplex at a constant 940 kb/s: 25 packets each, the
/// PCR first, the tables and a video random access point every `gop`.
fn constant_rate(intervals: u64, gop: u64) -> Vec<u8> {
	let mut mux = fixture::Mux::default();
	for i in 0..intervals {
		mux.packet(0x1ff, fixture::Flags::pcr(1_000 * fixture::MS + i * 40 * fixture::MS));
		let mut fill = 24;
		if i % gop == 0 {
			fixture::program(&mut mux, 0x1ff);
			mux.packet(0x100, fixture::ACCESS);
			fill -= 3;
		}
		mux.fill(0x100, fill);
	}
	mux.bytes()
}

/// The RTP datagrams by sequence number a release of `imported` sends at 940 kb/s.
async fn rtp(imported: &Imported) -> std::collections::BTreeMap<u16, Bytes> {
	let source = crate::source::announced(&imported.consumer).await;
	let release = Release::new(source, CatalogFormat::Hang, RECORDING)
		.await
		.unwrap()
		.with_replay();
	let (released, release) = drain(release).await;
	let pid = release.pcr_pid().unwrap();
	// The wall clock 22,000 PCR wraps since 1970, as the source's clock would read in 2028.
	let wall = kio::clock::Wall::UNIX_EPOCH + Duration::from_nanos(22_000 * fixture::WRAP / 27 * 1_000);
	let mut packetizer = super::rtp::Packetizer::new(940_000, 7).unwrap();
	let mut sent = std::collections::BTreeMap::new();
	for (at, frame) in &released {
		packetizer.push(&frame.payload, pid, *at, wall).unwrap();
		while let Some(datagram) = packetizer.pop() {
			let sequence = u16::from_be_bytes([datagram.payload[2], datagram.payload[3]]);
			sent.insert(sequence, datagram.payload);
		}
	}
	sent
}

/// Two importers of one constant-rate multiplex, the second started 13 PCR intervals later,
/// group it apart, and releases of each send an SMPTE ST 2022-7 receiver the same RTP datagram
/// under every sequence number both send.
#[tokio::test(start_paused = true)]
async fn releases_of_independent_imports_send_the_same_rtp() {
	let data = constant_rate(400, 10);
	let a = rtp(&import(&data).await).await;
	let late = import(&data[13 * 25 * 188..]).await;
	assert_ne!(late.objects[0].payload, import(&data).await.objects[0].payload);
	let b = rtp(&late).await;
	assert!(b.len() > 1_000, "{} datagrams", b.len());
	for (sequence, payload) in &b {
		assert_eq!(Some(payload), a.get(sequence), "sequence {sequence}");
	}
	let (first, last) = (b.keys().next().unwrap(), b.keys().last().unwrap());
	assert!(a.range(first..=last).all(|(sequence, _)| b.contains_key(sequence)));
}

/// A PMT that moves the clock to another PID names it for the runs read after it, not for the
/// runs queued before it that the release returns later, so a packetizer judges each run's PCRs
/// on the PID they ride.
#[tokio::test(start_paused = true)]
async fn each_run_names_the_pcr_pid_it_was_read_under() {
	let mut mux = fixture::Mux::default();
	for i in 0..200u64 {
		let clock = if i < 100 { 0x1ff } else { 0x100 };
		if i % 10 == 0 {
			let streams: &[(u8, u16, &[u8])] = &[(0x1b, 0x100, &[]), (0x0f, 0x101, &[])];
			mux.pat(&[(1, 0x20)])
				.pmt_at(u8::from(i >= 100), 0x20, 1, clock, streams, 0);
			mux.packet(0x100, fixture::ACCESS);
		}
		mux.packet(clock, fixture::Flags::pcr(1_000 * fixture::MS + i * 40 * fixture::MS));
		mux.fill(0x100, 20);
	}
	let imported = import(&mux.bytes()).await;
	let source = crate::source::announced(&imported.consumer).await;
	let mut release = Release::new(source, CatalogFormat::Hang, RECORDING)
		.await
		.unwrap()
		.with_replay();
	let mut clocks = Vec::new();
	while let Ok(next) = kio::clock::timeout(STALL, release.next()).await {
		let Some(run) = next.unwrap() else {
			break;
		};
		for packet in run.payload.as_chunks::<188>().0 {
			if super::import::pcr(packet).is_some() {
				let pid = u16::from_be_bytes([packet[1] & 0x1f, packet[2]]);
				assert_eq!(release.pcr_pid(), Some(pid), "a run's PCR on {pid:#x}");
				clocks.push(pid);
			}
		}
	}
	assert!(clocks.len() > 150, "{} PCRs", clocks.len());
	assert!(clocks.contains(&0x1ff) && clocks.contains(&0x100));
}

#[test]
fn an_overdue_padded_run_keeps_its_byte_time() {
	let start = kio::clock::now();
	for packets in [16, 17] {
		let micros = packets as u64 * 1_504;
		let next = start.saturating_add(Duration::from_micros(micros));
		let frame = Frame {
			timestamp: moq_net::Timestamp::from_micros(0).unwrap(),
			decode: None,
			duration: None,
			payload: Bytes::from(vec![0x47; packets * 188]),
			keyframe: true,
		};
		let end = moq_net::Timestamp::from_micros(micros).unwrap();
		let mut spread = super::release::Spread::paced(frame, start, Some((next, end)));
		let first = spread.take(next, false).unwrap();
		assert_eq!(first.payload.len(), 7 * 188);
		assert_eq!(
			spread.deadline(),
			Some(start.saturating_add(Duration::from_micros(10_528)))
		);
		let second = spread.take(next, false).unwrap();
		assert_eq!(second.timestamp.as_micros().unwrap(), 10_528);
		assert_eq!(second.payload.len(), 7 * 188);
	}
}

/// At 940 kb/s each seven-packet datagram spans 1008 ticks. With the wall in the first
/// PCR wrap, the fixture starts one second (625 packets) into the source clock.
fn rtp_handoff(data: &[u8], released: &[(Instant, Frame)], split: usize) -> (u16, u16) {
	let mut packetizer = super::rtp::Packetizer::new(940_000, 7).unwrap();
	let [before, after] = [&released[..split], &released[split..]].map(|run| {
		let mut sequences = Vec::new();
		for (at, frame) in run {
			packetizer
				.push(&frame.payload, 0x1ff, *at, kio::clock::Wall::UNIX_EPOCH)
				.unwrap();
			while let Some(datagram) = packetizer.pop() {
				let bytes = datagram.payload;
				let sequence = u16::from_be_bytes(bytes[2..4].try_into().unwrap());
				let timestamp = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
				assert_eq!(timestamp, u32::from(sequence) * 1008);
				assert_eq!(&bytes[8..12], &7_u32.to_be_bytes());
				// An intact partner must send exactly these bytes under this sequence.
				let offset = (usize::from(sequence) * 7 - 625) * 188;
				assert_eq!(&bytes[12..], &data[offset..offset + 7 * 188]);
				sequences.push(sequence);
			}
		}
		assert!(sequences.windows(2).all(|pair| pair[1] == pair[0] + 1));
		sequences
	});
	assert_eq!(packetizer.anchors(), 2, "it anchors at the start and the break alone");
	(*before.last().unwrap(), *after.first().unwrap())
}

/// A reader that stalls past half the delay sheds what fell due meanwhile rather than writing it
/// in a burst once it reads again, and carries on with what is still to come. What it sheds goes
/// unbilled: the viewer's traffic counts only what went out.
#[tokio::test(start_paused = true)]
async fn a_stalled_reader_sheds_what_fell_due_and_bills_what_went_out() {
	stalled_reader(&fixture::assorted(10_000 * fixture::MS, 150, 25)).await;
}

#[tokio::test(start_paused = true)]
async fn rtp_across_a_stalled_reader() {
	let data = constant_rate(150, 20);
	let (released, split) = stalled_reader(&data).await;
	let (before, after) = rtp_handoff(&data, &released, split);
	assert!(after > before + 1, "shed packets leave a gap: {before} to {after}");
}

async fn stalled_reader(data: &[u8]) -> (Vec<(Instant, Frame)>, usize) {
	let objects = import(data).await.objects;
	let origin = crate::source::produce_origin();
	let first = objects[0].micros;
	let _published = republish_route(
		&origin,
		moq_net::origin::RouteOptions::default(),
		objects.clone(),
		move |_, object| Duration::from_micros(object.micros - first),
		Ending::Finish,
	);
	let registry = moq_net::stats::Registry::new(moq_net::stats::Config::new());
	let session = registry
		.tier(moq_net::stats::Tier::default())
		.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("viewer")));
	let consumer = origin.consume().with_stats(session);
	let broadcast = consumer.request("live", None).await.unwrap();
	let source = crate::Source::new(consumer, broadcast);
	let billed = || -> u64 {
		(registry.snapshot().traffic().into_iter())
			.filter(|(_, role, _)| *role == moq_net::stats::Role::Publisher)
			.map(|(_, _, traffic)| traffic.bytes)
			.sum()
	};
	let mut release = Release::new(source, CatalogFormat::Hang, Duration::from_millis(500))
		.await
		.unwrap();
	// The first poll reads the catalog, whose bytes count as read, and holds the media it reads.
	assert!(release.poll_next(&kio::Waiter::noop()).is_pending());
	let catalog = billed();

	let start = Instant::now();
	let mut released = Vec::new();
	while Instant::now() < start.saturating_add(Duration::from_secs(2)) {
		let frame = kio::clock::timeout(STALL, release.next())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		released.push((Instant::now(), frame));
	}
	let split = released.len();
	kio::clock::sleep(Duration::from_secs(2)).await;
	let resumed = Instant::now();
	while let Some(frame) = kio::clock::timeout(STALL, release.next()).await.unwrap().unwrap() {
		released.push((Instant::now(), frame));
	}

	let largest = objects.iter().map(|object| object.payload.len()).max().unwrap();
	let burst: usize = released
		.iter()
		.filter(|(at, _)| *at == resumed)
		.map(|(_, frame)| frame.payload.len())
		.sum();
	assert!(burst <= 2 * largest, "{burst} bytes went out at once on resuming");
	assert!(release.dropped() > 0, "what fell due during the stall is shed");

	// The output is the input with one run cut out where the reader stalled.
	let sent = payloads(&released);
	let all = bytes(objects.iter().map(|object| &object.payload));
	assert!(sent.len() < all.len());
	let head = sent.iter().zip(&all).take_while(|(a, b)| a == b).count();
	let tail = sent
		.iter()
		.rev()
		.zip(all.iter().rev())
		.take_while(|(a, b)| a == b)
		.count();
	assert!(head + tail >= sent.len(), "{head} + {tail} of {} bytes", sent.len());
	assert!(
		head < sent.len() && tail < sent.len(),
		"the output carries on past the cut"
	);
	assert_eq!(billed() - catalog, sent.len() as u64, "only what went out is billed");
	(released, split)
}

/// A replacement taking the path while the first identity still publishes is acquired while the
/// first keeps playing: its catalog comes at 1.5 s but its first group two seconds later, and the
/// output carries on from the first identity until then rather than pausing for the
/// acquisition, then goes on from the replacement's group start on a clock of its own.
#[tokio::test(start_paused = true)]
async fn a_stitch_keeps_the_old_identity_playing_until_the_replacement_starts_a_group() {
	warm_stitch(&fixture::assorted(10_000 * fixture::MS, 150, 25)).await;
}

/// The packets declaring the seam leave the datagrams of the replacement as a partner that joined
/// it directly sends them, and the tables returning a GOP on, unmarked, anchor neither again.
#[tokio::test(start_paused = true)]
async fn rtp_across_a_warm_stitch() {
	let data = constant_rate(150, 20);
	let (released, split) = warm_stitch(&data).await;
	let (before, after) = rtp_handoff(&data, &released, split);
	assert!(after < before, "the replacement rewinds the clock: {before} to {after}");

	let (_, markers) = unseam(&released);
	let marked = pids(&markers[0].1);
	assert!(!marked.contains(&0) && !marked.contains(&0x20), "{marked:x?}");

	let objects = import(&data).await.objects;
	let tail = objects[warm_start(&objects)..].to_vec();
	let start = tail[0].micros;
	let partner = republish(tail, move |_, object| Duration::from_micros(object.micros - start));
	let (partner, _) = spawn_release(&partner).await.unwrap();
	let datagrams = |runs: &[&[(Instant, Frame)]]| {
		let mut packetizer = super::rtp::Packetizer::new(940_000, 7).unwrap();
		let mut sent = Vec::new();
		for run in runs {
			sent.clear();
			for (at, frame) in *run {
				let wall = kio::clock::Wall::UNIX_EPOCH;
				packetizer.push(&frame.payload, 0x1ff, *at, wall).unwrap();
				sent.extend(std::iter::from_fn(|| packetizer.pop()).map(|datagram| datagram.payload));
			}
		}
		sent
	};
	let stitched = datagrams(&[&released[..split], &released[split..]]);
	assert!(stitched.len() > 100, "{} datagrams", stitched.len());
	assert!(stitched == datagrams(&[&partner]), "both legs send the same datagrams");
}

/// Where the replacement of a [`warm_stitch`] starts: the fourth group.
fn warm_start(objects: &[Object]) -> usize {
	let mut groups: Vec<u64> = objects.iter().map(|object| object.group).collect();
	groups.dedup();
	objects.iter().position(|object| object.group == groups[3]).unwrap()
}

async fn warm_stitch(data: &[u8]) -> (Vec<(Instant, Frame)>, usize) {
	let objects = import(data).await.objects;
	let tail = objects[warm_start(&objects)..].to_vec();

	let origin = crate::source::produce_origin();
	let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
	let first = objects[0].micros;
	let _first = republish_route(
		&origin,
		route(),
		objects.clone(),
		move |_, object| Duration::from_micros(object.micros - first),
		Ending::Silent,
	);
	let source = crate::source::resolved(&origin, "live").await;
	let release = Release::new(source, CatalogFormat::Hang, Duration::from_millis(500))
		.await
		.unwrap();
	let mut follower = super::Follower::new(release)
		.unwrap()
		.with_stitch(true)
		.with_follow(Duration::from_secs(5));
	let drain = tokio::spawn(async move {
		let mut released = Vec::new();
		let mut clocks = Vec::new();
		while let Ok(Ok(Some(frame))) = kio::clock::timeout(STALL, follower.next()).await {
			released.push((Instant::now(), frame));
			clocks.push(follower.export().discontinuity());
		}
		(released, clocks)
	});

	kio::clock::sleep(Duration::from_millis(1500)).await;
	let start = tail[0].micros;
	let _second = republish_route(
		&origin,
		route(),
		tail.clone(),
		move |_, object| Duration::from_secs(2) + Duration::from_micros(object.micros - start),
		Ending::Finish,
	);
	let (released, mut clocks) = drain.await.unwrap();

	let (source, markers) = unseam(&released);
	let sent = payloads(&source);
	let tail_bytes = bytes(tail.iter().map(|object| &object.payload));
	assert!(
		sent.ends_with(&tail_bytes),
		"the replacement goes out from its first group start"
	);
	let head = sent.len() - tail_bytes.len();
	let all = bytes(objects.iter().map(|object| &object.payload));
	assert!(
		sent[..head] == all[..head],
		"the first identity's output is its own, whole"
	);
	assert_eq!(markers.len(), 1);
	assert_eq!(markers[0].0, head, "the seam is declared where the replacement starts");
	let mut through = 0;
	let played = objects
		.iter()
		.take_while(|object| {
			through += object.payload.len();
			through <= head
		})
		.last()
		.unwrap();
	assert!(
		played.micros - first >= 3_000_000,
		"the first identity played through the acquisition: {} µs",
		played.micros - first
	);
	let pauses = released.windows(2).map(|pair| pair[1].0.duration_since(pair[0].0));
	let pause = pauses.max().unwrap();
	assert!(pause < Duration::from_millis(500), "the output paused {pause:?}");
	let split = clocks.iter().position(|clock| *clock != clocks[0]).unwrap();
	clocks.dedup();
	assert_eq!(clocks.len(), 2, "a new clock at the seam: {clocks:?}");
	(released, split)
}

/// A broadcast that names no passthrough track but carries demultiplexed data or MPEG-2 video
/// tracks, or text, is refused rather than waited on.
#[tokio::test(start_paused = true)]
async fn a_demultiplexed_broadcast_without_a_passthrough_track_is_refused() {
	type Mutate = fn(&mut hang::catalog::Catalog<Ext>);
	let cases: [(&str, Mutate); 2] = [
		("mpegts track", |catalog| {
			catalog
				.ext
				.mpegts
				.tracks
				.insert("data".into(), super::Track::new(0x200));
		}),
		("text", |catalog| {
			catalog
				.text
				.insert("subs", hang::catalog::TextConfig::new(hang::catalog::TextFormat::Vtt))
				.unwrap();
		}),
	];
	for (name, mutate) in cases {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = crate::catalog::Producer::new(&mut broadcast, config()).unwrap();
		catalog.mutate(mutate, None).unwrap();
		let source = crate::source::announced(&broadcast.consume()).await;
		let mut release = Release::new(source, CatalogFormat::Hang, Duration::from_millis(100))
			.await
			.unwrap();
		let err = kio::clock::timeout(STALL, release.next())
			.await
			.unwrap_or_else(|_| panic!("{name}: refused at once"))
			.expect_err(name);
		assert!(err.to_string().contains("demultiplexed"), "{name}: {err}");
	}
}

/// A publisher that reconnects, as the same identity on a new route, between the release
/// resolving its broadcast and the follower being built is a return, not the route the release
/// already reads: once the stale route's catalog goes, the follower carries on into it.
#[tokio::test(start_paused = true)]
async fn a_return_while_the_follower_is_built_is_followed() {
	let identity = moq_net::Identity::random();
	let objects = clock_run(100, 0x1fff);
	let origin = crate::source::produce_origin();
	let route = || moq_net::origin::RouteOptions::default().with_identity(identity.clone(), 0);
	let stale = republish_route(&origin, route(), Vec::new(), |_, _| Duration::ZERO, Ending::Silent);
	let source = crate::source::resolved(&origin, "live").await;
	let release = Release::new(source, CatalogFormat::Hang, Duration::from_millis(300))
		.await
		.unwrap();

	// The publisher reconnects before the follower takes the identities on hand.
	drop(stale);
	kio::clock::sleep(Duration::from_millis(1)).await;
	let at = |i, _: &Object| Duration::from_millis(100 + 40 * i as u64);
	let _returned = republish_route(&origin, route(), objects.clone(), at, Ending::Finish);
	// Another reader resolving the return first leaves it on hand for the follower at once.
	let _resolved = crate::source::resolved(&origin, "live").await;

	let mut follower = super::Follower::new(release)
		.unwrap()
		.with_follow(Duration::from_secs(1));
	let mut released = Vec::new();
	let end = loop {
		match kio::clock::timeout(STALL, follower.next())
			.await
			.expect("the follower stalled")
		{
			Ok(Some(frame)) => released.push((Instant::now(), frame)),
			end => break end,
		}
	};
	assert!(matches!(end, Ok(None)), "the return's finish ends it: {end:?}");
	assert!(payloads(&released) == bytes(objects.iter().map(|object| &object.payload)));
}

/// One PCR per object, 25 objects per group. A random access point on the
/// first PCR makes the whole multiplex after the leading PAT/PMT admissible.
fn multiplex(seconds: u64) -> Vec<u8> {
	let mut mux = fixture::Mux::default();
	fixture::program(&mut mux, 0x100);
	for i in 0..25 * seconds {
		let clock = fixture::Flags::pcr((1000 + i * 40) * fixture::MS);
		mux.packet(0x100, if i % 25 == 0 { clock.random_access() } else { clock });
	}
	mux.bytes()
}

#[tokio::test(start_paused = true)]
async fn a_relay_replays_a_finished_multiplex() {
	use crate::container::test_util::{Link, origin};
	let data = multiplex(40);
	for (upstream, version, warm) in Link::REPLAYS {
		for (delay, open) in [
			(Duration::from_secs(1), false),
			(Duration::ZERO, false),
			(Duration::ZERO, true),
		] {
			let publisher = origin();
			let route = publisher
				.route("live", moq_net::origin::RouteOptions::hidden())
				.unwrap();
			let mut catalog =
				crate::catalog::Producer::new(&mut route.broadcast().clone(), config().with_max_age(None)).unwrap();
			let mut pass = Passthrough::new(route.broadcast().clone(), catalog.reserve())
				.unwrap()
				.with_pcr_pid(0x100);
			let name = pass.track().to_string();
			pass.decode(&data).unwrap();
			let _pass = pass.finish().unwrap();
			if !open {
				catalog.finish().unwrap();
			}
			route.announce().unwrap();
			let (_links, _cache, source) = Link::relayed(&publisher, upstream, version, warm.then_some(&name)).await;
			let release = Release::new(source, CatalogFormat::Hang, delay).await.unwrap();
			let (released, release) = drain(release).await;
			assert!(
				payloads(&released) == data[2 * 188..],
				"{upstream} to {version} {delay:?} open={open}: {} runs",
				released.len()
			);
			assert_eq!(release.dropped(), 0);
			for (index, (at, _)) in released.iter().enumerate() {
				let due = if delay.is_zero() {
					Duration::ZERO
				} else {
					Duration::from_millis(index as u64 * 40)
				};
				assert!(
					at.duration_since(released[0].0).abs_diff(due) <= TOLERANCE,
					"{upstream} to {version} {delay:?} at {index}, expected {due:?}"
				);
			}
		}
	}
}

/// A finished media track under a still-open catalog replays even if the sink
/// pauses. A new identity with a live track only serves its newest group.
#[tokio::test(start_paused = true)]
async fn a_recorded_multiplex_can_stitch_to_live() {
	use super::follower::sealed::Followed;

	let data = multiplex(6);
	for delay in [Duration::from_secs(1), Duration::ZERO] {
		let mut first = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut first, config()).unwrap();
		let mut pass = Passthrough::new(first.clone(), catalog.reserve())
			.unwrap()
			.with_pcr_pid(0x100);
		pass.decode(&data).unwrap();
		let _pass = pass.finish().unwrap();
		let source = crate::source::announced(&first.consume()).await;
		let mut release = Release::new(source, CatalogFormat::Hang, delay).await.unwrap();
		let head = release.next().await.unwrap().unwrap();
		kio::clock::sleep(Duration::from_secs(3)).await;
		let (tail, mut release) = drain(release).await;
		assert!([head.payload.to_vec(), payloads(&tail)].concat() == data[2 * 188..]);
		assert_eq!(release.dropped(), 0);

		let mut live = moq_net::broadcast::Info::new().produce();
		let mut catalog = crate::catalog::Producer::new(&mut live, config()).unwrap();
		let mut pass = Passthrough::new(live.clone(), catalog.reserve())
			.unwrap()
			.with_pcr_pid(0x100);
		pass.decode(&data).unwrap();
		release
			.followed(&live.consume(), catalog.consume().unwrap(), Duration::ZERO)
			.unwrap();
		let mut frames = Vec::new();
		while let std::task::Poll::Ready(next) = release.poll_next(&kio::Waiter::noop()) {
			frames.push((Instant::now(), next.unwrap().unwrap()));
		}
		let _live = pass.finish().unwrap();
		catalog.finish().unwrap();
		let (tail, _) = drain(release).await;
		frames.extend(tail);
		let (runs, markers) = unseam(&frames);
		assert_eq!(markers.len(), 1);
		assert!(
			payloads(&runs) == data[data.len() - 25 * 188..],
			"live join at {delay:?}: {} runs",
			runs.len()
		);
	}
}

/// The clock may pause any number of times. When the path catches up, it plays out
/// the rest of the multiplex at its original PCR rate.
#[tokio::test(start_paused = true)]
async fn a_recorded_multiplex_waits_through_fetch_stalls() {
	let mut mux = fixture::Mux::default();
	fixture::program(&mut mux, 0x100);
	fixture::paced(&mut mux, 0x100, 0, 250, 25, 2);
	let imported = import(&mux.bytes()).await;
	let objects = &imported.objects;
	let first = objects[0].micros;
	for slow in [false, true] {
		let route = crate::source::produce_origin();
		let published = republish_route(
			&route,
			moq_net::origin::RouteOptions::default(),
			objects.clone(),
			move |_, object| {
				let media = Duration::from_micros(object.micros - first);
				let paused = if slow {
					media.min(Duration::from_secs(4))
				} else if media >= Duration::from_secs(3) {
					Duration::from_secs(3)
				} else {
					Duration::ZERO
				};
				media + paused
			},
			Ending::Recording,
		);
		let source = crate::source::announced(&published.consumer).await;
		let release = Release::new(source, CatalogFormat::Hang, Duration::from_secs(1))
			.await
			.unwrap();
		let (released, release) = drain(release).await;
		assert!(payloads(&released) == bytes(objects.iter().map(|obj| &obj.payload)));
		assert_eq!(release.dropped(), 0);
		assert!(released.last().unwrap().0.duration_since(released[0].0) > Duration::from_secs(11));
		let from = objects.iter().position(|obj| obj.micros - first >= 5_000_000).unwrap();
		// Each synthetic object fits one seven-packet run.
		assert_paced(&released[from..], &[&objects[from..]]);
	}
}
