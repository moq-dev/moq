//! Timing of a delayed [`Export`] on a live clock: what a receiver renders when it joins a
//! broadcast already running, when one track loses frames, when the source falls silent and
//! resumes, when the source's clock runs off the receiver's, and when two receivers render one
//! broadcast for a 1+1 (SMPTE ST 2022-7) pair.
//!
//! Every case runs on a deadline queue the test advances itself, with each frame written at the
//! instant a live source would send it. A receiver's view is measured from its own output: the
//! lead of each PES (its decode time less the PCR of the slot carrying it) and the instant each
//! slot went out.

use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Wake, Waker};
use std::time::Duration;

use crate::container::test_util::Lazy;

use bytes::Bytes;
use hang::catalog::{AAC, AudioConfig, Container, H264, VideoConfig};
use kio::clock::Instant;
use moq_net::Timestamp;
use mpeg2ts::ts::{ReadTsPacket, TsPacketReader, TsPayload};

use crate::catalog::hang::Wire as HangWire;
use crate::container::ts::Export;
use crate::container::ts::export::PCR_INTERVAL;
use crate::container::ts::stats::Export as Stats;
use crate::container::{Container as _, Frame, Producer};

use super::fixture::{length_prefixed, opens_slot};

const SPS: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde];
const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];

/// 25 fps video.
const VIDEO_US: u64 = 40_000;
/// 48 kHz AAC, 1024 samples per frame.
const AUDIO_US: u64 = 21_333;
/// Video frames per group: 600 ms.
const GOP: u64 = 15;
/// A B-pyramid group in decode order (`max_num_reorder_frames` 2): each frame's place in
/// presentation order.
const PYRAMID: [u64; GOP as usize] = [0, 4, 2, 1, 3, 8, 6, 5, 7, 12, 10, 9, 11, 14, 13];
/// How many frames after its tick a B-pyramid frame is presented: its decode delay.
const PYRAMID_DELAY: u64 = 2;
/// Audio frames per group, roughly matching the video group duration.
const AUDIO_GROUP: u64 = 28;

const DELAY: Duration = Duration::from_millis(500);
/// 34 packets in every 25 ms slot: room for the first slot's keyframe and tables, which have no
/// earlier slot to spread into, and a whole number of packets per slot, so that only
/// [`two_legs_pad_the_same_slots_at_a_fractional_rate`] depends on how a slot's share of a
/// fractional packet is carried.
const MUX_RATE: u64 = 34 * 188 * 8 * 40;

/// The tick a late receiver joins at: eight frames into a group, so its subscription starts
/// with 320 ms of that group already published and delivered at once.
const JOIN: u64 = 3 * GOP + 8;

const VIDEO_PID: u16 = 0x1001;
const AUDIO_PID: u16 = 0x1002;

/// A live H.264 + AAC broadcast whose frames are written on the source's clock.
struct Live {
	/// The receivers' clock: every timer the broadcast and its legs arm waits here, and only
	/// [`Self::advance`] moves it.
	clock: kio::clock::Deadlines,
	/// Keeps [`Self::clock`] the thread's clock, unless another broadcast's is: see [`Self::beside`].
	_entered: Option<kio::clock::Entered>,
	_broadcast: moq_net::broadcast::Producer,
	catalog: crate::catalog::Producer,
	/// Written group by group, so a group can be left open: see [`Self::run`].
	video: moq_net::track::Producer,
	group: Option<Lazy>,
	/// Whether the open group has stalled, and the stalled groups, kept open.
	stalling: bool,
	stalled: Vec<Lazy>,
	audio: Producer<HangWire>,
	source: crate::Source,
	/// Media time per unit of the receivers' clock: above 1 the source runs fast.
	scale: f64,
	/// The multiplex rate the receivers pad to.
	rate: u64,
	/// How much later than its video the source sends audio of the same media time, in µs;
	/// negative sends the video later. A TS source sends video well ahead of its decode time
	/// and audio just in time, so its audio lags.
	audio_lag: i64,
	/// Video is a B-pyramid: see [`Self::reorder`].
	reorder: bool,
	/// Payload bytes in each non-key video frame.
	delta_size: usize,
	/// Added to every timestamp written, in µs: changing it steps the timeline with no marker.
	offset: i64,
	start: Instant,
	tick: u64,
	audio_index: u64,
}

impl Live {
	async fn new(scale: f64, audio_lag: i64) -> Self {
		let clock = kio::clock::Deadlines::with_wall(kio::clock::now(), kio::clock::Manual::WALL_START);
		let entered = clock.enter();
		Self::on(clock, Some(entered), scale, audio_lag).await
	}

	/// Another broadcast on this one's clock.
	async fn beside(&self, scale: f64, audio_lag: i64) -> Self {
		Self::on(self.clock.clone(), None, scale, audio_lag).await
	}

	async fn on(
		clock: kio::clock::Deadlines,
		entered: Option<kio::clock::Entered>,
		scale: f64,
		audio_lag: i64,
	) -> Self {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();

		let track = broadcast
			.create_track(
				broadcast.unique_name(".avc1"),
				hang::container::track_info(hang::catalog::PRIORITY.video),
			)
			.unwrap();
		let mut cfg = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band: false,
		});
		cfg.container = Container::Legacy;
		cfg.description =
			Some(crate::codec::h264::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(PPS)]).unwrap());
		catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.insert(track.name().to_string(), cfg);
		let video = track;

		let track = broadcast
			.create_track(
				broadcast.unique_name(".aac"),
				hang::container::track_info(hang::catalog::PRIORITY.audio),
			)
			.unwrap();
		let mut cfg = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
		cfg.description = Some(Bytes::from_static(&[0x11, 0x90]));
		cfg.container = Container::Legacy;
		catalog
			.modify(None)
			.unwrap()
			.audio
			.renditions
			.insert(track.name().to_string(), cfg);
		let audio = Producer::new(track, HangWire::legacy(crate::container::Kind::Audio));

		Self {
			source: crate::source::announced(&consumer).await,
			clock,
			_entered: entered,
			_broadcast: broadcast,
			catalog,
			video,
			group: None,
			stalling: false,
			stalled: Vec::new(),
			audio,
			scale,
			rate: MUX_RATE,
			audio_lag,
			reorder: false,
			delta_size: 400,
			offset: 0,
			start: kio::clock::now(),
			tick: 0,
			audio_index: 0,
		}
	}

	/// The receivers' instant at which the source's clock reads media time `micros`.
	fn sent(&self, micros: u64) -> Instant {
		self.start
			.saturating_add(Duration::from_secs_f64(micros as f64 / 1e6 / self.scale))
	}

	/// When the source sends the video frame of media time `video` and the audio frame of
	/// `audio`: the track that lags is sent late, the other on the source's clock.
	fn send_times(&self, video: u64, audio: u64) -> (Instant, Instant) {
		let lag = Duration::from_micros(self.audio_lag.unsigned_abs());
		let (v, a) = match self.audio_lag >= 0 {
			true => (Duration::ZERO, lag),
			false => (lag, Duration::ZERO),
		};
		(self.sent(video).saturating_add(v), self.sent(audio).saturating_add(a))
	}

	/// Declare that video decodes up to `jitter` before it is presented, as a deep B-pyramid's
	/// catalog would, so a receiver holds that much of it for its DTS.
	fn declare_video_jitter(&mut self, jitter: Duration) {
		let mut catalog = self.catalog.modify(None).unwrap();
		for config in catalog.video.renditions.values_mut() {
			config.jitter = Some(jitter);
		}
	}

	/// Send video as a B-pyramid in decode order, each frame [`PYRAMID_DELAY`] frames after its
	/// tick, under an SPS that declares the depth, and declare that depth in the catalog, so each
	/// group decodes on its own.
	fn reorder(&mut self) {
		use crate::codec::h264::fixtures::{PPS as PYRAMID_PPS, SPS_PYRAMID};

		let description =
			crate::codec::h264::build_avcc(&[Bytes::from_static(SPS_PYRAMID)], &[Bytes::from_static(PYRAMID_PPS)])
				.unwrap();
		let mut catalog = self.catalog.modify(None).unwrap();
		for config in catalog.video.renditions.values_mut() {
			config.description = Some(description.clone());
			config.reorder = Some(2);
		}
		self.reorder = true;
	}

	/// Send nothing for `gap`, as a publisher that died, then resume at the live edge on the
	/// same timeline from the next group, as its replacement or the other half of a 1+1 pair
	/// would.
	fn fall_silent(&mut self, gap: Duration, legs: &mut [&mut Leg]) {
		let resume = kio::clock::now().saturating_add(gap);
		self.advance(resume, legs);
		let media = (resume.duration_since(self.start).as_secs_f64() * self.scale * 1e6) as u64;
		self.tick = media.div_ceil(VIDEO_US * GOP) * GOP;
		self.audio_index = media.div_ceil(AUDIO_US);
	}

	/// A receiver joining now.
	async fn join(&self, every: Duration) -> Leg {
		let export = super::export_test::open_export(self.source.clone(), DELAY)
			.await
			.unwrap()
			.with_mux_rate(self.rate)
			.unwrap();
		let woken = Arc::new(Woken(AtomicBool::new(true)));
		Leg {
			export,
			every,
			next_poll: kio::clock::now(),
			waiter: kio::Waiter::new(Waker::from(woken.clone())),
			woken,
			out: Vec::new(),
			sink: None,
			busy: None,
		}
	}

	/// Send every frame before video tick `until`, each at its instant on the source's clock,
	/// polling the legs as they would poll on their own.
	///
	/// A video tick `stall` accepts is never sent, and its group is left open: its tail is
	/// still on its way when the next group starts, as when the relay's backlog for a joiner
	/// arrives behind the live edge. The subscription then skips it as slow once the next
	/// group is the delay newer, and counts a discontinuity.
	fn run(&mut self, until: u64, legs: &mut [&mut Leg], stall: impl Fn(u64) -> bool) {
		while self.tick < until {
			let video = self.tick * VIDEO_US;
			let audio = self.audio_index * AUDIO_US;
			let (video_at, audio_at) = self.send_times(video, audio);
			self.advance(video_at.min(audio_at), legs);
			if audio_at < video_at {
				self.send_audio();
			} else {
				let tick = self.tick;
				// After a backwards clock step, the next keyframe can still overlap this
				// group's frames. Keep it in the open group as the media producer does.
				let keyframe = tick.is_multiple_of(GOP) && {
					let at = self.video_frame(tick).timestamp;
					self.group
						.as_mut()
						.and_then(|group| group.writer().latest())
						.is_none_or(|last| at > last)
				};
				if keyframe && let Some(group) = self.group.take() {
					match std::mem::take(&mut self.stalling) {
						true => self.stalled.push(group),
						false => {
							group.finish().unwrap();
						}
					}
				}
				if keyframe {
					self.group = Some(Lazy::new(&self.video));
				}
				if stall(tick) {
					self.stalling = true;
				} else if !self.stalling {
					let frame = self.video_frame(tick);
					let group = self.group.as_mut().expect("the first tick is a keyframe");
					write_video(group, frame);
				}
				self.tick += 1;
			}
			for leg in legs.iter_mut() {
				leg.poll_now();
			}
		}
	}

	/// The video frame of `tick`.
	fn video_frame(&self, tick: u64) -> Frame {
		let keyframe = tick.is_multiple_of(GOP);
		let slice = if keyframe {
			vec![0x65u8; 3_000]
		} else {
			vec![0x41u8; self.delta_size]
		};
		let presented = match self.reorder {
			true => (tick - tick % GOP + PYRAMID[(tick % GOP) as usize] + PYRAMID_DELAY) * VIDEO_US,
			false => tick * VIDEO_US,
		};
		Frame {
			timestamp: Timestamp::from_micros(presented.strict_add_signed(self.offset)).unwrap(),
			decode: None,
			duration: None,
			payload: length_prefixed(&[&slice]),
			keyframe,
		}
	}

	/// Stall the whole path for `stall` from the next video tick, which must lie in the open group
	/// with a group boundary within the stall: nothing arrives, and then all that was sent
	/// meanwhile lands at once, newest group first, as a relay drains a backlog in descending
	/// group order. The legs read the audio and the newer group before the older group's tail
	/// lands.
	fn stall_path(&mut self, stall: Duration, legs: &mut [&mut Leg]) {
		let (video_at, _) = self.send_times(self.tick * VIDEO_US, 0);
		let resume = video_at.saturating_add(stall);
		let (mut tail, mut newer) = (Vec::new(), Vec::new());
		let mut boundary = None;
		let mut audio = Vec::new();
		loop {
			let (video_at, audio_at) = self.send_times(self.tick * VIDEO_US, self.audio_index * AUDIO_US);
			if video_at.min(audio_at) >= resume {
				break;
			}
			if audio_at < video_at {
				audio.push(self.audio_index);
				self.audio_index += 1;
			} else {
				let frame = self.video_frame(self.tick);
				if frame.keyframe {
					assert!(boundary.is_none(), "the stall crosses one group boundary");
					boundary = Some(self.tick);
				}
				match boundary {
					None => tail.push(frame),
					Some(_) => newer.push(frame),
				}
				self.tick += 1;
			}
		}
		assert!(boundary.is_some(), "the stall crosses one group boundary");
		assert!(!tail.is_empty(), "the stall starts within a group");
		self.advance(resume, legs);

		let end = std::mem::take(&mut self.audio_index);
		for index in audio {
			self.audio_index = index;
			self.send_audio();
		}
		self.audio_index = end;
		let mut group = Lazy::new(&self.video);
		for frame in newer {
			write_video(&mut group, frame);
		}
		for leg in legs.iter_mut() {
			leg.poll_now();
		}

		let mut older = self.group.replace(group).expect("the stall starts in an open group");
		for frame in tail {
			write_video(&mut older, frame);
		}
		older.finish().unwrap();
		for leg in legs.iter_mut() {
			leg.poll_now();
		}
	}

	/// Write the next audio frame.
	fn send_audio(&mut self) {
		let index = self.audio_index;
		self.audio
			.write(Frame {
				timestamp: Timestamp::from_micros((index * AUDIO_US).strict_add_signed(self.offset)).unwrap(),
				decode: None,
				duration: None,
				payload: audio_payload(index),
				keyframe: index.is_multiple_of(AUDIO_GROUP),
			})
			.unwrap();
		self.audio_index += 1;
	}

	/// Send audio alone, each frame at its instant, until media time `until` (µs), as a
	/// broadcast whose video has stopped.
	fn run_audio(&mut self, until: u64, legs: &mut [&mut Leg]) {
		while self.audio_index * AUDIO_US < until {
			let (_, at) = self.send_times(0, self.audio_index * AUDIO_US);
			self.advance(at, legs);
			self.send_audio();
			for leg in legs.iter_mut() {
				leg.poll_now();
			}
		}
	}

	/// End the broadcast and let every leg render what it holds, side by side: a leg left
	/// unread while another drains would be a blocked sink.
	fn finish(&mut self, legs: &mut [&mut Leg]) {
		self.finish_media();
		self.catalog.finish().unwrap();
		let mut ended = vec![false; legs.len()];
		loop {
			for (leg, ended) in legs.iter_mut().zip(&mut ended) {
				*ended = *ended || leg.poll();
			}
			let Some(deadline) = legs
				.iter()
				.zip(&ended)
				.filter(|(_, ended)| !**ended)
				.map(|(leg, _)| {
					leg.export
						.next_due()
						.expect("export parked without ending or scheduled output")
				})
				.min()
			else {
				break;
			};
			self.clock.advance(deadline.max(self.clock.now()));
		}
	}

	/// End the media tracks while the catalog can still announce more.
	fn finish_media(&mut self) {
		if let Some(group) = self.group.take() {
			group.finish().unwrap();
		}
		self.stalled.clear();
		drop(self.video.clone().finish().unwrap());
		self.audio.finish_in_place().unwrap();
	}

	/// Run the clock to `at`, letting every leg read whenever it would have on its own.
	fn advance(&self, at: Instant, legs: &mut [&mut Leg]) {
		while let Some(wake) = legs
			.iter()
			.filter_map(|leg| leg.wake())
			.filter(|wake| *wake <= at)
			.min()
		{
			self.clock.advance(wake.max(self.clock.now()));
			let now = kio::clock::now();
			for leg in legs.iter_mut() {
				if leg.wake().is_some_and(|wake| wake <= now) {
					assert!(!leg.poll(), "export ended while the broadcast is live");
					if !leg.every.is_zero() {
						while leg.next_poll <= now {
							leg.next_poll = leg.next_poll.saturating_add(leg.every);
						}
					}
				}
			}
		}
		self.clock.advance(at.max(self.clock.now()));
		// Read up to the instant the next frame arrives, so the arrival is timed exactly.
		for leg in legs.iter_mut() {
			leg.poll_now();
		}
	}
}

/// Write one video frame to `group`.
fn write_video(group: &mut Lazy, frame: Frame) {
	HangWire::legacy(crate::container::Kind::Video)
		.write(&mut group.writer(), &[frame])
		.unwrap();
}

/// One receiver: an exporter and what it rendered, with the instant each slot went out.
struct Leg {
	export: Export<crate::catalog::Consumer>,
	/// How often it reads its subscription. Zero reads whenever its export is woken, as by each
	/// frame the source sends; a coarser cadence stands for a receiver behind a burstier network
	/// or scheduler.
	every: Duration,
	next_poll: Instant,
	/// What its export registers to be woken by, and whether it was since the last read.
	waiter: kio::Waiter,
	woken: Arc<Woken>,
	out: Vec<(Instant, Frame)>,
	/// The rate its output drains at, in bits per second, if it drains slower than it is read:
	/// each frame keeps it from reading again until the frame is written.
	sink: Option<u64>,
	/// It reads nothing until this instant, as a sink still writing or a blocked stdout.
	busy: Option<Instant>,
}

struct Woken(AtomicBool);

impl Wake for Woken {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::Relaxed);
	}

	fn wake_by_ref(self: &Arc<Self>) {
		self.0.store(true, Ordering::Relaxed);
	}
}

impl Leg {
	/// When this leg next reads on its own.
	fn wake(&self) -> Option<Instant> {
		if self.busy.is_some() {
			return self.busy;
		}
		match self.every.is_zero() {
			true => self.export.next_deadline(true),
			false => Some(self.next_poll),
		}
	}

	/// Read if anything woke the export since it last read, as the task polling it would: a read
	/// nothing woke finds nothing new.
	fn poll_now(&mut self) {
		if self.busy.is_none() && self.every.is_zero() && self.woken.0.load(Ordering::Relaxed) {
			assert!(!self.poll(), "export ended while the broadcast is live");
		}
	}

	/// Read everything ready now, returning whether the broadcast ended.
	fn poll(&mut self) -> bool {
		let now = kio::clock::now();
		if self.busy.is_some_and(|busy| busy > now) {
			return false;
		}
		self.busy = None;
		self.woken.0.store(false, Ordering::Relaxed);
		while let std::task::Poll::Ready(frame) = self.export.poll_next(&self.waiter) {
			match frame.unwrap_or_else(|err| panic!("exporter error: {err}")) {
				Some(frame) => {
					let bits = frame.payload.len() as u64 * 8;
					self.out.push((now, frame));
					if let Some(sink) = self.sink {
						self.busy = Some(now.saturating_add(Duration::from_secs_f64(bits as f64 / sink as f64)));
						return false;
					}
				}
				None => return true,
			}
		}
		false
	}

	/// Read to the end of the broadcast, advancing only to scheduled output.
	fn drain(&mut self, clock: &kio::clock::Deadlines) {
		while !self.poll() {
			let deadline = self
				.export
				.next_due()
				.expect("export parked without ending or scheduled output");
			clock.advance(deadline.max(clock.now()));
		}
	}

	/// The PES timing this leg rendered: one entry per PES start.
	fn units(&self) -> Vec<Unit> {
		units(&self.out)
	}
}

/// Media drains while the catalog stays open; EOF needs both, in either finish order.
#[tokio::test(start_paused = true)]
async fn end_waits_for_catalog_and_media() {
	for catalog_first in [false, true] {
		let mut live = Live::new(1.0, 0).await;
		let mut leg = live.join(Duration::ZERO).await;
		live.run(2 * GOP, &mut [&mut leg], |_| false);
		let expected = if catalog_first {
			live.catalog.finish().unwrap();
			// Catalog EOF fixes the layout, but the named tracks can still publish media.
			live.run(3 * GOP, &mut [&mut leg], |_| false);
			// Close the groups so their tails flush, leaving both tracks open for more.
			live.group.take().unwrap().finish().unwrap();
			live.audio.cut(None).unwrap();
			3 * GOP as usize
		} else {
			live.finish_media();
			2 * GOP as usize
		};
		loop {
			assert!(
				!leg.poll(),
				"EOF before both catalog and media finish: catalog_first {catalog_first}"
			);
			let Some(deadline) = leg.export.next_due() else {
				break;
			};
			live.clock.advance(deadline.max(live.clock.now()));
		}
		assert_eq!(
			leg.units().iter().filter(|unit| unit.pid == VIDEO_PID).count(),
			expected
		);
		let audio: Vec<Bytes> = (0..live.audio_index).map(audio_payload).collect();
		assert_eq!(aac_frames(&leg), audio, "catalog_first {catalog_first}: audio drained");
		if catalog_first {
			live.finish_media();
		} else {
			assert!(!leg.woken.0.load(Ordering::Relaxed), "the exporter is parked");
			live.catalog.finish().unwrap();
			assert!(
				leg.woken.0.load(Ordering::Relaxed),
				"catalog EOF must wake the exporter"
			);
		}
		leg.drain(&live.clock);
		assert_eq!(leg.export.dropped(), 0);
		assert_eq!(
			leg.units().iter().filter(|unit| unit.pid == VIDEO_PID).count(),
			expected
		);
		assert_eq!(
			aac_frames(&leg),
			audio,
			"catalog_first {catalog_first}: no audio after EOF"
		);
	}
}

/// A PES start as a receiver sees it.
#[derive(Debug, Clone, Copy)]
struct Unit {
	pid: u16,
	/// PCR clock period, advanced by a flagged PCR.
	period: u64,
	/// Decode time (DTS, else PTS), 90 kHz, as carried.
	decode: u64,
	/// Decode time less the PCR of the slot carrying the PES start, in milliseconds: how long
	/// the unit waits in the receiver's buffer after its first byte arrives.
	lead: f64,
	/// When the slot carrying it went out.
	sent: Instant,
}

const WRAP: i64 = 1 << 33;

/// Signed difference of two 33-bit 90 kHz values.
fn diff90(a: u64, b: u64) -> i64 {
	let d = (a as i64 - b as i64).rem_euclid(WRAP);
	if d >= WRAP / 2 { d - WRAP } else { d }
}

fn units(out: &[(Instant, Frame)]) -> Vec<Unit> {
	// One reader across the slots, since it needs the tables an earlier slot carried.
	let bytes: Vec<u8> = out
		.iter()
		.flat_map(|(_, frame)| frame.payload.iter().copied())
		.collect();
	let slot_of: Vec<Instant> = out
		.iter()
		.flat_map(|(sent, frame)| std::iter::repeat_n(*sent, frame.payload.len() / 188))
		.collect();
	let mut reader = TsPacketReader::new(Cursor::new(bytes));
	let mut units = Vec::new();
	let mut pcr: Option<u64> = None;
	let mut period = 0;
	for sent in &slot_of {
		let packet = reader.read_ts_packet().unwrap().expect("a packet per slot entry");
		if let Some(af) = packet.adaptation_field.as_ref()
			&& let Some(clock) = af.pcr
		{
			pcr = Some(clock.as_u64() / 300);
			period += u64::from(af.discontinuity_indicator);
		}
		if let Some(TsPayload::PesStart(pes)) = &packet.payload
			&& let Some(pts) = pes.header.pts
			&& let Some(pcr) = pcr
		{
			let decode = pes.header.dts.unwrap_or(pts).as_u64();
			units.push(Unit {
				pid: packet.header.pid.as_u16(),
				period,
				decode,
				lead: diff90(decode, pcr) as f64 / 90.0,
				sent: *sent,
			});
		}
	}
	units
}

fn median(mut values: Vec<f64>) -> f64 {
	assert!(!values.is_empty(), "no units to take a median of");
	values.sort_by(f64::total_cmp);
	values[values.len() / 2]
}

/// The median lead of one PID's units decoding at or after `from` (90 kHz).
fn lead(units: &[Unit], pid: u16, from: u64) -> f64 {
	median(
		units
			.iter()
			.filter(|unit| unit.pid == pid && diff90(unit.decode, from) >= 0)
			.map(|unit| unit.lead)
			.collect(),
	)
}

/// The median of (slot sent − decode time) over one PID's units decoding at or after `from`
/// (90 kHz), in milliseconds against an arbitrary origin: when the receiver releases a unit
/// against when it decodes.
fn release(units: &[Unit], pid: u16, from: u64) -> f64 {
	let origin = units[0].sent;
	median(
		units
			.iter()
			.filter(|unit| unit.pid == pid && diff90(unit.decode, from) >= 0)
			.map(|unit| unit.sent.duration_since(origin).as_secs_f64() * 1e3 - unit.decode as f64 / 90.0)
			.collect(),
	)
}

/// How much later than the audio the receiver releases video of the same decode time, in
/// milliseconds, over units decoding at or after `from` (90 kHz). Zero, to a slot, on one clock.
fn video_behind_audio(units: &[Unit], from: u64) -> f64 {
	release(units, VIDEO_PID, from) - release(units, AUDIO_PID, from)
}

/// The decode time `micros` after the leg's first video unit, 90 kHz.
fn after_first_video(units: &[Unit], micros: u64) -> u64 {
	let first = units.iter().find(|unit| unit.pid == VIDEO_PID).expect("a video unit");
	(first.decode + at90(micros)) % WRAP as u64
}

/// `micros` in 90 kHz units.
fn at90(micros: u64) -> u64 {
	micros * 9 / 100
}

const SLOT_MS: f64 = PCR_INTERVAL.as_millis() as f64;

// A receiver that joins mid-group is handed that group's published frames at once, so its clock
// starts behind the live edge. When its subscription then skips a slow group on one track, that
// track must stay on the others' clock. In the field it did not: the skipped video opened a
// generation of its own and ran 200 ms behind, a whole delay behind or 1.2 s ahead of the audio
// depending on the join, fixed for the run, and in the last two the decoder buffers of whichever
// track ran behind underflowed.
//
// The split needs the tracks to be sent out of step, as a TS source's are (video well ahead of
// its decode time, audio just in time); sent in step, the new generation's anchor is clamped onto
// the old clock and nothing shows. So each case runs with each track lagging in turn.

/// Send lags, in µs, each case runs with: audio late, then video late.
const LAGS: [i64; 2] = [300_000, -300_000];

/// How far apart, on one clock, two runs' video-against-audio release may sit: a slot either way
/// for the grid, so a rewind that lands the video one slot over still passes.
const CLOCK_SLACK: f64 = 2.0 * SLOT_MS;

/// Join mid-group with `lag`, render 7.2 s with the video ticks `stall` accepts stalled, and
/// return the leg's units and how many frames it dropped as late.
async fn join(lag: i64, stall: impl Fn(u64) -> bool) -> (Vec<Unit>, u64) {
	let mut live = Live::new(1.0, lag).await;
	live.run(JOIN, &mut [], |_| false);
	let mut leg = live.join(Duration::ZERO).await;
	live.run(24 * GOP, &mut [&mut leg], stall);
	(leg.units(), leg.export.dropped())
}

/// Assert a skip cost at most the group after the stalled one and left the video where it is
/// without one, against the audio, from 4 s after the leg's first video unit.
///
/// The stalled group's tail never arrives, so the export waits the whole delay for it before it
/// skips to the next group, whose first frames are then due: they go late, and the video resumes
/// at the keyframe after them. The wait is bounded by the delay, so no more than that group goes.
async fn assert_one_clock(stall: impl Fn(u64) -> bool + Copy) {
	let mut moved = Vec::new();
	for lag in LAGS {
		let ((clean, none), (skipped, dropped)) = (join(lag, |_| false).await, join(lag, stall).await);
		assert_eq!(none, 0, "every frame of a clean source arrived inside its deadline");
		assert!(
			dropped <= GOP,
			"lag {lag}: {dropped} frames went late, more than the group the stall held"
		);
		let from = after_first_video(&clean, 4_000_000);
		let (want, got) = (video_behind_audio(&clean, from), video_behind_audio(&skipped, from));
		if (got - want).abs() > CLOCK_SLACK {
			moved.push(format!(
				"{} sent {} ms late: video released {:+.1} ms against audio of the same decode time, \
				 {:+.1} ms without the skip (PCR lead video {:.1} ms, audio {:.1} ms)",
				if lag > 0 { "audio" } else { "video" },
				lag.abs() / 1_000,
				got,
				want,
				lead(&skipped, VIDEO_PID, from),
				lead(&skipped, AUDIO_PID, from),
			));
		}
	}
	assert!(
		moved.is_empty(),
		"the skip put the video on its own clock:\n{}",
		moved.join("\n")
	);
}

/// The joined group stalls straight after the join, before anything has been released: its
/// tail never arrives, and the subscription skips to the next group.
#[tokio::test(start_paused = true)]
async fn a_skip_at_the_join_keeps_one_clock() {
	assert_one_clock(|tick| (JOIN..4 * GOP).contains(&tick)).await;
}

/// The same skip well after the first release: half a group of video stalls mid-stream.
#[tokio::test(start_paused = true)]
async fn a_skip_while_running_keeps_one_clock() {
	assert_one_clock(|tick| (6 * GOP + 7..7 * GOP).contains(&tick)).await;
}

/// A stall of the whole path longer than half the delay but shorter than it, across a group
/// boundary, loses nothing, though the newer group lands before the older group's tail: the
/// export waits the whole delay for the tail rather than skip it.
#[tokio::test(start_paused = true)]
async fn a_path_stall_within_the_delay_loses_nothing() {
	let mut lost = Vec::new();
	for stall in [300, 400, 475].map(Duration::from_millis) {
		for before in [1, 3] {
			let mut live = Live::new(1.0, 0).await;
			let mut leg = live.join(Duration::ZERO).await;
			live.run(6 * GOP - before, &mut [&mut leg], |_| false);
			live.stall_path(stall, &mut [&mut leg]);
			live.run(12 * GOP, &mut [&mut leg], |_| false);
			let ticks: Vec<u64> = leg
				.units()
				.iter()
				.filter(|unit| unit.pid == VIDEO_PID)
				.map(|unit| unit.decode / at90(VIDEO_US))
				.collect();
			let skipped = ticks.windows(2).filter(|pair| pair[1] != pair[0] + 1).count();
			let dropped = leg.export.dropped();
			if dropped > 0 || skipped > 0 || ticks.last().is_none_or(|last| *last < 7 * GOP) {
				lost.push(format!(
					"{} ms stall from {before} frames before a boundary: {dropped} dropped, {skipped} skips, \
					 video {:?}..{:?}",
					stall.as_millis(),
					ticks.first(),
					ticks.last(),
				));
			}
		}
	}
	assert!(
		lost.is_empty(),
		"a stall within the delay lost content:\n{}",
		lost.join("\n")
	);
}

// A TS source sends its video up to a second ahead of its decode time and its audio just in time,
// and a passed-through AC-3 PES of nine sync frames arrives only once its 288 ms are complete, so
// audio of a given decode time can reach the receiver more than a delay after the video. A clock
// anchored, or steered, on the frame with the most slack gives the other track the delay less that
// difference, and every one of its frames then goes late.

/// How much later than the other track one is sent: past [`DELAY`].
const LONG_LAG: i64 = 700_000;

/// A receiver joining at a group boundary, or mid-group, with one track sent [`LONG_LAG`] after
/// the other, renders every frame that arrives once its tracks are all running.
#[tokio::test(start_paused = true)]
async fn a_track_sent_later_than_the_delay_loses_nothing() {
	let mut lost = Vec::new();
	for lag in [LONG_LAG, -LONG_LAG] {
		for join in [3 * GOP, JOIN] {
			let mut live = Live::new(1.0, lag).await;
			live.run(join, &mut [], |_| false);
			let mut leg = live.join(Duration::ZERO).await;
			live.run(join + 20 * GOP, &mut [&mut leg], |_| false);
			let dropped = leg.export.dropped();
			if dropped > 0 {
				lost.push(format!(
					"{} sent {} ms late, joined {} frames into a group: {dropped} dropped",
					if lag > 0 { "audio" } else { "video" },
					lag.abs() / 1_000,
					join % GOP,
				));
			}
		}
	}
	assert!(
		lost.is_empty(),
		"frames went late on a clean source:\n{}",
		lost.join("\n")
	);
}

/// A changeover between two encoders whose clocks started hours apart steps the whole timeline
/// forward with no marker, mid-group, as in the field. The export re-acquires its clock as at
/// startup, rather than read the step as drift and end, and renders on without a drop. So it
/// does for a step back, even smaller than the delay: audio never regresses on one clock, and
/// video that declares its `reorder` restarts when the step exceeds that depth. Video that
/// declares none is left as it is. A step back into an earlier group never reaches the export:
/// the reader refuses it.
#[tokio::test(start_paused = true)]
async fn an_unmarked_step_keeps_the_export_rendering() {
	let forward = [16_844_500_000, 2_000_000].map(|step| [(step, false), (step, true)]);
	let cases = forward
		.into_iter()
		.flatten()
		.chain([(-300_000, false), (-300_000, true), (-560_000, true)]);
	for (step, declared) in cases {
		for lag in [0, LAGS[0], LAGS[1]] {
			let mut live = Live::new(1.0, lag).await;
			if declared {
				live.reorder();
			}
			let mut leg = live.join(Duration::ZERO).await;
			live.run(8 * GOP + GOP / 2, &mut [&mut leg], |_| false);
			live.offset += step;
			let stepped = kio::clock::now();
			live.run(live.tick + 8 * GOP, &mut [&mut leg], |_| false);

			let case = format!("{} s step, declared {declared}, lag {lag}", step as f64 / 1e6);
			assert_eq!(leg.export.dropped(), 0, "{case}");
			let units = leg.units();
			let audio: Vec<_> = units.iter().filter(|unit| unit.pid == AUDIO_PID).collect();
			for pair in audio.windows(2) {
				assert!(
					pair[0].period != pair[1].period || diff90(pair[1].decode, pair[0].decode) >= 0,
					"{case}: audio regressed on one clock: {pair:?}"
				);
			}
			let video = units
				.into_iter()
				.filter(|unit| unit.pid == VIDEO_PID && unit.sent >= stepped)
				.count() as u64;
			assert!(video >= 6 * GOP, "{case}: only {video} video units after it");
		}
	}
}

/// The same step back, smaller than the delay, while the export is still acquiring its first
/// clock: what it read before the step and what it reads after cannot share one clock, so
/// audio still never regresses within a clock period, and the export renders on.
#[tokio::test(start_paused = true)]
async fn an_unmarked_step_while_acquiring_keeps_the_export_rendering() {
	for declared in [false, true] {
		for lag in [0, LAGS[0], LAGS[1]] {
			let mut live = Live::new(1.0, lag).await;
			// Far enough into the timeline that the step stays on it.
			live.offset = 10_000_000;
			if declared {
				live.reorder();
			}
			let mut leg = live.join(Duration::ZERO).await;
			live.run(4, &mut [&mut leg], |_| false);
			let case = format!("declared {declared}, lag {lag}");
			assert!(leg.units().is_empty(), "{case}: output began before the step");
			live.offset -= 300_000;
			// A declared first group spaces its leading frames by its own, up to two frames
			// apart in a B-pyramid, which starts the output that much later.
			live.run(live.tick + 9 * GOP, &mut [&mut leg], |_| false);

			assert_eq!(leg.export.dropped(), 0, "{case}");
			let units = leg.units();
			let audio: Vec<_> = units.iter().filter(|unit| unit.pid == AUDIO_PID).collect();
			for pair in audio.windows(2) {
				assert!(
					pair[0].period != pair[1].period || diff90(pair[1].decode, pair[0].decode) >= 0,
					"{case}: audio regressed on one clock: {pair:?}"
				);
			}
			let video = units.iter().filter(|unit| unit.pid == VIDEO_PID).count() as u64;
			assert!(video >= 6 * GOP, "{case}: only {video} video units");
		}
	}
}

#[tokio::test(start_paused = true)]
async fn a_slot_is_spread_across_its_pcr_interval() {
	let mut live = Live::new(1.0, 0).await;
	live.rate = 25_000_000;
	let mut leg = live.join(Duration::ZERO).await;
	live.run(6 * GOP, &mut [&mut leg], |_| false);
	let slots: Vec<_> = leg
		.out
		.iter()
		.enumerate()
		.filter(|(_, (sent, frame))| *sent >= live.start.saturating_add(Duration::from_secs(2)) && opens_slot(frame))
		.map(|(index, _)| index)
		.collect();
	assert!(slots.len() > 40);
	for adjacent in slots.windows(2) {
		let (first, next) = (adjacent[0], adjacent[1]);
		let start = leg.out[first].0;
		let interval = leg.out[next].0 - start;
		let packets: usize = leg.out[first..next]
			.iter()
			.map(|(_, frame)| frame.payload.len() / 188)
			.sum();
		assert!(
			[415, 416].contains(&packets),
			"25 Mb/s over {interval:?}: {packets} packets"
		);
		let span = Duration::from_nanos(packets as u64 * 188 * 8 * 1_000_000_000 / live.rate);
		assert!(
			interval.abs_diff(span) < Duration::from_micros(2),
			"{packets} packets over {interval:?}, expected {span:?}"
		);
		let mut position = 0;
		for (sent, frame) in &leg.out[first..next] {
			let offset = position as u64 * 188 * 8 * 1_000_000_000 / live.rate;
			assert!((*sent - start).abs_diff(Duration::from_nanos(offset)) < Duration::from_micros(2));
			assert!(!frame.payload.is_empty() && frame.payload.len().is_multiple_of(188));
			assert!(frame.payload.len() <= 7 * 188);
			position += frame.payload.len() / 188;
		}
	}
}

#[tokio::test(start_paused = true)]
async fn the_pcr_keeps_leaving_during_a_media_hole() {
	for rate in [0, MUX_RATE] {
		let mut live = Live::new(1.0, 0).await;
		live.rate = rate;
		let mut leg = live.join(Duration::ZERO).await;
		live.run(8 * GOP, &mut [&mut leg], |_| false);
		let from = kio::clock::now().saturating_add(DELAY * 2);
		live.fall_silent(Duration::from_secs(3), &mut [&mut leg]);
		let to = kio::clock::now();
		let sent: Vec<_> = leg
			.out
			.iter()
			.filter(|(at, frame)| (from..to).contains(at) && opens_slot(frame))
			.map(|(at, _)| *at)
			.collect();
		assert_eq!(sent.len(), 80, "mux rate {rate}");
		assert!(sent.windows(2).all(|pair| pair[1] - pair[0] == PCR_INTERVAL));
		live.run(live.tick + 3 * GOP, &mut [&mut leg], |_| false);
		assert!(leg.units().iter().any(|unit| unit.sent > to));
		assert_eq!(flagged(&leg, from), 0);
	}
}

// A publisher that dies leaves the last video frames it sent held for their DTS, and nothing
// settles them until frames come again. Where the receiver is not told the source changed (a
// replacement on a protocol under another identity, or the other half of a 1+1 pair), those come on the
// same timeline after the silence. In the field the held frames then went into a schedule that had
// already gone past them, and the export ended on a missed decode deadline.

/// A source silent for longer than the delay, with video held for its DTS, resumes on the same
/// timeline: the frames held through the silence drop as late, nothing goes out after it
/// decodes, and the video resumes. Sent in step, the tracks put a held unit on the slot where the
/// schedule had stopped, as in the field.
#[tokio::test(start_paused = true)]
async fn frames_held_through_a_silence_drop_as_late() {
	let jitter = Duration::from_millis(300);
	// The frames presented within the jitter of the last one read before the silence.
	let held = jitter.as_micros() as u64 / VIDEO_US + 1;
	for declared in [false, true] {
		for lag in [0, LAGS[0], LAGS[1]] {
			let mut live = Live::new(1.0, lag).await;
			if declared {
				live.reorder();
			} else {
				live.declare_video_jitter(jitter);
			}
			let mut leg = live.join(Duration::ZERO).await;
			let tail = if declared { 2 } else { 5 };
			live.run(8 * GOP + tail, &mut [&mut leg], |_| false);
			live.fall_silent(Duration::from_secs(3), &mut [&mut leg]);
			let resumed = kio::clock::now();
			live.run(live.tick + 8 * GOP, &mut [&mut leg], |_| false);

			let dropped = leg.export.dropped();
			assert!(
				(1..=held).contains(&dropped),
				"lag {lag}: {dropped} dropped, where {held} were held through the silence"
			);
			let after: Vec<Unit> = leg.units().into_iter().filter(|unit| unit.sent >= resumed).collect();
			let late: Vec<f64> = after
				.iter()
				.filter(|unit| unit.lead < 0.0)
				.map(|unit| unit.lead)
				.collect();
			assert!(
				late.is_empty(),
				"lag {lag}: units went out after they decode, by {late:?} ms"
			);
			let video = after.iter().filter(|unit| unit.pid == VIDEO_PID).count() as u64;
			assert!(
				video >= 6 * GOP,
				"lag {lag}: only {video} video units after the silence"
			);
		}
	}
}

/// A loss noticed after a silence releases held video against the loss time, while a
/// prompt eviction preserves on-time frames, for both decode clocks.
#[tokio::test(start_paused = true)]
async fn a_cut_judges_held_video_when_the_loss_is_observed() {
	for declared in [false, true] {
		for silence in [Duration::ZERO, Duration::from_secs(3)] {
			// A PCR slot of audio skew puts held video at the schedule's next slot.
			let mut live = Live::new(1.0, 25_000).await;
			live.delta_size = 1_000;
			if declared {
				live.reorder();
			} else {
				live.declare_video_jitter(Duration::from_millis(400));
			}
			let mut leg = live.join(Duration::ZERO).await;
			// The declared clock holds only the group's first depth frames.
			let tail = if declared { 2 } else { 8 };
			live.run(8 * GOP + tail, &mut [&mut leg], |_| false);
			live.fall_silent(silence, &mut [&mut leg]);
			let observed = kio::clock::now();
			live.group.take().unwrap().abort();
			leg.poll_now();
			live.run(live.tick + 8 * GOP, &mut [&mut leg], |_| false);
			assert_eq!(
				leg.export.dropped() > 0,
				!silence.is_zero(),
				"declared {declared}, silence {silence:?}"
			);
			let after: Vec<_> = leg
				.units()
				.into_iter()
				.filter(|unit| unit.pid == VIDEO_PID && unit.sent >= observed)
				.collect();
			assert!(after.len() >= (6 * GOP) as usize, "video resumes after the cut");
			assert!(
				after.iter().all(|unit| unit.lead >= 0.0),
				"video never goes out after its decode time"
			);
		}
	}
}

/// A resumed frame supplies the settling arrival across either a skipped group or a
/// declared restart, including when both boundaries are read in the same poll.
#[tokio::test(start_paused = true)]
async fn a_successor_settles_held_video_across_a_skip_or_restart() {
	for declared in [false, true] {
		for restart in [false, true] {
			let mut live = Live::new(1.0, 25_000).await;
			if declared {
				live.reorder();
			} else {
				live.declare_video_jitter(Duration::from_millis(400));
			}
			let mut leg = live.join(Duration::ZERO).await;
			let tail = if declared { 2 } else { 8 };
			live.run(8 * GOP + tail, &mut [&mut leg], |_| false);
			live.fall_silent(Duration::from_secs(3), &mut [&mut leg]);
			if restart {
				live.group.take().unwrap().finish().unwrap();
				// A microsecond before the keyframe that resumes: group starts strictly increase.
				let at = live.tick * VIDEO_US - 1;
				let mut marker = Lazy::new(&live.video);
				HangWire::legacy(crate::container::Kind::Video)
					.write(
						&mut marker.writer(),
						&[crate::container::test_util::raw_frame(at, b"", true)],
					)
					.unwrap();
				marker.finish().unwrap();
			} else {
				// Leave the old group blocked so the successor makes the consumer skip it.
				live.stalling = true;
			}
			// Deliver the successor with its boundary, so no clean-end Pending flush
			// runs before the new frame can settle the held tail.
			live.run(live.tick + 1, &mut [], |_| false);
			leg.poll_now();
			live.run(live.tick + 8 * GOP, &mut [&mut leg], |_| false);
			assert!(leg.export.dropped() > 0, "declared {declared}, restart {restart}");
		}
	}
}

/// A clean group end followed by Pending settles its tail immediately, before a later
/// silence, under either decode clock.
#[tokio::test(start_paused = true)]
async fn a_clean_group_end_settles_held_video_before_a_silence() {
	for declared in [false, true] {
		let mut live = Live::new(1.0, 25_000).await;
		if declared {
			live.reorder();
		} else {
			live.declare_video_jitter(Duration::from_millis(400));
		}
		let mut leg = live.join(Duration::ZERO).await;
		let tail = if declared { 2 } else { 8 };
		live.run(8 * GOP + tail, &mut [&mut leg], |_| false);
		live.group.take().unwrap().finish().unwrap();
		leg.poll_now();
		live.fall_silent(Duration::from_secs(3), &mut [&mut leg]);
		live.run(live.tick + 8 * GOP, &mut [&mut leg], |_| false);
		assert_eq!(leg.export.dropped(), 0, "declared {declared}");
	}
}

/// Video held for its DTS for most of the delay keeps its deadline on a clean source: the frame
/// that settles a held one arrives the hold after it, inside the delay.
#[tokio::test(start_paused = true)]
async fn video_held_for_most_of_the_delay_drops_nothing() {
	for lag in [0, LAGS[0], LAGS[1]] {
		let mut live = Live::new(1.0, lag).await;
		live.declare_video_jitter(DELAY * 4 / 5);
		let mut leg = live.join(Duration::ZERO).await;
		live.run(20 * GOP, &mut [&mut leg], |_| false);
		assert_eq!(leg.export.dropped(), 0, "lag {lag}: frames dropped on a clean source");
	}
}

/// Video that stops while the audio runs on, for longer than the delay, still holds its last
/// frames for their DTS when the broadcast ends. Nothing but the end settles them, and the end of
/// the stream is not a missed deadline, so they go out rather than drop.
#[tokio::test(start_paused = true)]
async fn the_video_held_at_the_end_goes_out() {
	for declared in [false, true] {
		for lag in [0, LAGS[0], LAGS[1]] {
			let mut live = Live::new(1.0, lag).await;
			if declared {
				live.reorder();
			} else {
				live.declare_video_jitter(Duration::from_millis(300));
			}
			let mut leg = live.join(Duration::ZERO).await;
			let last = 8 * GOP + if declared { 2 } else { 5 };
			live.run(last, &mut [&mut leg], |_| false);
			live.run_audio((last + 3 * GOP) * VIDEO_US, &mut [&mut leg]);
			live.finish(&mut [&mut leg]);

			assert_eq!(leg.export.dropped(), 0, "lag {lag}: frames dropped");
			let video = leg.units().iter().filter(|unit| unit.pid == VIDEO_PID).count() as u64;
			assert_eq!(video, last, "lag {lag}: {video} of {last} video units went out");
		}
	}
}

// A source's clock is never the receiver's. A transport stream's 27 MHz may be off by 30 ppm,
// which walks a fixed anchor 108 ms an hour: a source running slow makes every frame late in
// turn once the walk passes the delay, and one running fast makes the buffer grow without bound.
// The output's clock may follow it only as fast as 13818-1 lets a system clock change, so
// reaching a source 30 ppm off takes hours (the jitter buffer's own tests run a day); these
// cases run a minute of a source at the limit, long enough to measure its rate: frames arrive
// on the source's exact clock, so the measurement settles within a few steering steps.

/// How far the instant each slot goes out may wander against the source over a run: what
/// reaching a source at the limit costs under the slew limit (30 ppm squared over twice
/// 0.075 Hz/s of 27 MHz), and a slot.
const DRIFT_SLACK: Duration = Duration::from_millis(162 + 25);

/// A minute of media.
const DRIFT_TICKS: u64 = 60_000_000 / VIDEO_US;

/// The spread of (slot sent − source's clock at the slot) after the first 10 s over `ticks`
/// of media, the drops, and the export's stats at the end.
async fn on_a_scaled_clock(scale: f64, ticks: u64) -> (Duration, u64, Stats) {
	let mut live = Live::new(scale, 0).await;
	let mut leg = live.join(Duration::ZERO).await;
	live.run(ticks, &mut [&mut leg], |_| false);

	let first = leg.out.first().expect("output").1.timestamp.as_micros().unwrap() as u64;
	let held: Vec<Duration> = leg
		.out
		.iter()
		.filter(|(_, frame)| frame.timestamp.as_micros().unwrap() as u64 >= first + 10_000_000)
		.map(|(sent, frame)| sent.saturating_duration_since(live.sent(frame.timestamp.as_micros().unwrap() as u64)))
		.collect();
	assert!(held.len() > 1_000, "too little output to judge: {}", held.len());
	let spread = *held.iter().max().unwrap() - *held.iter().min().unwrap();
	(spread, leg.export.dropped(), leg.export.stats())
}

/// A source 30 ppm slow or fast keeps the delay, and is measured as such.
#[tokio::test(start_paused = true)]
async fn a_drifting_source_clock_keeps_the_delay() {
	for ppm in [-30.0, 30.0] {
		let (spread, dropped, stats) = on_a_scaled_clock(1.0 + ppm * 1e-6, DRIFT_TICKS).await;
		assert_eq!(
			dropped, 0,
			"{ppm} ppm: frames went late as the source drifted from the anchor"
		);
		assert!(spread <= DRIFT_SLACK, "{ppm} ppm: the delay walked by {spread:?}");
		let drift = stats.release.drift.expect("a measurement");
		assert!((drift - ppm).abs() < 0.5, "{ppm} ppm: measured {drift} ppm");
		let margin = stats.release.margin.expect("a margin");
		assert!(margin > 0, "{ppm} ppm: a clean path keeps time to spare: {margin} ms");
		assert!(stats.release.offset.is_some(), "the offset is measured with the rate");
	}
}

/// A source 400 ppm off, past what the output's clock may follow, is measured and counted.
#[tokio::test(start_paused = true)]
async fn a_source_past_the_limit_is_counted() {
	let (_, _, stats) = on_a_scaled_clock(1.0004, DRIFT_TICKS).await;
	let drift = stats.release.drift.expect("a measurement");
	assert!((drift - 400.0).abs() < 1.0, "measured {drift} ppm");
	assert!(stats.release.out_of_tolerance > 0, "not counted");
}

/// A source 22% slow, as an importer starved of CPU, fails the export within seconds: past 0.1 %
/// off ours it is a feed, whose lag the clock re-acquires behind once, as a pause's, before it
/// fails on falling the delay behind again. Within that, a source fails once it has used half
/// the delay; the jitter buffer's own tests time that at 40 and 400 ppm. On the few floors there
/// are by then, the video's wandering lead fits its envelope as well as the audio does, and the
/// one measuring less drift names the rate, so only its order is checked.
#[tokio::test(start_paused = true)]
#[should_panic(expected = "the source's media runs -2")]
async fn a_source_far_off_real_time_fails_within_seconds() {
	let mut live = Live::new(1.0 / 1.22, 0).await;
	let mut leg = live.join(Duration::ZERO).await;
	live.run(20_000_000 / VIDEO_US, &mut [&mut leg], |_| false);
}

// A padded output writes every slot of its grid, so a sink that stops reading, or reads slower
// than the multiplex rate, would otherwise face every slot it missed at once, and the backlog's
// own wait would read to the jitter buffer as a source clock running far slow.

/// How far a padded export may fall behind before it sheds: half the delay.
const BUDGET: Duration = Duration::from_millis(DELAY.as_millis() as u64 / 2);

/// How long after the source's clock each slot written at or after `from` went out.
fn holds(live: &Live, leg: &Leg, from: Instant) -> Vec<Duration> {
	leg.out
		.iter()
		.filter(|(sent, _)| *sent >= from)
		.map(|(sent, frame)| sent.saturating_duration_since(live.sent(frame.timestamp.as_micros().unwrap() as u64)))
		.collect()
}

/// How many PCRs flag a discontinuity in the slots written at or after `from`.
fn flagged(leg: &Leg, from: Instant) -> usize {
	leg.out
		.iter()
		.filter(|(sent, _)| *sent >= from)
		.flat_map(|(_, frame)| frame.payload.chunks(188).map(<[u8]>::to_vec).collect::<Vec<_>>())
		.filter(|packet| packet[3] & 0x20 != 0 && packet[4] > 0 && packet[5] & 0x10 != 0 && packet[5] & 0x80 != 0)
		.count()
}

/// A sink that blocks for ten seconds resumes on the current slot, the jump flagged once, rather
/// than being handed every slot it missed.
#[tokio::test(start_paused = true)]
async fn a_blocked_sink_resumes_on_the_current_slot() {
	let mut live = Live::new(1.0, 0).await;
	let mut leg = live.join(Duration::ZERO).await;
	live.run(10 * GOP, &mut [&mut leg], |_| false);
	let normal = *holds(&live, &leg, live.start).iter().max().unwrap();

	let resume = kio::clock::now().saturating_add(Duration::from_secs(10));
	leg.busy = Some(resume);
	live.run(10 * GOP + 10_000_000 / VIDEO_US + 10 * GOP, &mut [&mut leg], |_| false);

	let burst = leg.out.iter().filter(|(sent, _)| *sent == resume).count();
	let slots = (BUDGET.as_millis() / PCR_INTERVAL.as_millis()) as usize + 2;
	assert!(
		burst <= slots,
		"{burst} slots went out on resuming, past the {slots} the budget holds"
	);
	assert_eq!(flagged(&leg, resume), 1, "the jump is flagged once");
	let worst = *holds(&live, &leg, resume.saturating_add(BUDGET)).iter().max().unwrap();
	assert!(
		worst <= normal + PCR_INTERVAL,
		"held {worst:?} after resuming, {normal:?} before"
	);
	assert!(
		leg.units()
			.iter()
			.any(|unit| unit.sent > resume && unit.pid == VIDEO_PID),
		"video resumed"
	);
}

#[tokio::test(start_paused = true)]
async fn a_blocked_sink_skips_overdue_slots_during_a_hole() {
	for rate in [0, MUX_RATE] {
		let mut live = Live::new(1.0, 0).await;
		live.rate = rate;
		let mut leg = live.join(Duration::ZERO).await;
		live.run(8 * GOP, &mut [&mut leg], |_| false);
		live.fall_silent(3 * DELAY, &mut [&mut leg]);
		let quiet_before = leg.export.stats().streams[&AUDIO_PID].quiet.unwrap();

		let resume = kio::clock::now().saturating_add(Duration::from_secs(3));
		leg.busy = Some(resume);
		live.fall_silent(Duration::from_secs(4), &mut [&mut leg]);

		let burst: usize = leg
			.out
			.iter()
			.filter(|(at, _)| *at == resume)
			.map(|(_, frame)| frame.payload.len())
			.sum();
		let slot = (rate / 8 / 40).max(188) as usize;
		assert!((1..=2 * slot).contains(&burst), "{rate} b/s: {burst} bytes on resuming");
		assert_eq!(flagged(&leg, resume), 1, "{rate} b/s");
		let quiet_after = leg.export.stats().streams[&AUDIO_PID].quiet.unwrap();
		assert!(
			quiet_after - quiet_before >= Duration::from_secs(3),
			"{rate} b/s: {quiet_before:?} to {quiet_after:?}"
		);
	}
}

/// Reads late by less than the budget during a source outage catch up on the nulls they owe, so
/// every PCR through the recovery stays on its byte position (`PCR_accuracy_error`, 500 ns),
/// which a skip breaks even where it is flagged.
#[tokio::test(start_paused = true)]
async fn late_reads_during_an_outage_keep_the_pcr_on_its_bytes() {
	let mut live = Live::new(1.0, 0).await;
	let mut leg = live.join(Duration::ZERO).await;
	live.run(8 * GOP, &mut [&mut leg], |_| false);
	let from = kio::clock::now();
	live.fall_silent(3 * DELAY, &mut [&mut leg]);
	for late in [2 * PCR_INTERVAL, 4 * PCR_INTERVAL, BUDGET - PCR_INTERVAL] {
		leg.busy = Some(kio::clock::now().saturating_add(late));
		live.fall_silent(2 * DELAY, &mut [&mut leg]);
	}
	let resume = kio::clock::now();
	live.run(live.tick + 3 * GOP, &mut [&mut leg], |_| false);
	assert!(
		leg.units()
			.iter()
			.any(|unit| unit.sent > resume && unit.pid == VIDEO_PID),
		"video resumed"
	);

	assert_eq!(flagged(&leg, from), 0);
	let ts: Vec<u8> = leg.out.iter().flat_map(|(_, frame)| frame.payload.to_vec()).collect();
	let pcrs = super::export_test::pcr_positions(&ts);
	let (first, base) = pcrs[0];
	for &(index, pcr) in &pcrs {
		let at = (index - first) as u128 * 188 * 8 * 27_000_000 / u128::from(MUX_RATE);
		let off = u128::from(pcr - base).abs_diff(at);
		assert!(
			off <= 13,
			"the PCR at packet {index} is {off} ticks off its byte position"
		);
	}
}

/// A sink draining at half the multiplex rate keeps a bounded lag, shedding what it cannot
/// write, and never reads to the jitter buffer as a slow source clock. The export lays at most
/// the budget's worth of missed slots at once, which this sink takes twice as long to write, so
/// it falls up to a delay behind.
#[tokio::test(start_paused = true)]
async fn a_slow_sink_sheds_and_keeps_its_lag() {
	let mut live = Live::new(1.0, 0).await;
	let mut leg = live.join(Duration::ZERO).await;
	live.run(10 * GOP, &mut [&mut leg], |_| false);
	let normal = *holds(&live, &leg, live.start).iter().max().unwrap();

	let slow = kio::clock::now();
	leg.sink = Some(MUX_RATE / 2);
	live.run(10 * GOP + 120_000_000 / VIDEO_US, &mut [&mut leg], |_| false);

	let worst = *holds(&live, &leg, slow).iter().max().unwrap();
	assert!(
		worst <= normal + DELAY,
		"held {worst:?} at half the rate, {normal:?} before"
	);
	let video = leg
		.units()
		.iter()
		.filter(|unit| unit.sent > slow && unit.pid == VIDEO_PID)
		.count();
	assert!(video > 0, "no video went out");
	assert_eq!(
		leg.export.stats().release.out_of_tolerance,
		0,
		"the sink read as source drift"
	);
}

// A 1+1 pair is two receivers of one broadcast whose outputs a seamless switch compares packet
// for packet. They join at different times and read with different cadences, and from the moment
// they overlap they must render the same bytes. The continuity counters are the known exception
// (they number what each process sent); every other byte has to match.

/// Two legs of one broadcast on `scale` with `lag`: one there from the start and reading after
/// every frame, the other joining mid-group and reading every 100 ms. Both see the same `stall`.
/// Returns them with the slot time 2 s after the second joined, from which they must agree.
async fn pair(
	scale: f64,
	lag: i64,
	ticks: u64,
	stall: impl Fn(u64) -> bool + Copy,
) -> (Vec<Frame>, Vec<Frame>, Timestamp) {
	pair_at(MUX_RATE, scale, lag, ticks, stall).await
}

async fn pair_at(
	rate: u64,
	scale: f64,
	lag: i64,
	ticks: u64,
	stall: impl Fn(u64) -> bool + Copy,
) -> (Vec<Frame>, Vec<Frame>, Timestamp) {
	let mut live = Live::new(scale, lag).await;
	live.rate = rate;
	let mut a = live.join(Duration::ZERO).await;
	live.run(JOIN, &mut [&mut a], stall);
	let mut b = live.join(Duration::from_millis(100)).await;
	live.run(ticks, &mut [&mut a, &mut b], stall);
	live.finish(&mut [&mut a, &mut b]);
	let joined = b
		.out
		.first()
		.expect("the joiner rendered")
		.1
		.timestamp
		.as_micros()
		.unwrap() as u64;
	let frames = |leg: Leg| leg.out.into_iter().map(|(_, frame)| frame).collect();
	(
		frames(a),
		frames(b),
		Timestamp::from_micros(joined + 2_000_000).unwrap(),
	)
}

#[tokio::test(start_paused = true)]
async fn two_legs_render_the_same_packets() {
	for lag in LAGS {
		let (a, b, from) = pair(1.0, lag, 12 * GOP, |_| false).await;
		super::fixture::assert_same_packets(&a, &b, from);
	}
}

/// Most multiplex rates are not a whole number of packets per slot (10 Mb/s is 166.2), so each
/// slot carries 166 or 167. Which slots carry the extra packet has to follow the media grid, not
/// when the leg started.
#[tokio::test(start_paused = true)]
async fn two_legs_pad_the_same_slots_at_a_fractional_rate() {
	let (a, b, from) = pair_at(2_000_000, 1.0, 0, 12 * GOP, |_| false).await;
	super::fixture::assert_same_packets(&a, &b, from);
}

/// Whatever follows the source's clock has to follow it identically on both legs, though they
/// joined at different points on it.
#[tokio::test(start_paused = true)]
async fn two_legs_render_a_slow_drifting_source_the_same_way() {
	let (a, b, from) = pair(0.9996, 0, 180_000_000 / VIDEO_US, |_| false).await;
	super::fixture::assert_same_packets(&a, &b, from);
}

#[tokio::test(start_paused = true)]
async fn two_legs_render_a_fast_drifting_source_the_same_way() {
	let (a, b, from) = pair(1.0004, 0, 180_000_000 / VIDEO_US, |_| false).await;
	super::fixture::assert_same_packets(&a, &b, from);
}

// A receiver locks its decoder's clock to the PCR, so the output's system clock is held to
// ISO 13818-1 2.4.2.1: 27 MHz within 810 Hz (30 ppm), changing by at most 0.075 Hz/s. Steering it,
// to follow the source or to wear away a lead, has to stay inside both.

/// A receiver that joins a running broadcast mid-group keeps its output's system clock within
/// 30 ppm of the source's and slews it no faster than 0.075 Hz/s, over 30 s windows of slots.
#[tokio::test(start_paused = true)]
async fn a_joiner_keeps_the_system_clock_in_tolerance() {
	const WINDOW: u64 = 30_000_000;
	let mut live = Live::new(1.0, 0).await;
	live.run(JOIN, &mut [], |_| false);
	let mut leg = live.join(Duration::ZERO).await;
	live.run(JOIN + 300_000_000 / VIDEO_US, &mut [&mut leg], |_| false);

	// The instant each slot first went out, by its PCR time.
	let mut first = std::collections::BTreeMap::new();
	for (sent, frame) in &leg.out {
		first
			.entry(frame.timestamp.as_micros().unwrap() as u64)
			.or_insert(*sent);
	}
	let slots: Vec<(u64, Instant)> = first.into_iter().collect();
	// (window end in seconds of PCR time, the system clock's offset in ppm)
	let mut rates = Vec::new();
	let mut from = 0;
	for to in 0..slots.len() {
		if slots[to].0 < slots[from].0 + WINDOW {
			continue;
		}
		let pcr = (slots[to].0 - slots[from].0) as f64 / 1e6;
		let wall = (slots[to].1 - slots[from].1).as_secs_f64();
		rates.push((slots[to].0 as f64 / 1e6, (pcr / wall - 1.0) * 1e6));
		from = to;
	}
	assert!(rates.len() >= 8, "too little output to judge: {} windows", rates.len());
	for (at, ppm) in &rates {
		assert!(
			ppm.abs() <= 30.0,
			"the system clock ran {ppm:+.1} ppm off over the 30 s to {at:.0} s"
		);
	}
	for pair in rates.windows(2) {
		let slew = (pair[1].1 - pair[0].1).abs() * 27.0 / (pair[1].0 - pair[0].0);
		assert!(
			slew <= 0.075,
			"the system clock slewed {slew:.3} Hz/s at {:.0} s",
			pair[1].0
		);
	}
}

/// A receiver that joins mid-group runs at the delay from its first output: every slot goes
/// out the delay after a TS source sent it, rather than that plus how old the group it joined
/// on was, or plus the send-ahead again. The source sends its video as far ahead as the
/// export does (the level's CPB reaches past the delay, so the whole delay) and its audio at
/// its decode time, which is the source's clock.
#[tokio::test(start_paused = true)]
async fn a_joiner_runs_at_the_delay_from_its_first_output() {
	let mut live = Live::new(1.0, DELAY.as_micros() as i64).await;
	live.run(JOIN, &mut [], |_| false);
	let mut leg = live.join(Duration::ZERO).await;
	live.run(JOIN + 10_000_000 / VIDEO_US, &mut [&mut leg], |_| false);
	assert_eq!(leg.export.dropped(), 0, "every frame arrived inside its deadline");

	let held: Vec<Duration> = leg
		.out
		.iter()
		.map(|(sent, frame)| {
			let media = frame.timestamp.as_micros().unwrap() as u64;
			sent.saturating_duration_since(live.send_times(media, media).1)
		})
		.collect();
	assert!(held.len() > 100, "too little output to judge: {}", held.len());
	let slot = Duration::from_millis(SLOT_MS as u64);
	for (i, held) in held.iter().enumerate() {
		assert!(
			*held >= DELAY && *held <= DELAY + 2 * slot,
			"slot {i} went out {held:?} after the source sent it, against a {DELAY:?} delay"
		);
	}
}

/// Live audio shares PESs as replayed audio does, though each frame is released only its
/// send-ahead before it decodes: the frames of a PES go out with its first, however late
/// against its video the source sends them, even at their decode time.
#[tokio::test(start_paused = true)]
async fn live_audio_shares_its_pes() {
	for lag in [DELAY.as_micros() as i64, LAGS[0], LAGS[1]] {
		let mut live = Live::new(1.0, lag).await;
		let mut leg = live.join(Duration::ZERO).await;
		live.run(10_000_000 / VIDEO_US, &mut [&mut leg], |_| false);
		assert_eq!(
			leg.export.dropped(),
			0,
			"lag {lag}: every frame arrived inside its deadline"
		);

		let audio: Vec<u64> = units(&leg.out)
			.iter()
			.filter(|unit| unit.pid == AUDIO_PID)
			.map(|unit| unit.decode)
			.collect();
		assert!(audio.len() > 10, "lag {lag}: too little audio to judge");
		// 187 bytes with the ADTS header: 19 to the PID's 3,584-byte buffer with the PES
		// header, cut again past half the delay, which 12 frames span.
		for pair in audio.windows(2) {
			let frames = ((pair[1] - pair[0]) as f64 / at90(AUDIO_US) as f64).round() as u64;
			assert!(matches!(frames, 12 | 7), "lag {lag}: a PES carried {frames} frames");
		}
	}
}

/// The raw AAC of the fixture's audio frame `index`.
fn audio_payload(index: u64) -> Bytes {
	Bytes::from_iter((0..180u16).map(|i| (i ^ index as u16) as u8))
}

/// Each AAC frame a leg rendered, in output order, with its ADTS header removed.
fn aac_frames(leg: &Leg) -> Vec<Bytes> {
	let bytes: Vec<u8> = leg
		.out
		.iter()
		.flat_map(|(_, frame)| frame.payload.iter().copied())
		.collect();
	let mut reader = TsPacketReader::new(Cursor::new(bytes));
	let mut pes: Vec<Vec<u8>> = Vec::new();
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if packet.header.pid.as_u16() != AUDIO_PID {
			continue;
		}
		match packet.payload {
			Some(TsPayload::PesStart(start)) => pes.push(start.data.to_vec()),
			Some(TsPayload::PesContinuation(rest)) => {
				pes.last_mut().expect("a PES start first").extend_from_slice(&rest)
			}
			_ => {}
		}
	}
	let mut frames = Vec::new();
	for data in &pes {
		// One PES carries several frames.
		let mut data = &data[..];
		while !data.is_empty() {
			let header = super::adts::Header::parse(data).unwrap();
			frames.push(Bytes::copy_from_slice(&data[header.header_len..header.frame_len]));
			data = &data[header.frame_len..];
		}
	}
	frames
}

/// Each video frame's DTS (else PTS) by its PTS, in 90 kHz ticks, as a leg rendered it.
fn decode_times(leg: &Leg) -> std::collections::BTreeMap<u64, u64> {
	let bytes: Vec<u8> = leg
		.out
		.iter()
		.flat_map(|(_, frame)| frame.payload.iter().copied())
		.collect();
	let mut reader = TsPacketReader::new(Cursor::new(bytes));
	let mut out = std::collections::BTreeMap::new();
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if let Some(TsPayload::PesStart(pes)) = &packet.payload
			&& packet.header.pid.as_u16() == VIDEO_PID
			&& let Some(pts) = pes.header.pts
		{
			out.insert(pts.as_u64(), pes.header.dts.unwrap_or(pts).as_u64());
		}
	}
	out
}

/// Legs that joined at different groups, one after reading a group cut short below a frame it
/// never received, author the same DTS for every frame both render from the second group the
/// later one reads, once the rendition declares its reorder depth: each group decodes from its own
/// frames and the cadence and last DTS of the group before, never from the catalog.
#[tokio::test(start_paused = true)]
async fn declared_legs_author_the_same_dts() {
	let stall = |tick: u64| (2 * GOP + 8..3 * GOP).contains(&tick);
	for join in [JOIN, 4 * GOP + 2] {
		let mut live = Live::new(1.0, 0).await;
		live.reorder();
		let mut a = live.join(Duration::ZERO).await;
		live.run(join, &mut [&mut a], stall);
		let mut b = live.join(Duration::from_millis(100)).await;
		live.run(12 * GOP, &mut [&mut a, &mut b], stall);
		live.finish(&mut [&mut a, &mut b]);
		let (a, b) = (decode_times(&a), decode_times(&b));
		// The later leg's first group has no group before it to space its leading frames by.
		let group = |pts: u64| pts / (GOP * VIDEO_US * 9 / 100);
		let first = group(*b.keys().min().unwrap());
		let shared: Vec<_> = (b.iter())
			.filter(|(pts, _)| a.contains_key(pts) && group(**pts) > first)
			.collect();
		assert!(
			shared.len() > 6 * GOP as usize,
			"join {join}: {} shared frames",
			shared.len()
		);
		for (pts, dts) in shared {
			assert_eq!(a[pts], *dts, "join {join}: the frame presented at {pts}");
		}
	}
}

#[tokio::test(start_paused = true)]
async fn audio_outlives_video_that_fails_before_its_first_output() {
	for replacing in [false, true] {
		let mut old = Live::new(1.0, 0).await;
		let mut next = old.beside(1.0, 0).await;
		let mut leg = old.join(Duration::ZERO).await;
		let failed = if replacing {
			old.run(3 * GOP, &mut [&mut leg], |_| false);
			let catalog = next.source.catalog::<()>(Default::default()).await.unwrap();
			leg.export
				.followed(&next.source.broadcast(), catalog, Duration::from_secs(10))
				.unwrap();
			&mut next
		} else {
			&mut old
		};
		let at = kio::clock::now();
		// A backlog for a late join: the keyframe is stale under the clock acquired
		// from the tail of its own group. No following keyframe arrives.
		failed.offset = if replacing { 10_000_000 } else { 0 };
		let mut group = Lazy::new(&failed.video);
		write_video(&mut group, failed.video_frame(0));
		write_video(&mut group, failed.video_frame(2 * GOP - 1));
		group.finish().unwrap();
		failed.audio_index = (2 * GOP * VIDEO_US).div_ceil(AUDIO_US * AUDIO_GROUP) * AUDIO_GROUP;
		// Keep the audio on a live cadence while the video backlog lands at once.
		let audio_start = failed.audio_index * AUDIO_US;
		failed.start = at.saturating_sub(Duration::from_micros(audio_start));
		failed.send_audio();
		assert!(!leg.poll());
		failed.run_audio(audio_start + (2 * DELAY).as_micros() as u64, &mut [&mut leg]);
		let count = leg.units().len();
		assert_eq!(leg.export.discontinuity(), 0);
		assert!(replacing || count == 0, "video went out before it failed");

		let spare = failed
			._broadcast
			.unique_track(".unused", hang::container::track_info(hang::catalog::PRIORITY.video));
		let original_name = failed.video.name().to_string();
		drop(std::mem::replace(&mut failed.video, spare));
		failed.run_audio(audio_start + 3_000_000, &mut [&mut leg]);

		assert_eq!(leg.export.discontinuity(), u64::from(replacing));
		let units = leg.units();
		assert!(units.len() > count, "no media survived, replacement={replacing}");
		assert!(units[count..].iter().all(|unit| unit.pid == AUDIO_PID));

		// A newly advertised video track need not have produced its first keyframe
		// yet. Audio already playing must continue while that track joins.
		let audio_return = failed.audio_index * AUDIO_US;
		let first_new = audio_return.strict_add_signed(failed.offset) * 9 / 100;
		let mut catalog = failed.catalog.modify(None).unwrap();
		let config = catalog.video.renditions.remove(&original_name).unwrap();
		catalog.video.renditions.insert(failed.video.name().to_string(), config);
		drop(catalog);
		// The late join carries the initial video backlog and the export delay.
		// Allow that much media to go by and check audio written after the update.
		failed.run_audio(
			audio_return + audio_start + (2 * DELAY).as_micros() as u64,
			&mut [&mut leg],
		);
		assert!(
			leg.units()
				.iter()
				.any(|unit| unit.pid == AUDIO_PID && unit.decode >= first_new),
			"audio stalled when video returned, replacement={replacing}, stats={:?}",
			leg.export.stats(),
		);
	}
}

#[tokio::test(start_paused = true)]
async fn a_replacement_with_a_bad_clock_leaves_the_old_program_playing() {
	let mut old = Live::new(1.0, 0).await;
	let mut new = old.beside(0.9, 0).await;
	let mut leg = old.join(Duration::ZERO).await;
	old.run(3 * GOP, &mut [&mut leg], |_| false);
	let start = kio::clock::now();
	new.offset = 60_000_000;
	let catalog = new.source.catalog::<()>(Default::default()).await.unwrap();
	let replacement = new.source.broadcast();
	leg.export
		.followed(&replacement, catalog, Duration::from_secs(30))
		.unwrap();

	// The replacement can acquire a clock from this group, but cannot begin output:
	// the backlog's keyframe is stale, and the video stays open without sending another.
	let mut group = Lazy::new(&new.video);
	write_video(&mut group, new.video_frame(0));
	write_video(&mut group, new.video_frame(2 * GOP - 1));
	group.finish().unwrap();
	new.audio_index = (2 * GOP * VIDEO_US).div_ceil(AUDIO_US * AUDIO_GROUP) * AUDIO_GROUP;
	// Start the audio on time so the pending clock previews frames and begins
	// measuring its rate. Only its later frames run behind the export.
	new.start = start.saturating_sub(Duration::from_secs_f64(
		(new.audio_index * AUDIO_US) as f64 / 1e6 / new.scale,
	));
	new.send_audio();
	assert!(!leg.poll());
	for tick in 3 * GOP..26 * GOP {
		old.run(tick + 1, &mut [&mut leg], |_| false);
		let elapsed = kio::clock::now().duration_since(new.start).as_secs_f64();
		new.run_audio((elapsed * new.scale * 1e6) as u64, &mut [&mut leg]);
	}
	assert_eq!(leg.export.discontinuity(), 0);
	assert!(leg.export.source().broadcast().is_clone(&old.source.broadcast()));
	let recent = kio::clock::now().saturating_sub(Duration::from_secs(1));
	assert!(
		leg.units()
			.iter()
			.any(|unit| unit.pid == VIDEO_PID && unit.sent >= recent),
		"the old program stopped producing video"
	);
}

/// A warm replacement joins mid-GOP with tracks arriving at different leads.
#[tokio::test(start_paused = true)]
async fn a_stitch_keeps_slots_continuous_across_different_track_leads() {
	for lag in [0, LONG_LAG, -LONG_LAG] {
		let mut old = Live::new(1.0, lag).await;
		let mut new = old.beside(1.0, lag).await;
		let mut leg = old.join(Duration::ZERO).await;
		for tick in 0..20 * GOP {
			old.run(tick + 1, &mut [&mut leg], |_| false);
			new.run(tick + 1, &mut [], |tick| (JOIN + 1..5 * GOP).contains(&tick));
			if tick == JOIN {
				let catalog = new.source.catalog::<()>(Default::default()).await.unwrap();
				leg.export
					.followed(&new.source.broadcast(), catalog, Duration::from_secs(10))
					.unwrap();
			}
		}
		assert_eq!(leg.export.discontinuity(), 1, "replacement lag={lag}");
		let (index, gap) = leg
			.out
			.windows(2)
			.enumerate()
			.map(|(index, pair)| (index, pair[1].0.duration_since(pair[0].0)))
			.max_by_key(|(_, gap)| *gap)
			.unwrap();
		eprintln!(
			"GAP lag={lag}, now={:?}->{:?}, stamp={:?}->{:?}",
			leg.out[index].0,
			leg.out[index + 1].0,
			leg.out[index].1.timestamp,
			leg.out[index + 1].1.timestamp
		);
		assert!(
			gap <= PCR_INTERVAL + Duration::from_micros(VIDEO_US),
			"lag={lag}: output gap={gap:?}"
		);
	}
}
