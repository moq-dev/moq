//! The consumer driven by [`Rig`] scripts, against a reference sequence, and by the few tests that
//! need more than either says.

use std::collections::BTreeMap;
use std::time::Duration;

use bytes::Bytes;
use moq_net::track::{Range, Start, Subscription};

use super::Container as ContainerTrait;
use super::*;
use crate::catalog::hang::Wire;
use crate::container::Kind;
use crate::container::test_util::{Lazy, Link, live, origin, within};

const MEDIA: Bytes = Bytes::from_static(&[0xDE, 0xAD]);

fn ms(ms: u64) -> Duration {
	Duration::from_millis(ms)
}

fn ts(micros: u64) -> Timestamp {
	Timestamp::from_micros(micros).unwrap()
}

fn media(micros: u64, payload: Bytes) -> Frame {
	Frame {
		timestamp: ts(micros),
		decode: None,
		payload,
		keyframe: false,
		duration: None,
	}
}

/// The subscription a consumer still reads.
fn subscribed<F: ContainerTrait>(consumer: &Consumer<F>) -> &moq_net::track::Ordered {
	match &consumer.reader {
		Reader::Reading(track) | Reader::Failed(track, _) => track,
		Reader::Ended | Reader::Lost => panic!("the reader ended"),
	}
}

fn starts<F: ContainerTrait>(consumer: &Consumer<F>) -> Start {
	subscribed(consumer).subscription().ranges[0].start
}

/// A standalone track, with hang's own info for audio.
fn track_producer() -> moq_net::track::Producer {
	let info = hang::container::track_info(hang::catalog::PRIORITY.audio);
	moq_net::broadcast::Info::new()
		.produce()
		.create_track("test", info)
		.unwrap()
}

/// From the oldest group on, with no limit.
fn all() -> Subscription {
	Subscription::default().with_ranges([Range::ALL])
}

/// Let the session carry what was written to a received copy, without moving the clock.
async fn carried() {
	for _ in 0..64 {
		tokio::task::yield_now().await;
	}
}

/// `micros` as [`Rig`] scripts write times: in ms, with a fraction only where it has one.
fn time(micros: u128) -> String {
	format!("{}", micros as f64 / 1e3)
}

fn micros(ms: &str) -> u64 {
	(ms.parse::<f64>().unwrap_or_else(|_| panic!("a time in ms: {ms}")) * 1e3).round() as u64
}

fn item(read: Result<Option<Read>, crate::Error>) -> String {
	match read {
		Ok(Some(Read::Frame { frame, .. })) => time(frame.timestamp.as_micros().unwrap()),
		Ok(Some(Read::Gap { timestamp, duration })) => {
			let from = time(timestamp.as_micros().unwrap());
			format!("gap{from}+{}", time(duration.as_micros()))
		}
		Ok(Some(Read::End { end, .. })) => format!("end{}", time(end.as_micros().unwrap())),
		Ok(None) => "done".to_string(),
		Err(crate::Error::TimestampRewind(_)) => "rewind".to_string(),
		Err(_) => "error".to_string(),
	}
}

/// Everything `consumer` hands over without waiting, up to the track's end.
fn drain(consumer: &mut Consumer<Wire>, items: &mut Vec<String>) {
	while items.last().is_none_or(|last| last != "done")
		&& let Poll::Ready(read) = consumer.poll_read(&kio::Waiter::noop())
	{
		items.push(item(read));
	}
}

fn drained(consumer: &mut Consumer<Wire>) -> String {
	let mut items = Vec::new();
	drain(consumer, &mut items);
	items.join(" ")
}

// ---- The rig ----

/// How a [`Rig`] sets its track and reader up.
#[derive(Clone)]
struct Setup {
	kind: Kind,
	loc: bool,
	/// Read a copy over a lite-07 session, whose ordered reader waits for a group the feed still owes,
	/// as a player's does, and gives it up by its budget. A locally produced track owes a start only
	/// while a fill handler could still create it, and its reader then waits on that handler rather
	/// than the budget.
	received: bool,
	/// What happens before the subscription.
	before: String,
	subscription: Subscription,
	playout: Option<Playout>,
	delay: Option<Delay>,
	/// The consumer's own max delay, with the transport handing over every group, so that only the
	/// consumer skips. Both enforce one budget normally, which saves bandwidth.
	skips: Option<Duration>,
	max_buffer: Option<usize>,
	newest: bool,
	unpaced: bool,
	floor: Option<u64>,
}

/// A local track of `kind` read under `subscription`.
fn local(kind: Kind, subscription: impl Into<Subscription>) -> Setup {
	Setup {
		kind,
		loc: false,
		received: false,
		before: String::new(),
		subscription: subscription.into(),
		playout: None,
		delay: None,
		skips: None,
		max_buffer: None,
		newest: false,
		unpaced: false,
		floor: None,
	}
}

/// The same, read as a received copy.
fn received(kind: Kind, subscription: impl Into<Subscription>) -> Setup {
	Setup {
		received: true,
		..local(kind, subscription)
	}
}

/// A local track whose consumer alone skips, at `max`.
fn skipping(max: u64) -> Setup {
	Setup {
		skips: Some(ms(max)),
		..local(Kind::Data, Subscription::default())
	}
}

fn delay(min: impl Into<Option<u64>>, max: impl Into<Option<u64>>) -> Delay {
	Delay {
		min: min.into().map(ms),
		max: max.into().map(ms),
	}
}

impl Setup {
	fn before(self, before: impl Into<String>) -> Self {
		Self {
			before: before.into(),
			..self
		}
	}

	/// Read as a [`Playout`] of `delay` and `warmup` ms does.
	fn playing(self, delay: Delay, warmup: u64) -> Self {
		let playout = Playout::new(delay, ms(warmup));
		Self {
			subscription: playout.subscription(self.subscription),
			playout: Some(playout),
			..self
		}
	}

	fn delayed(self, delay: Delay) -> Self {
		Self {
			delay: Some(delay),
			..self
		}
	}

	fn buffering(self, max_buffer: usize) -> Self {
		Self {
			max_buffer: Some(max_buffer),
			..self
		}
	}

	fn consumer(&self, track: moq_net::track::Subscriber) -> Consumer<Wire> {
		let wire = self.wire();
		let control = track.control();
		let mut consumer = match self.playout {
			Some(playout) => playout.consumer(track, wire),
			None => Consumer::new(track, wire),
		};
		if let Some(delay) = self.delay {
			consumer.set_delay(delay);
		}
		if let Some(max) = self.skips {
			consumer = consumer.skipping_at(Delay::default().with_max(max));
			control.update(live(ms(30_000))).unwrap();
		}
		if let Some(max_buffer) = self.max_buffer {
			consumer.set_max_buffer(max_buffer);
		}
		if self.newest {
			consumer = consumer.live();
		}
		if self.unpaced {
			consumer = consumer.unpaced();
		}
		match self.floor {
			Some(floor) => consumer.floored(floor),
			None => consumer,
		}
	}

	fn wire(&self) -> Wire {
		match self.loc {
			true => Wire::loc(self.kind),
			false => Wire::legacy(self.kind),
		}
	}
}

/// A track that a script writes and reads, step by step:
///
/// - `g0,20,10`: append a finished group of frames at those ms, skipping every start before it.
/// - `c0`: create one through a fill handler, which leaves the starts around it owed. `f0` declares
///   the starts since the newest group skipped first, and `l0` lost.
/// - `o0,20` and `O0`: the same as `g` and `c`, left open. `+0:40` writes more to the group at 0 ms,
///   `.0` finishes it and `!0` aborts it.
/// - `i0`: append a group whose first frame is still in flight, which `>0` lands.
/// - `v0`: evict the group at 0 ms from the cache.
/// - `s0-20` and `x0-20`: no group starts between those, or those that did were lost. `s-20` starts
///   from zero itself.
/// - `~50`: 50 ms pass.
/// - `r`: read one item. `wait50`: the next item takes 50 ms to come.
/// - `full`: leave the reader room for nothing past another group's handle.
/// - `end`: finish the track. `drop`: drop it unfinished.
///
/// A frame ends with `e` for an endpoint marker, `z` for a data frame of no bytes, `b` for a 4 KiB
/// one and `x` for a malformed object.
struct Rig {
	setup: Setup,
	track: Option<moq_net::track::Producer>,
	requests: Option<moq_net::track::Requests>,
	open: BTreeMap<u64, Lazy>,
	in_flight: BTreeMap<u64, (moq_net::frame::Producer, Bytes)>,
	reader: Option<Consumer<Wire>>,
	/// Whether the reader was told the track's end.
	done: bool,
	_session: Option<(moq_net::origin::Route, Link)>,
}

impl Rig {
	/// Set up as `setup` says, holding a fill handler if `script` needs one.
	async fn new(setup: &Setup, script: &str) -> Self {
		let info = hang::container::track_info(match setup.kind {
			Kind::Video => hang::catalog::PRIORITY.video,
			_ => hang::catalog::PRIORITY.audio,
		});
		let session = match setup.received {
			true => {
				let (publisher, subscriber) = (origin(), origin());
				let link = Link::new(&publisher, &subscriber).await;
				let route = publisher
					.route("room", moq_net::origin::RouteOptions::hidden())
					.unwrap();
				Some((route, link, subscriber))
			}
			false => None,
		};
		let broadcast = match &session {
			Some((route, ..)) => route.broadcast().clone(),
			None => moq_net::broadcast::Info::new().produce(),
		};
		let track = broadcast.create_track("data", info).unwrap();
		let fills = |script: &str| {
			let mut tokens = script.split_whitespace();
			tokens.any(|token| token != "full" && token.starts_with(['c', 'f', 'l', 'O', 's', 'x']))
		};
		let mut rig = Self {
			setup: setup.clone(),
			requests: (fills(script) || fills(&setup.before)).then(|| track.requests()),
			track: Some(track),
			open: BTreeMap::new(),
			in_flight: BTreeMap::new(),
			reader: None,
			done: false,
			_session: None,
		};
		let nothing = rig.run(&setup.before).await;
		assert!(nothing.is_empty());
		let subscriber = match session {
			Some((route, link, subscriber)) => {
				route.announce().unwrap();
				let mut remote = subscriber.consume().follow("room", None).unwrap();
				let remote = remote.available().await.unwrap().unwrap();
				rig._session = Some((route, link));
				let track = remote.track("data").unwrap();
				track.subscribe(setup.subscription.clone()).await.unwrap()
			}
			None => rig.track().subscribe(setup.subscription.clone()),
		};
		rig.reader = Some(setup.consumer(subscriber));
		rig.carried().await;
		rig
	}

	fn track(&self) -> &moq_net::track::Producer {
		self.track.as_ref().expect("the track is live")
	}

	fn requests(&self) -> &moq_net::track::Requests {
		self.requests.as_ref().expect("a fill handler")
	}

	fn reader(&mut self) -> &mut Consumer<Wire> {
		self.reader.as_mut().expect("a reader")
	}

	/// Let the session carry what was written, or just yield.
	async fn carried(&self) {
		match self.setup.received {
			true => carried().await,
			false => tokio::task::yield_now().await,
		}
	}

	/// Write `frames` to `group`, returning when the first is.
	fn write(&self, group: &mut Lazy, frames: &str) -> u64 {
		let mut first = None;
		for (k, frame) in frames.split(',').enumerate() {
			let digits = frame.trim_end_matches(|suffix: char| suffix.is_ascii_alphabetic());
			let at = micros(digits);
			first.get_or_insert(at);
			let latest = group.writer().latest();
			let stamp = latest.filter(|latest| *latest > ts(at)).unwrap_or(ts(at));
			let payload = match &frame[digits.len()..] {
				"" => MEDIA,
				"b" => Bytes::from(vec![0; 4096]),
				"x" => {
					group.write_frame(stamp, Bytes::from_static(&[0x80])).unwrap();
					continue;
				}
				// A data marker is an object of no bytes at all.
				"e" if matches!(self.setup.kind, Kind::Data) => {
					group.write_frame(stamp, Bytes::new()).unwrap();
					continue;
				}
				"e" | "z" => Bytes::new(),
				suffix => panic!("no such frame: {suffix}"),
			};
			let frame = Frame {
				keyframe: k == 0,
				..media(at, payload)
			};
			self.setup.wire().write(&mut group.writer(), &[frame]).unwrap();
		}
		first.expect("a frame")
	}

	/// The keys strictly between `from` and `to`, given in ms, or from zero itself.
	fn between(range: &str) -> std::ops::Range<u64> {
		let (from, to) = range.split_once('-').expect("a range");
		let from = if from.is_empty() { 0 } else { micros(from) + 1 };
		from..micros(to)
	}

	/// Run the steps of `script`, returning what they read.
	async fn run(&mut self, script: &str) -> Vec<String> {
		let mut items = Vec::new();
		for token in script.split_whitespace() {
			if let Some(within) = token.strip_prefix("wait") {
				let since = kio::clock::now();
				let read = kio::clock::timeout(ms(60_000), self.reader().read()).await;
				items.push(item(read.unwrap_or_else(|_| panic!("{token}: nothing came"))));
				assert_eq!(since.elapsed(), ms(within.parse().unwrap()), "{token}");
				continue;
			}
			match token {
				"r" => {
					let Poll::Ready(read) = self.reader().poll_read(&kio::Waiter::noop()) else {
						panic!("nothing to read");
					};
					items.push(item(read));
				}
				"full" => {
					let room = std::mem::size_of::<GroupBuffer<Wire>>() + 1;
					let reader = self.reader();
					reader.set_max_buffer(reader.buffered_bytes() + room);
				}
				"end" => drop(self.track().clone().finish().unwrap()),
				"drop" => drop(self.track.take()),
				_ => self.step(token.split_at(1)).await,
			}
			self.carried().await;
		}
		items
	}

	async fn step(&mut self, (step, rest): (&str, &str)) {
		match step {
			"g" | "o" => {
				let mut group = Lazy::new(self.track());
				let key = self.write(&mut group, rest);
				self.open.insert(key, group);
			}
			"c" | "O" | "f" | "l" => {
				let first = rest.split(',').next().unwrap();
				let first = micros(first.trim_end_matches(|suffix: char| suffix.is_ascii_alphabetic()));
				let from = self.track().largest().map_or(0, |largest| largest.group + 1);
				match step {
					"f" if from < first => self.requests().skip_groups(from..first),
					"l" if from < first => self.requests().drop_groups(from..first).unwrap(),
					_ => {}
				}
				let mut group = Lazy::creating(self.track(), self.requests());
				let key = self.write(&mut group, rest);
				self.open.insert(key, group);
			}
			"+" => {
				let (key, frames) = rest.split_once(':').expect("a group");
				let mut group = self.open.remove(&micros(key)).expect("an open group");
				self.write(&mut group, frames);
				self.open.insert(micros(key), group);
			}
			"i" => {
				let mut data = bytes::BytesMut::new();
				let timestamp = ts(micros(rest));
				let frame = hang::container::Frame {
					timestamp,
					payload: MEDIA,
				};
				frame.encode(&mut data).unwrap();
				let size = data.len() as u64;
				let frame = self.track().append_frame(moq_net::frame::Info { timestamp, size });
				self.in_flight.insert(micros(rest), (frame.unwrap(), data.freeze()));
			}
			">" => {
				let (mut frame, data) = self.in_flight.remove(&micros(rest)).expect("a frame in flight");
				frame.write(data).unwrap();
				let group = Lazy::landed(self.track(), frame.finish().unwrap());
				self.open.insert(micros(rest), group);
			}
			"!" => match self.in_flight.remove(&micros(rest)) {
				Some((frame, _)) => frame.abort(),
				None => self.open.remove(&micros(rest)).expect("an open group").abort(),
			},
			"v" => self.track().evict(micros(rest)),
			"s" => self.requests().skip_groups(Self::between(rest)),
			"x" => self.requests().drop_groups(Self::between(rest)).unwrap(),
			"~" => kio::clock::sleep(ms(rest.parse().unwrap())).await,
			"." => {}
			_ => panic!("no such step: {step}{rest}"),
		}
		if matches!(step, "g" | "c" | "f" | "l" | ".") {
			let key = rest.split(',').next().unwrap();
			let key = micros(key.trim_end_matches(|suffix: char| suffix.is_ascii_alphabetic()));
			let _finished = self.open.remove(&key).expect("an open group").finish().unwrap();
		}
	}

	/// Run `script`, reading all there is before each `=>` and after what follows it.
	async fn play(setup: &Setup, script: &str) -> String {
		let mut rig = Self::new(setup, script).await;
		let mut played = Vec::new();
		for step in script.split('|') {
			let ops = step.split("=>").next().unwrap().trim();
			let mut items = rig.run(ops).await;
			if !rig.done {
				drain(rig.reader(), &mut items);
			}
			rig.done |= items.last().is_some_and(|last| last == "done");
			played.push(format!("{ops} => {}", items.join(" ")).trim().to_string());
		}
		played.join(" | ")
	}
}

/// Run each case's script and compare what every step reads: `steps => items | steps => items`.
async fn check(cases: impl IntoIterator<Item = (impl Into<String>, Setup, impl Into<String>)>) {
	let mut wrong = Vec::new();
	for (case, setup, script) in cases {
		let (case, script) = (case.into(), script.into());
		let expected: Vec<_> = script.split('|').map(str::trim).collect();
		let played = Rig::play(&setup, &script).await;
		if played != expected.join(" | ") {
			wrong.push(format!("{case}:\n  want {}\n  read {played}", expected.join(" | ")));
		}
	}
	assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

// ---- Scripts ----

#[kio::test]
async fn groups_are_read_in_order() {
	let audio = || local(Kind::Audio, live(ms(10_000)));
	let video = || local(Kind::Video, live(ms(500)));
	let data = || local(Kind::Data, live(ms(500)));
	#[rustfmt::skip]
	check([
		("the first group nothing superseded reads at once", data(), "o0 => 0"),
		("as does history, superseded or not", local(Kind::Data, Range::from(Start::Time(0))), "o0 g200 => 0"),
		("a mid-stream join starts at the group served", data(), "g3000 => 3000 | end => done"),
		("an unbounded one too", local(Kind::Data, Subscription::default()), "g5000 => 5000"),
		("a group is waited for however later ones land", data(),
			"o0 r s0-30 s30-60 c60 c30 end => 0 | ~10 .0 => 30 60 done"),
		("and whatever lands meanwhile", audio(), "o0 r g100 => 0 | ~20 g200 => | ~20 .0 end => 100 200 done"),
		("a group whose first frame lost the race too", data(), "i0 g100 => | ~50 => | >0 .0 end => 0 100 done"),
		("though the track finished", data(), "i0 g100 end => | ~50 => | >0 .0 => 0 100 done"),
		("the track finishes while read", data(), "g0 => 0 | ~20 g30 => 30 | ~20 end => done"),
		("B-frames stay in decode order", local(Kind::Data, live(ms(110))), "o0,66,33 r r r g100 end => 0 66 33 | .0 => 100 done"),
		("leading pictures may present before the keyframe", local(Kind::Data, Subscription::default()),
			"g0,33 => 0 33 | g66,50 end => 66 50 done"),
		// The track refuses a group whose first frame rewinds, but not a later frame that does.
		("but not before the previous group", local(Kind::Data, Subscription::default()),
			"g100 => 100 | g133,0 end => 133 rewind done"),
		("a gap between two ranges is never read, so it is not waited for",
			local(Kind::Data, Subscription::default().with_ranges([
				Range::from(Start::Time(0)).with_end(0),
				Range::from(Start::Time(1_000_000)).with_end(1_000_000),
			])), "g0 g500 g1000 => 0 gap0+1000 1000 done"),
		("a group that dies before its first frame leaves nothing", data(), "i0 !0 g30 end => 30 done"),
		("or before it was read", data(), "o0 !0 g30 end => 30 done"),
		("a finished group evicted mid-read keeps what it holds", data(), "g0,10 g30 end r v0 => 0 10 30 done"),
		("the groups here drain before the track's error", data(), "g0,10 drop => 0 10 error done"),

		// An empty payload times the frame before it, and is no media.
		("duration markers are not surfaced", video(), "g0,16e,33,50e end => 0 33 done"),
		("nor do many stall", video(), "g0,1e,2e,3e,4e g100 end => 0 100 done"),
		("nor in LOC", Setup { loc: true, ..video() }, "g0,33e end => 0 done"),
		("nor is a video group's last an end", video(), "g0,32.999e g33,65.999e end => 0 33 done"),
		// A marker opening an audio group, or alone in a data one, declares that content stops.
		("a marker group declares an end", audio(), "g0 g10e g1000 end => 0 end10 1000 done"),
		("read though nothing comes before or after", audio(), "g1000e => end1000"),
		("an audio terminal ends before its final packets", audio(), "g0,20 g50e,40 end => 0 20 end50 40 done"),
		("an endpoint looked ahead to outlives its group's abort", audio(),
			"o0 => 0 | o20e => | !20 => | .0 end => end20 done"),
		// It has no timestamp there, so it ends at the furthest point read, and means nothing before it.
		("a data marker is an end at the edge", local(Kind::Data, Range::from(Start::Time(0))),
			"g0e g5 g10z g20e g1000 end => 5 10 end10 1000 done"),
		("alone in its group", local(Kind::Data, Range::from(Start::Time(0))), "g0 g10e,10e end => 0 error done"),
		("not ahead of a frame", local(Kind::Data, Range::from(Start::Time(0))), "g0 g10e,10 end => 0 error done"),
		("nor after one", local(Kind::Data, Range::from(Start::Time(0))), "g0 g10,10e end => 0 10 error done"),
	])
	.await;
}

#[kio::test]
async fn what_was_lost_reads_as_a_gap() {
	let audio = || local(Kind::Audio, live(ms(10_000)));
	let video = || local(Kind::Video, all());
	#[rustfmt::skip]
	check([
		// Nothing was read before the join, so it is no gap. Legacy carries no duration, so a hole starts
		// at the last frame read.
		("a lost run is a gap, and a marker an end", audio(),
			"g0,10 l1000,1010 f1020e f2000,2010 end => 0 10 gap10+990 1000 1010 end1020 2000 2010 done"),
		("a run declared skipped held nothing", audio(),
			"g0,10 g1000,1010 l2000,2010 end => 0 10 1000 1010 gap1010+990 2000 2010 done"),
		// It has no timestamp, so the break it declares covers nothing before it.
		("a hole before a data marker", local(Kind::Data, Range::from(Start::Time(0))),
			"g0,10 l20e end => 0 10 gap10+0 end10 done"),
		("an evicted group's tail, on a track that never finishes", local(Kind::Data, live(ms(100))),
			"o0 => 0 | g150 !0 => gap0+150 150"),

		// Video groups with nothing declared between them, as a moq-lite-06 hop delivers them.
		("an open GOP whose leading pictures meet the last group is no gap", video(),
			"l0,120,40,80 l280,160,200,240 end => 0 120 40 80 280 160 200 240 done"),
		("nor a closed one a picture past its highest", video(),
			"l0,120,40,80 l160,280,200,240 end => 0 120 40 80 160 280 200 240 done"),
		// The keyframe's second field decodes ahead of the leading pictures, so the lowest comes third. A
		// 40 ms frame among the second group's 20 ms fields allows its last picture to be one too.
		("nor field-coded ones", video(),
			"l0,20,120,140,40,60,80,100 l240,260,160,180,220 l380,400,300,320,340,360 end => \
			 0 20 120 140 40 60 80 100 240 260 160 180 220 380 400 300 320 340 360 done"),
		("a lost one is, ahead of the next keyframe", video(),
			"l0,120,40,80 l280,160,200,240 l840,720,760,800 end => \
			 0 120 40 80 280 160 200 240 gap280+560 840 720 760 800 done"),
		("a keyframe waits only for the picture that shows its group continues", video(),
			"g0,120,40,80 => 0 120 40 80 | x0-280 O280 => | +280:160 => 280 160"),
		("or for the buffer to fill, which drops only a group holding nothing", video(),
			"g0,120,40,80 => 0 120 40 80 | x0-280 O280 => | full l560 => gap120+160 280"),
		("as a group with no frame yet is", video(), "g0,40 => 0 40 | full l560 => gap40+520 560"),
	]
	.map(|(case, setup, script)| (case, setup, script.split_whitespace().collect::<Vec<_>>().join(" "))))
	.await;
}

#[kio::test]
async fn a_stalled_group_is_skipped_at_the_max_delay() {
	let zero = |kind| Setup {
		skips: None,
		..local(kind, Subscription::default()).delayed(delay(None, 0))
	};
	#[rustfmt::skip]
	check([
		("an audio skip is a gap", zero(Kind::Audio), "o0 => 0 | g1000 end => gap0+1000 1000 done"),
		("which covers a shed marker", zero(Kind::Audio), "g0 => 0 | g10e g1000 end => gap0+1000 1000 done"),
		("next to its neighbors or not", zero(Kind::Audio), "o0 => 0 | g9.999e g10 => gap0+10 10"),
		("not one only its successor passed", skipping(100), "o0 => 0 | g200 end => | .0 => 200 done"),
		("groups the budget holds between them", skipping(100),
			"o0 => 0 | g30 g60 g90 g120 g150 end => gap0+30 30 60 90 120 150 done"),
		("groups of several frames", skipping(0), "o0 => 0 | g50,55,60 g100,105,110 end => gap0+50 50 55 60 100 105 110 done"),
		("an adjacent audio group's own frames cannot evict a readable tail", Setup { kind: Kind::Audio, ..skipping(60) },
			"o0 => 0 | +0:20,40,60,80 .0 g100,120,140,160,180 => 20 40 60 80 100 120 140 160 180"),
		// What the older group could still present runs up to where the newer one begins.
		("not one a newer group raced ahead of within the budget", skipping(2_000),
			"o0,500 => 0 500 | o2500,3000 => | +0:1000 => 1000 | .0 => 2500 3000 | o5000,7000 => gap3000+2000 5000 7000"),
		("a hole past a finished group", local(Kind::Data, live(ms(100))), "g0,20 => 0 20 | g200 g320 => 200 320"),
		("near the end", skipping(100), "g0,20 r g200 end => 0 20 200 done"),
		("an open group with no frame is waited for until the budget passes it", local(Kind::Data, live(ms(500))),
			"i150 g210 => | ~50 => | g710 end => 210 710 done"),
	])
	.await;
}

/// `js/hang`'s `consumer.skips.test.ts` and `consumer.startup.test.ts` pair the backlog and the
/// superseded cases.
#[kio::test]
async fn a_join_starts_within_its_budget() {
	let group = |start: u64| {
		let frames: Vec<_> = (0..10).map(|k| (start + k * 100).to_string()).collect();
		(frames.join(","), frames.join(" "))
	};
	let backlog: Vec<_> = (0..4).map(|k| format!("g{}", group(k * 1_000).0)).collect();
	let (backlog, (fifth, read)) = (backlog.join(" "), group(4_000));
	let mut cases = vec![
		// Five one-second groups and a sixth at 5 s, under 1.5 s, start at the first group whose first
		// frame is within the budget of the newest, though nothing blocks.
		(
			"a buffered backlog",
			skipping(1_500),
			format!("{backlog} g{fifth} g5000 => {read} 5000"),
		),
		(
			"whose newest is open",
			skipping(1_500),
			format!("{backlog} g{fifth} o5000 => {read} 5000"),
		),
		// The fifth is waited for rather than skipped for a later group with data.
		(
			"a successor without frames",
			skipping(1_500),
			format!(
				"{backlog} i4000 g5000 => {} | >4000 +4000:{} .4000 => {read} 5000",
				group(3_000).1,
				&fifth[5..]
			),
		),
	];
	// One superseded before any of it was read may expire on its way, so it is held until all of it is
	// here, and passed over with no gap if its tail never comes.
	let live500 = || local(Kind::Data, live(ms(500)));
	for (case, script) in [
		("held, then aborted", "o0 c200,233 s0-200 => | !0 => 200 233"),
		("held, then finished", "o0 c200,233 s0-200 => | .0 => 0 200 233"),
		(
			"aborted before its successor settles",
			"o0 c200,233 => | !0 s0-200 => 200 233",
		),
		(
			"finished before its successor settles",
			"o0 c200,233 => | .0 s0-200 => 0 200 233",
		),
	] {
		cases.push((case, live500(), script.to_string()));
	}
	// Joining 300 ms into a 2 s GOP: a reader that paces from its first frame would play 2.3 s behind for
	// good, while an export that plays nothing out keeps the group before it, which ended in the budget.
	let gop: Vec<_> = (0..20).map(|k| (k * 100).to_string()).collect();
	let join = |read: String| format!("g{} g2000,2100,2200 => {read}2000 2100 2200", gop.join(","));
	cases.push(("a paced start", skipping(500), join(String::new())));
	let unpaced = Setup {
		unpaced: true,
		..skipping(500)
	};
	cases.push(("an unpaced start", unpaced, join(gop.join(" ") + " ")));
	check(cases).await;
}

#[tokio::test(start_paused = true)]
async fn a_hole_in_a_received_copy_waits_the_max_delay() {
	let copy = |max| received(Kind::Data, live(ms(max)));
	let playing = |min, max| copy(max).delayed(delay(min, max));
	let paused = |max| {
		let delay = Delay::default().with_min(None).with_max(ms(max));
		received(Kind::Data, delay.subscription(all()))
	};
	let mut cases = vec![
		(
			"a group that lost the race",
			copy(500),
			"f0 s0-100 s100-200 c200 => 0 | ~50 => | c100 end => 100 200 done".to_string(),
		),
		// No newer media ages it out, so the wall clock alone gives it up, and wakes the reader.
		(
			"before a marker on a paused track",
			paused(100),
			"f10 => 10 | c20e => | ~99 => | wait1 => gap10+0 end10".to_string(),
		),
		(
			"with no budget",
			paused(0),
			"f10 => 10 | c20e => gap10+0 end10".to_string(),
		),
		(
			"a filled hole gives the next a fresh budget",
			copy(100),
			"f0 => 0 | s0-10 s10-20 c20 => | ~50 f10 => 10 20 | c30e => | ~99 => | ~1 => gap20+0 end20".to_string(),
		),
		// The groups that waited behind them are a budget late too, so only the newest is read.
		(
			"holes behind a stalled source share one budget",
			copy(100),
			"f0 => 0 | c20 c40 c60 => | ~100 => gap0+60 60".to_string(),
		),
		(
			"a burst past the min delay ages nothing out",
			playing(100, 1_000),
			"f0 => 0 | s0-20 s20-40 c40,200 f300 => | ~100 => | c20 => 20 40 200 300".to_string(),
		),
		// The late group at 20 keeps the hole below it owed for a budget from its own arrival. Once that
		// expires, it and the hole past it go together, late since 40 came.
		(
			"a hole below a late group",
			copy(100),
			"f0 => 0 | c40 => | ~50 c20 => | ~50 => | ~50 => gap0+40 40".to_string(),
		),
		(
			"a hole past a late group",
			copy(100),
			"f0 s0-20 => 0 | c40 => | ~50 c20 ~50 => gap0+40 40".to_string(),
		),
		(
			"as an arrived group does, whatever the playout delay",
			received(Kind::Data, within(ms(1_000))).delayed(delay(100, 1_000)),
			"O0 => 0 | f500 ~500 => | .0 => 500 | c520 ~999 => | ~1 => gap500+20 520 \
			 | s520-600 s600-700 c700 f800 ~100 => | c600 => 600 700 800 | c900 f1900 => gap800+100 900 1900"
				.split_whitespace()
				.collect::<Vec<_>>()
				.join(" "),
		),
		// A pause's jump is not lateness: the group resuming it may land behind the one after it.
		(
			"the head after a declared end",
			received(Kind::Audio, live(ms(30_000))).delayed(delay(None, 300)),
			"f0 f60e,40 => 0 end60 40 | s60-60000 s60000-60060 c60060 ~299 => | c60000 end => 60000 60060 done"
				.to_string(),
		),
	];
	for min in [Some(0), Some(100), Some(5_000), None] {
		let delay = delay(min, 1_000);
		let setup = received(Kind::Data, delay.subscription(all()));
		let script = "f0 => 0 | c40 wait1000 => gap0+40 40".to_string();
		cases.push(("whatever the min delay", setup, script));
	}
	// The browser's resume: a tail delivered before a pause, then the backlog replayed newest first.
	let tail: String = (0..5).map(|k| format!("f{0} => {0} | ~100 => | ", k * 100)).collect();
	let replay: String = (5..15).rev().map(|k| format!("c{} ~50 ", k * 100)).collect();
	let skipped: String = (4..14).map(|k| format!("s{}-{} ", k * 100, (k + 1) * 100)).collect();
	let whole: Vec<_> = (5..15).map(|k| (k * 100).to_string()).collect();
	let resume = format!("{tail}~900 {skipped}{replay}=> {}", whole.join(" "));
	let delayed = delay(500, 2_000);
	let setup = received(Kind::Data, delayed.subscription(all()));
	cases.push(("a backlog replayed newest first", setup, resume));

	// A layer 400 ms behind across a short outage, on 100 ms frames and one-second groups. The next
	// group starts during it and lands first, as its newer stream sends first. A tail recovered within
	// the lag plays whole. One lost past the max is given up once the max passed on the wall clock since
	// the next group arrived, no sooner. `js/hang`'s `consumer.skips.test.ts` pairs the scenario on the
	// media-time bound instead.
	let lead = |upto: u64| {
		let frames = (100..=upto).step_by(100);
		let frames: String = frames.map(|at| format!("+0:{at} => {at} | ~100 => | ")).collect();
		format!("o0 => 0 | ~100 => | {frames}")
	};
	let layer = || received(Kind::Video, delay(400, 500).subscription(all()));
	cases.push((
		"a tail recovered within the lag",
		layer(),
		lead(800) + "~300 o1000,1100,1200 => | +0:900 .0 => 900 1000 1100 1200",
	));
	cases.push((
		"a tail lost past the max",
		layer(),
		lead(700)
			+ "~200 o1000 => | ~100 +1000:1100 => | ~100 +1000:1200 +0:800 => 800 | ~100 +1000:1300 => \
			   | ~100 +1000:1400 => | ~99 => | ~1 => gap800+200 1000 1100 1200 1300 1400 \
			   | +0:900 .0 +1000:1500 => 1500",
	));
	check(
		cases
			.into_iter()
			.map(|(case, setup, script)| (case, setup, script.split_whitespace().collect::<Vec<_>>().join(" "))),
	)
	.await;
}

/// Where a join starts by its min delay and warmup. `js/hang`'s `consumer.warmup.test.ts` pairs the
/// covering group.
#[tokio::test(start_paused = true)]
async fn a_join_reaches_back_by_its_min_delay_and_warmup() {
	let here = |delay, warmup| local(Kind::Video, all()).playing(delay, warmup);
	let copy = |delay, warmup| received(Kind::Video, all()).playing(delay, warmup);
	// A live join stating a deprecated `min`, which no [`Delay`] does: only the reader starts by it.
	let stated = |min| {
		Subscription::from(Range::from(Start::Live {
			min: Some(ms(min)),
			max: Some(ms(10_000)),
		}))
	};
	let mut cases = vec![
		// The publisher sends the live edge first, newest first.
		(
			"an earlier group the join is owed",
			copy(delay(500, 500), 0).before("g4800 g5000"),
			"end => 4800 5000 done".to_string(),
		),
		(
			"none, with no min or warmup",
			here(delay(0, 0), 0),
			"c5000 => 5000 | c4000 end => done".to_string(),
		),
		(
			"none, however large the max",
			here(delay(0, 10_000), 0),
			"g5000 => 5000".to_string(),
		),
		(
			"the min alone",
			copy(delay(200, 200), 0).before("g4400 g4700 g5000"),
			"end => 4700 5000 done".to_string(),
		),
		(
			"the min and the warmup",
			copy(delay(200, 200), 300).before("g4400 g4700 g5000"),
			"end => 4400 4700 5000 done".to_string(),
		),
		(
			"a min past the max, which the publisher serves nothing older than",
			copy(delay(2_000, 200), 0).before("g4400 g4700 g5000"),
			"end => 4700 5000 done".to_string(),
		),
		(
			"nothing earlier is owed",
			copy(delay(200, 200), 300).before("g5000"),
			"=> 5000".to_string(),
		),
		(
			"the newest group covers the reach",
			here(delay(500, 500), 0),
			"g5000,5500 => 5000 5500".to_string(),
		),
		(
			"a full buffer could hold nothing earlier",
			here(delay(500, 500), 0).buffering(1),
			"g5000,5100 => 5000 5100".to_string(),
		),
		(
			"a group below the reader's floor",
			Setup {
				floor: Some(5),
				..here(delay(500, 500), 0)
			},
			"g5000 => 5000".to_string(),
		),
		(
			"a covering group, kept while its warmup arrives",
			local(Kind::Audio, all()).playing(delay(0, 0), 80),
			"s4900-5000 c5000 O4900 => | ~50 => | +4900:4950 .4900 end => 4900 4950 5000 done".to_string(),
		),
		(
			"a covering group that began before the reach",
			here(delay(200, 200), 300),
			"s-4400 s4400-5000 c5000 c4400,4600,4900 => 4400 4600 4900 5000".to_string(),
		),
		(
			"the warmup widens no skip",
			here(delay(200, 200), 300),
			"g0 => 0 | g100,350 => 100 350".to_string(),
		),
		(
			"nor the headroom, past the join",
			copy(delay(200, 200), 0),
			"f0 => 0 | f100 => 100 | c300 ~199 => | ~1 => gap100+200 300".to_string(),
		),
		(
			"a held join gives a missing group up by the clock alone",
			copy(delay(100, 2_000), 0),
			"f0 => 0 | c200 wait2000 => gap0+200 200".to_string(),
		),
		(
			"history, from a time start",
			received(Kind::Video, Range::from(Start::Time(0)))
				.playing(delay(500, None), 0)
				.before("g3000 g4500 g5000"),
			"end => 3000 4500 5000 done".to_string(),
		),
		(
			"a stated min",
			local(Kind::Video, stated(200)).before("g500 g600 g700 g800 g900"),
			"end => 700 800 900 done".to_string(),
		),
		(
			"where the publisher resolved it, though the newest lands first",
			received(Kind::Video, stated(200)).before("g700 g800 g900 g1000"),
			"end => 800 900 1000 done".to_string(),
		),
		(
			"at a newest group still in flight",
			received(Kind::Video, stated(0)).before("g0 g100 g200 g300 g400 i500"),
			">500 .500 end => 500 done".to_string(),
		),
	];
	// The edge is where the reader joined, not where it first reads.
	let before: Vec<_> = (0..10).map(|k| format!("g{}", k * 100)).collect();
	let reads = |first: u64, last: u64| {
		let reads: Vec<_> = (first..=last).step_by(100).map(|at| at.to_string()).collect();
		reads.join(" ")
	};
	for (min, first) in [(0, 900), (50, 800), (150, 700), (400, 500)] {
		let setup = here(delay(min, 600), 0).before(before.join(" "));
		cases.push((
			"the group covering the min",
			setup,
			format!("g1000 => {}", reads(first, 1_000)),
		));
	}
	for (min, first) in [(None, 0), (Some(0), 900), (Some(150), 700)] {
		let delay = delay(min, None);
		let setup = local(Kind::Video, delay.subscription(all())).delayed(delay);
		let setup = setup.before(before.join(" "));
		cases.push(("a join without a limit", setup, format!("=> {}", reads(first, 900))));
	}
	// Oldest first, a group older than the min landing alone waits for the one that covers it.
	for max in [Some(10_000), None] {
		let delay = delay(150, max);
		let ascending = Range::ALL.with_order(moq_net::track::Order::Ascending);
		let setup = local(Kind::Video, delay.subscription(ascending.into())).delayed(delay);
		let script = "c0 c500 c700 => | s0-500 s500-700 wait0 => 500 700".to_string();
		cases.push(("waiting for the group that covers the min", setup, script));
	}
	check(cases).await;
}

/// A malformed object ends the reader at its place in delivery order, however early the lookahead
/// finds it and whatever became of its group since.
#[kio::test]
async fn a_malformed_object_ends_the_reader_in_order() {
	let data = || local(Kind::Data, live(ms(10_000)));
	let newest = Setup { newest: true, ..data() };
	#[rustfmt::skip]
	check([
		("after a frame", data(), "g0,0x end => 0 error done"),
		("opening the first group", data(), "g1x,2 end => error done"),
		("inside a later group", data(), "o0 => 0 | g10,10x,20 => | .0 => 10 error done"),
		("opening one", data(), "o0 => 0 | +0:10 +0:20 g1000x => 10 20 | .0 => error done"),
		("before a later rewind", data(), "o100 => 100 | g110,110x g150,50 => | .100 end => 110 error done"),
		("in a group the start discards", newest, "g1x g10 end => error done"),
		("in a group aborted since", data(), "o0 => 0 | o1000x => | !1000 +0:10 => 10 | .0 end => error done"),
		("ahead of a reset tail", data(), "o0,0x r !0 end => 0 error done"),
		("in a group a skip passes", local(Kind::Data, Range::from(Start::Time(0))).delayed(delay(None, 0)),
			"o0 g10e,10 g1000 => 0 error done"),
	])
	.await;
}

/// Past its max buffer the reader moves on from a stalled group rather than hold more.
#[kio::test]
async fn a_full_buffer_moves_past_a_stalled_group() {
	let handle = std::mem::size_of::<GroupBuffer<Wire>>();
	let pressured = || skipping(5_000).buffering(1024 + 3 * handle);
	#[rustfmt::skip]
	check([
		("whose successor has no frame", skipping(5_000).buffering(2 * handle), "o0 => 0 | g20 => gap0+20 20"),
		("with no room at all", skipping(5_000).buffering(0), "o0 => 0 | g10 => gap0+10 10"),
		("to a group that turns out malformed", pressured(),
			"o0 => 0 | s0-10 s10-20 c20b c10x => error done"),
		("to a finished marker", pressured(), "o0 => 0 | s0-10 s10-20 c20b c10e => gap0+0 end0 20"),
		// The budget runs from when the group past the hole landed, not from when it was pulled.
		("by when a hole's successor landed", skipping(500).buffering(4096),
			"g0b g10b c20e x10-20 ~1000 => 0 10 gap10+0 end10"),
		("or any group past it, in a backlog drained in order",
			skipping(500).before("g0 c50e ~900 c30e x0-30 x30-50 ~100"), "=> 0 gap0+0 end0 gap0+0 end0"),
	])
	.await;
}

// ---- Against a reference ----

/// What becomes of each group of [`random_arrivals_read_as_the_reference`].
#[derive(Clone, Debug)]
enum Fate {
	/// Its frames, and whether some land only after the group past it opened.
	Kept(&'static [u64], bool),
	Marker,
	Lost,
}

/// Whatever order groups land in, read at any point between, a consumer reads what the publisher wrote
/// in order: every frame in decode order, an end per marker, and a gap over each run it lost.
#[kio::test]
async fn random_arrivals_read_as_the_reference() {
	use proptest::prelude::*;
	use proptest::strategy::ValueTree;

	let frames = prop::sample::select(vec![&[0][..], &[0, 10], &[0, 40, 20], &[0, 60, 20, 40, 80]]);
	let fate = prop_oneof![
		5 => (frames, any::<bool>()).prop_map(|(frames, split)| Fate::Kept(frames, split)),
		1 => Just(Fate::Marker),
		2 => Just(Fate::Lost),
	];
	// Each group's fate, how many groups late it lands, and whether the reader polls after it.
	let groups = prop::collection::vec((fate, 0..5usize, any::<bool>()), 1..16);
	let mut runner = proptest::test_runner::TestRunner::deterministic();
	for _ in 0..200 {
		let groups = groups.new_tree(&mut runner).unwrap().current();
		let (mut steps, mut expected) = (Vec::new(), Vec::new());
		// The furthest point read, and whether a group was lost since.
		let (mut edge, mut lost) = (None::<u64>, false);
		for (k, (fate, late, polls)) in groups.iter().enumerate() {
			let start = k as u64 * 100;
			let mut at = 2 * (k + late);
			let mut step = |at, step: String| steps.push((at, k, step, *polls));
			step(0, format!("s{start}-{}", start + 100));
			if let Fate::Lost = fate {
				step(
					at,
					format!("x{}.999-{start}.001", start as i64 - 1).replace("x-1.999", "x"),
				);
				lost = true;
				continue;
			}
			if let Some(edge) = edge.filter(|_| lost) {
				expected.push(format!("gap{edge}+{}", start - edge));
			}
			lost = false;
			match fate {
				Fate::Kept(frames, split) => {
					let times: Vec<_> = frames.iter().map(|at| (start + at).to_string()).collect();
					step(at, format!("O{}", times[0]));
					for time in &times[1..] {
						at += usize::from(*split);
						step(at, format!("+{start}:{time}"));
					}
					step(at, format!(".{start}"));
					edge = edge.max(frames.iter().max().map(|at| start + at));
					expected.extend(times);
				}
				_ => {
					step(at, format!("c{start}e"));
					expected.push(format!("end{start}"));
					edge = Some(start);
				}
			}
		}
		// A group's own steps stay in order.
		steps.sort_by_key(|&(at, k, ..)| (at, k));
		expected.push("done".to_string());

		let script = steps.iter().map(|(_, _, step, _)| step.as_str());
		let script = script.collect::<Vec<_>>().join(" ");
		let mut rig = Rig::new(&local(Kind::Audio, all()), &script).await;
		let mut read = Vec::new();
		for (_, _, step, polls) in &steps {
			assert!(rig.run(step).await.is_empty());
			if *polls {
				drain(rig.reader(), &mut read);
			}
		}
		rig.run("end").await;
		drain(rig.reader(), &mut read);
		assert_eq!(read, expected, "{script}");
	}
}

// ---- What a script cannot say ----

#[kio::test]
async fn a_rewind_names_the_frame_and_the_floor() {
	let mut rig = Rig::new(&local(Kind::Data, Subscription::default()), "").await;
	rig.run("g100 r g200,50 r").await;
	let err = rig.reader().read().await.unwrap_err();
	assert!(matches!(
		err,
		crate::Error::TimestampRewind(TimestampRewind { timestamp, floor })
			if timestamp == ts(50_000) && floor == ts(100_000)
	));
	assert_eq!(
		err.to_string(),
		"frame timestamp 50000 µs is below the previous group's start 100000 µs"
	);
}

#[kio::test]
async fn frames_keep_their_payload_and_open_with_a_keyframe() {
	let track = track_producer();
	let mut consumer = Consumer::new(track.subscribe(live(ms(500))), Wire::legacy(Kind::Video));
	let mut group = Lazy::new(&track);
	// A leading marker does not take the first frame's place, and has no frame before it to time.
	let payloads: [&'static [u8]; 4] = [b"", &[1, 2, 3, 4, 5], b"b", b"c"];
	for (k, payload) in payloads.into_iter().enumerate() {
		let frame = media(
			20_000 + k.saturating_sub(1) as u64 * 33_333,
			Bytes::from_static(payload),
		);
		Wire::legacy(Kind::Video).write(&mut group.writer(), &[frame]).unwrap();
	}
	let _finished = group.finish().unwrap();
	let _track = track.finish().unwrap();
	for (k, payload) in payloads.into_iter().enumerate().skip(1) {
		let frame = consumer.read_frame().await.unwrap().unwrap();
		assert_eq!((&frame.payload[..], frame.keyframe), (payload, k == 1));
		assert!(frame.duration.is_none());
	}
	assert!(consumer.read_frame().await.unwrap().is_none());
}

/// An object with no bytes marks a break only on a data track: on a media one it is malformed.
#[test]
fn an_empty_object_is_a_marker_only_on_a_data_track() {
	for kind in [Kind::Data, Kind::Audio, Kind::Video] {
		let read = Wire::legacy(kind).decode(moq_net::frame::Frame::new(ts(0), Bytes::new()));
		match kind {
			Kind::Data => assert!(matches!(read, Ok(frames) if frames.is_empty())),
			_ => assert!(read.is_err(), "{kind:?}: {read:?}"),
		}
	}
}

/// A gap runs from the delivered edge to the resume point, in the resume's scale, and never past it.
#[test]
fn a_gap_spans_the_edge_to_the_resume_in_its_scale() {
	let scale = moq_net::Timescale::new(90_000).unwrap();
	let at = |value| Timestamp::new(value, scale).unwrap();
	for (edge, from, span) in [(500, at(45_000), 500), (2_000, at(90_000), 0)] {
		let Item::Gap { timestamp, duration } = gap(ms(edge), at(90_000)).unwrap() else {
			unreachable!()
		};
		assert_eq!((timestamp, duration), (from, ms(span)));
	}
}

/// Legacy frames carry no duration, so an audio reader takes each packet's from its codec. Groups then
/// run back to back even where nothing declared the starts between them skipped, as a moq-lite-06 hop
/// can't, while a lost group is still a gap.
#[kio::test]
async fn codec_durations_bridge_undeclared_runs_between_audio_groups() {
	use hang::catalog::AudioCodec;
	// Opus codes a 20 ms CELT packet per group here, and MP2 1152 samples a frame, two per group.
	let cases: [(_, &'static [u8], &[&[u64]], _); 2] = [
		(
			AudioCodec::Opus,
			&[31 << 3, 0],
			&[&[0], &[20], &[60]],
			"0 20 gap40+20 60 done",
		),
		(
			AudioCodec::Mp2,
			&[0xFF, 0xFD],
			&[&[0, 24], &[48, 72], &[144, 168]],
			"0 24 48 72 gap96+48 144 168 done",
		),
	];
	for (codec, packet, groups, expected) in cases {
		let track = track_producer();
		let config = hang::catalog::AudioConfig::new(codec, 48_000, 2);
		let mut reader = Consumer::new(track.subscribe(all()), Wire::try_from(&config).unwrap());
		let requests = track.requests();
		for times in groups {
			let from = track.largest().map_or(0, |largest| largest.group + 1);
			if from < times[0] * 1_000 {
				requests.drop_groups(from..times[0] * 1_000).unwrap();
			}
			let mut group = Lazy::creating(&track, &requests);
			for at in *times {
				let wire = Wire::try_from(&config).unwrap();
				let frame = media(at * 1_000, Bytes::from_static(packet));
				wire.write(&mut group.writer(), &[frame]).unwrap();
			}
			let _finished = group.finish().unwrap();
		}
		let _track = track.finish().unwrap();
		assert_eq!(drained(&mut reader), expected);
	}
}

// ---- Arrival and backlog ----

/// The arrival is when a frame landed, not when it was read, and a break keeps the last one.
#[kio::test]
async fn arrival_is_when_the_frame_landed() {
	let mut rig = Rig::new(&local(Kind::Data, live(ms(1_000))), "").await;
	assert_eq!(rig.reader().arrival(), None, "nothing read yet");
	let start = kio::clock::now();
	rig.run("g0 ~30 g33 ~30").await;
	for (reads, landed) in [("0", 0), ("33", 30)] {
		assert_eq!(rig.run("r").await, [reads]);
		assert_eq!(rig.reader().arrival(), Some(start.saturating_add(ms(landed))));
	}
	assert_eq!(rig.run("g66e r").await, ["end33"]);
	assert_eq!(
		rig.reader().arrival(),
		Some(start.saturating_add(ms(30))),
		"an end has no arrival of its own"
	);
}

/// What a start drops unread still reports when it landed, whether the reader discards it or the ordered
/// reader gives it up as stale and hands over only a gap.
#[kio::test]
async fn a_start_reports_the_backlog_it_drops() {
	let newest = Setup {
		newest: true,
		..local(Kind::Audio, live(ms(1_000)))
	};
	for (setup, before) in [
		(newest, "g0 ~30 g20"),
		(local(Kind::Audio, live(ms(50))), "g0 g20 ~100 g40"),
	] {
		let landed = kio::clock::now();
		let mut rig = Rig::new(&setup.before(before), "").await;
		assert_eq!(rig.run("r").await, ["20"], "{before}");
		assert_eq!(rig.reader().backlog(), Some(landed), "{before}");
	}
}

/// A gap's landing is when the latest group it gives up landed, so only a gap wholly at or below the join
/// is backlog: one reaching past it may report a group produced after the subscription.
#[tokio::test(start_paused = true)]
async fn a_gap_reaching_past_the_join_folds_no_backlog() {
	for (joined, landed) in [(20_000, 0), (40_000, 10)] {
		let setup = received(Kind::Data, delay(100, 2_000).subscription(all()));
		// Frame 0 sits at its key: a lite-07 hop carries no frame below its group's start.
		let mut rig = Rig::new(&setup, "f0.15").await;
		assert_eq!(rig.run("f0.15 r").await, ["0.15"]);
		// Where the publisher stood as the subscription began.
		rig.reader().joined = Some(joined);
		let start = kio::clock::now();
		// The groups at 20 and 40 ms wait unread until their successors landed a budget ago.
		rig.run("f20 ~10 f40 f60 ~2001 f80").await;
		let read = drained(rig.reader());
		assert!(read.ends_with("60 80") && !read.contains(" 20 "), "{read}");
		assert_eq!(
			rig.reader().backlog(),
			Some(start.saturating_add(ms(landed))),
			"joined at {joined}"
		);
	}
}

/// The join's boundary is where the publisher stood as it answered, though the groups it owes are held up
/// while the publisher moves on, or a live start waits for a frame to start on.
#[tokio::test(start_paused = true)]
async fn the_join_is_the_largest_at_the_answer() {
	let (publisher, subscriber) = (origin(), origin());
	// SETUP and the Announce Stream take the first two uni streams, so every group waits.
	let link = Link::held(&publisher, &subscriber, 2).await;
	let route = publisher
		.route("room", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let info = hang::container::track_info(hang::catalog::PRIORITY.audio);
	let track = route.broadcast().create_track("data", info).unwrap();
	route.announce().unwrap();
	let mut remote = subscriber.consume().follow("room", None).unwrap();
	let remote = remote.available().await.unwrap().unwrap();
	let write = |at| {
		let mut group = Lazy::new(&track);
		let wire = Wire::legacy(Kind::Audio);
		wire.write(&mut group.writer(), &[media(at, MEDIA)]).unwrap();
		let _finished = group.finish().unwrap();
	};
	write(0);
	let subscription = remote.track("data").unwrap().subscribe(live(ms(1_000)));
	let mut reader = Consumer::new(subscription.await.unwrap(), Wire::legacy(Kind::Audio));
	carried().await;
	assert_eq!(drained(&mut reader), "");
	write(20_000);
	write(40_000);
	link.open();
	carried().await;
	assert!(matches!(
		reader.read().await.unwrap(),
		Some(Read::Frame { group: 0, .. })
	));
	assert_eq!(reader.joined, Some(0));

	let newest = Setup {
		newest: true,
		..local(Kind::Audio, live(ms(1_000)))
	};
	let landed = kio::clock::now();
	let mut rig = Rig::new(&newest.before("i0"), "").await;
	assert_eq!(drained(rig.reader()), "");
	// Produced after the subscription began, so no backlog.
	assert_eq!(rig.run("~30 g20 g40 >0 .0 r").await, ["40"]);
	assert_eq!(rig.reader().backlog(), Some(landed));
}

// ---- Subscriptions ----

/// No min reaches the wire: a live join reaches back by its max alone, which covers the delay a player
/// states with the headroom to fetch it and its warmup, no further than the wire keeps groups at all.
#[test]
fn a_subscription_states_no_min() {
	let live = |max: Option<u64>| match max {
		Some(0) => Start::LATEST,
		max => Start::Live {
			min: None,
			max: max.map(ms),
		},
	};
	for (min, max, warmup, plain, played) in [
		(None, Some(200), 300, live(Some(200)), live(Some(500))),
		(None, Some(0), 0, live(Some(0)), live(Some(0))),
		(None, None, 300, Start::Oldest, Start::Oldest),
		(Some(0), Some(200), 0, live(Some(200)), live(Some(0))),
		(Some(0), None, 80, live(None), live(Some(80))),
		(Some(200), Some(200), 0, live(Some(200)), live(Some(700))),
		(Some(200), Some(200), 300, live(Some(200)), live(Some(1_000))),
		(Some(200), Some(5_000), 0, live(Some(5_000)), live(Some(700))),
		(Some(5_000), Some(200), 0, live(Some(200)), live(Some(700))),
		(Some(200), None, 0, live(None), live(Some(700))),
	] {
		let delay = delay(min, max);
		assert_eq!(delay.subscription(all()).ranges[0].start, plain, "{delay:?}");
		let playout = Playout::new(delay, ms(warmup));
		assert_eq!(playout.subscription(all()).ranges[0].start, played, "{playout:?}");
	}
}

/// The reader skips at the max delay alone, whatever its subscription reaches back by: neither the warmup
/// nor the track's max age, which clamps the max delay itself, takes from it. A huge warmup is capped.
#[kio::test]
async fn a_playout_skips_at_its_max_delay_alone() {
	let consumer = |delay, warmup, max_age| {
		let info = hang::container::track_info(hang::catalog::PRIORITY.audio).with_max_age(ms(max_age));
		let track = moq_net::broadcast::Info::new().produce().create_track("test", info);
		let playout = Playout::new(delay, warmup);
		let subscriber = track.unwrap().subscribe(playout.subscription(all()));
		playout.consumer(subscriber, Wire::legacy(Kind::Data))
	};
	let live = |max| Start::Live {
		min: None,
		max: Some(max),
	};
	let joined = consumer(delay(2_000, 200), ms(300), 60_000);
	assert_eq!((starts(&joined), joined.max_delay), (live(ms(1_000)), ms(200)));
	assert_eq!(consumer(delay(0, 1_000), ms(300), 1_000).max_delay, ms(1_000));
	let huge = consumer(delay(None, 200), ms(3_600_000), 60_000);
	assert_eq!((starts(&huge), huge.warmup), (live(ms(200) + DELAY_MAX), DELAY_MAX));
}

/// A join narrower than the max is held where the reader starts: widening it would ask again for what
/// the join left out, and leaving it would drop groups the max says to wait for. It joins live again once
/// the max has passed, or never without one.
#[kio::test]
async fn a_narrow_join_is_held_at_its_start_until_the_max_passes() {
	let live = |max| Start::Live { min: None, max };
	let setup = local(Kind::Video, all()).playing(delay(200, 10_000), 0);
	let mut rig = Rig::new(&setup, "").await;
	assert_eq!(starts(rig.reader()), live(Some(ms(700))));
	rig.run("g0 r").await;
	assert!(matches!(starts(rig.reader()), Start::Time(_)));
	rig.run("~9999 g9999 r").await;
	assert!(matches!(starts(rig.reader()), Start::Time(_)));
	rig.run("~1 g10000 r").await;
	assert_eq!(starts(rig.reader()), live(Some(ms(10_000))));

	// At the latest group it is held at once, whatever lands before the first read.
	for max in [Some(300), None] {
		let setup = local(Kind::Video, all()).playing(delay(0, max), 0);
		let mut rig = Rig::new(&setup.before("g0 g100"), "").await;
		assert_eq!(starts(rig.reader()), Start::Time(100_000));
		assert_eq!(rig.run("g200 g300 g400 r r r r").await, ["100", "200", "300", "400"]);
		assert_eq!(starts(rig.reader()), Start::Time(100_000));
		assert_eq!(rig.run("~301 g1000 r").await, ["1000"]);
		let held = max.map_or(Start::Time(100_000), |max| live(Some(ms(max))));
		assert_eq!(starts(rig.reader()), held);
	}
}

/// The warmup widens the subscription only until the reader has read that far: kept on, it would hold a
/// hole open, and keep a stale group, that much past the max delay for good.
#[kio::test]
async fn a_warmed_reader_drops_the_warmup_from_its_subscription() {
	let live = |max| Start::Live {
		min: None,
		max: Some(ms(max)),
	};
	let setup = local(Kind::Audio, all()).playing(delay(None, 200), 80);
	let mut rig = Rig::new(&setup, "").await;
	rig.run("g0 r g40 r").await;
	assert_eq!(starts(rig.reader()), live(280));
	rig.run("g80 r g120 r").await;
	assert_eq!(starts(rig.reader()), live(200));
	assert_eq!(rig.reader().newest(), Some(ms(120)));
	// The delay moves without bringing it back.
	rig.reader().set_delay(delay(None, 100));
	assert_eq!(starts(rig.reader()), live(100));
}

// ---- Events, demand and memory ----

/// The exporter path reads events directly: the end a group finished at follows its last frame, and an
/// error leaves it ended.
#[kio::test]
async fn the_event_reader_ends_groups_and_after_an_error() {
	let mut rig = Rig::new(&local(Kind::Video, Subscription::default()), "").await;
	rig.run("o0 r").await;
	let group = rig.open.remove(&0).unwrap();
	let _finished = group.finish_at(15_000).unwrap();
	let event = kio::wait(|waiter| rig.reader().poll_event(waiter)).await;
	assert!(matches!(event, Ok(Some(Event::FrameEnd { end, opens: false })) if end == ts(15_000)));

	let mut rig = Rig::new(&local(Kind::Data, Subscription::default()), "").await;
	rig.run("g1x,2").await;
	let event = kio::wait(|waiter| rig.reader().poll_event(waiter)).await;
	assert!(event.is_err());
	let event = kio::wait(|waiter| rig.reader().poll_event(waiter)).await;
	assert!(matches!(event, Ok(None)), "the event reader resumed after an error");
}

/// An error releases the subscription and the groups it holds, so a reader kept after it pins neither the
/// publisher's demand nor its cache.
#[kio::test]
async fn an_error_releases_the_subscription_and_its_groups() {
	let mut rig = Rig::new(&local(Kind::Data, live(ms(10_000))), "").await;
	rig.run("o1x o10").await;
	let demands = [1_000, 10_000].map(|group| rig.open[&group].demand());
	assert_eq!(drained(rig.reader()), "error done");
	assert!(!rig.track().demand().wanted(), "the ended reader still subscribes");
	for demand in demands {
		assert!(!demand.wanted(), "the ended reader still holds a group");
	}
}

/// The lookahead keeps a malformed object it already holds even when the group is evicted before it gets
/// there: the eviction is loss behind that object, not a reason to drop it.
#[kio::test]
async fn the_lookahead_keeps_a_decode_error_before_an_evicted_tail() {
	let waiter = kio::Waiter::noop();
	let wire = Wire::legacy(Kind::Data);
	let mut rig = Rig::new(&local(Kind::Data, live(ms(10_000))), "").await;
	rig.run("o0,0x,10").await;
	let group = rig.open.remove(&0).unwrap().finish().unwrap();
	// Finding the start buffers one frame; the read behind it already holds the rest.
	let mut buffer = GroupBuffer::<Wire>::new(group.consume(), Memory::new(DEFAULT_MAX_BUFFER));
	let first = buffer.poll_min_timestamp(&waiter, &wire, false);
	assert_eq!(first, Poll::Ready(Some(ts(0))));
	rig.track().evict(group.start);
	let _ = buffer.look_all(&waiter, &wire);
	assert!(buffer.fault.is_some());
}

/// A finished track may still have bytes in flight on a group already received.
#[kio::test]
async fn received_input_waits_for_group_fin_without_consuming_payload() {
	let waiter = kio::Waiter::noop();
	let mut rig = Rig::new(&local(Kind::Data, live(ms(500))), "").await;
	rig.run("g0 o20 end").await;
	assert!(rig.reader().poll_received(&waiter).is_pending());
	let decoded = rig.reader().pending.iter().any(|group| !group.is_empty());
	assert!(!decoded, "receipt must not decode payload");
	rig.run(".20").await;
	assert!(rig.reader().poll_received(&waiter).is_ready());
	assert_eq!(drained(rig.reader()), "0 20 done");
}

/// A reader that pauses while media lands resumes within its max delay of the live edge, even when
/// a full max buffer pulls only one successor at a time.
#[kio::test]
async fn a_paused_reader_resumes_within_its_max_delay() {
	// An exporter with a full jitter window takes groups in without reading them first.
	for (buffer, received) in [(0, false), (DEFAULT_MAX_BUFFER, false), (DEFAULT_MAX_BUFFER, true)] {
		let info = hang::container::track_info(hang::catalog::PRIORITY.video);
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("test", info)
			.unwrap();
		let subscriber = track.subscribe(crate::container::test_util::live(Duration::from_millis(500)));
		let mut consumer = Consumer::new(subscriber, Wire::legacy(crate::container::Kind::Video));
		consumer.set_max_buffer(buffer);
		let write = |start: u64| {
			let mut group = Lazy::new(&track);
			let frame = Frame {
				timestamp: ts(start),
				decode: None,
				payload: Bytes::from_static(b"payload"),
				keyframe: true,
				duration: None,
			};
			Wire::legacy(crate::container::Kind::Video)
				.write(&mut group.writer(), &[frame])
				.unwrap();
			group.finish_at(start + 100_000).unwrap();
		};
		write(0);
		assert_eq!(consumer.read_frame().await.unwrap().unwrap().timestamp, ts(0));
		for group in 1..=20 {
			write(group * 100_000);
		}
		let _track = track.finish().unwrap();
		if received {
			let _ = consumer.poll_received(&kio::Waiter::noop());
		}
		// Each ends where the next begins, so 1.5 s is the first to end within 500 ms of 2 s.
		assert_eq!(
			drained(&mut consumer),
			"gap100+1400 1500 1600 1700 1800 1900 2000 done",
			"max buffer {buffer}, received {received}"
		);
	}
}

/// Read one frame for every two published, then keep pace. Each group arrives fresh, but once
/// the reader falls a budget behind it must pass over one group per read until it keeps up.
#[kio::test]
async fn a_slow_reader_stays_within_its_max_delay() {
	let mut rig = Rig::new(&local(Kind::Video, live(ms(500))), "").await;
	assert_eq!(rig.run("g0 r").await, ["0"]);
	for tick in 1..=60_u64 {
		let now = tick * 100;
		rig.run(&format!("~100 g{now}")).await;
		if tick <= 40 && tick % 2 != 0 {
			continue;
		}
		let frame = rig.reader().read_frame().await.unwrap().unwrap();
		let expected = (now / 2).max(now.saturating_sub(500));
		assert_eq!(frame.timestamp, ts(expected * 1_000), "at {now} ms");
	}
	assert_eq!(drained(rig.reader()), "5600 5700 5800 5900 6000");
}

#[kio::test]
async fn a_slow_reader_finishes_the_started_group_before_shedding() {
	let video = || local(Kind::Video, live(ms(100)));
	#[rustfmt::skip]
	check([
		("by media time", video(), "g0,10,20,30 r g100 r g200 r g300 r end => 0 10 20 30 gap30+170 200 300 done"),
		("through markers", video(), "g0,10 r g100 g200e g210e g300 g400 end => 0 10 gap10+290 300 400 done"),
		("by wall time", video(), "g0,10 r g100 g200 r ~100 g210 end => 0 10 gap10+190 200 210 done"),
		("paced replay without another arrival", video(), "g0,10 r g100 g200 r ~100 end => 0 10 100 200 done"),
		("an audio drain after its end", local(Kind::Audio, live(ms(100))),
			"g0e,10 r g100 g200 end => end0 10 100 200 done"),
		("a decode error survives", video(), "g0,10,20,30 r g100x r g200 r g300 r end => 0 10 20 30 error done"),
		("a rewind survives", video(), "g100,110,120,130 r g200,50 r g300 r g400 r end => 100 110 120 130 rewind done"),
	])
	.await;
}

/// A paused payload reader must not retain metadata for cache entries that were evicted.
#[kio::test]
async fn receiving_under_backpressure_releases_aborted_group_handles() {
	let waiter = kio::Waiter::noop();
	let mut rig = Rig::new(&local(Kind::Data, Subscription::default()), "").await;
	for at in (0..256).map(|k| k * 20) {
		rig.run(&format!("o{at}")).await;
		assert!(rig.reader().poll_received(&waiter).is_pending());
		rig.run(&format!("!{at}")).await;
	}
	let _ = rig.reader().poll_received(&waiter);
	// Doubling compaction bounds metadata by twice the cursor's one retained gap.
	let held = rig.reader().pending.len();
	assert!(held <= 2, "retained {held} aborted group handles");
}

/// A track that finished is drained once only its stop marker, duration markers and end are left, though
/// the groups were still queued in the subscription when the check began.
#[kio::test]
async fn drained_is_the_end_already_reached() {
	let markers: Vec<_> = (1..=6).map(|k| format!("{}e", k * 33)).collect();
	let markers = format!("g0,{} end r", markers.join(","));
	for (case, kind, script, left) in [
		("a live track", Kind::Audio, "", false),
		("a queued stop marker", Kind::Audio, "g1e end", true),
		("the end, read", Kind::Audio, "g1e end r r", true),
		("a frame left to read", Kind::Audio, "g0 end", false),
		("duration markers past the frame read", Kind::Video, &markers, true),
	] {
		let mut rig = Rig::new(&local(kind, all()), script).await;
		rig.run(script).await;
		assert_eq!(rig.reader.take().unwrap().drained(), left, "{case}");
	}
}

/// A data track's marker before any frame has no end to report, so it reads as a group end alone. A
/// publisher streaming those, a new group landing as each one is read, never keeps a stopped reader's last
/// look going, as it would a loop of reads that skips them.
#[kio::test]
async fn drained_ignores_the_groups_arriving_while_it_looks() {
	/// A data format whose every marker read is followed by the publisher's next one.
	struct Streaming {
		track: moq_net::track::Producer,
		made: std::rc::Rc<std::cell::Cell<u32>>,
	}

	impl ContainerTrait for Streaming {
		type Error = crate::Error;

		fn write(&self, group: &mut crate::container::Writer<'_>, frames: &[Frame]) -> Result<(), Self::Error> {
			Wire::legacy(Kind::Data).write(group, frames)
		}

		fn decode(&self, frame: moq_net::frame::Frame) -> Result<Vec<Frame>, Self::Error> {
			// Bounded so a regression fails the test rather than hanging it.
			if self.made.get() < 10_000 {
				self.made.set(self.made.get() + 1);
				let mut group = Lazy::new(&self.track);
				let at = ts(u64::from(self.made.get()) * 1_000);
				group.write_frame(at, Bytes::new()).unwrap();
				let _finished = group.finish().unwrap();
			}
			Wire::legacy(Kind::Data).decode(frame)
		}
	}

	let track = track_producer();
	let made = std::rc::Rc::new(std::cell::Cell::new(0));
	let format = Streaming {
		track: track.clone(),
		made: made.clone(),
	};
	let consumer = Consumer::new(track.subscribe(all()), format);
	let mut first = Lazy::new(&track);
	first.write_frame(ts(0), Bytes::new()).unwrap();
	let _finished = first.finish().unwrap();
	assert!(!consumer.drained(), "the track has not ended");
	assert!(made.get() < 100, "followed the publisher through {} groups", made.get());
}

/// Read every item, checking after each that the consumer holds about the max buffer at most: past it, one
/// more wire frame and the groups the cursor still needs.
async fn read_bounded(rig: &mut Rig, max_buffer: usize) -> Vec<String> {
	let slack = 4 * std::mem::size_of::<GroupBuffer<Wire>>() + 1024;
	let mut items = Vec::new();
	while items.last().is_none_or(|last| last != "done") {
		let read = kio::clock::timeout(ms(5_000), rig.reader().read()).await;
		items.push(item(read.expect("nothing came")));
		let used = rig.reader().buffered_bytes();
		assert!(used <= max_buffer + slack, "holding {used} past {max_buffer} bytes");
	}
	items
}

/// However a publisher packs what follows a stalled group, reading ahead stops at the max buffer, the rest
/// waits in the transport's cache, and playback still reaches the live edge.
#[kio::test]
async fn reading_ahead_stays_within_the_max_buffer() {
	// Frames of one timestamp have no span, so the age budget never skips the group they queue behind.
	let mut rig = Rig::new(&skipping(5_000).buffering(4_096), "").await;
	rig.run("o0 r").await;
	rig.run(&format!("g{} end", ["10"; 2_000].join(","))).await;
	let read = read_bounded(&mut rig, 4_096).await;
	assert_eq!(read[0], "gap0+10", "the stalled group's tail is lost");
	assert_eq!(read.iter().filter(|item| *item == "10").count(), 2_000);

	// Many groups fill it with their overhead, and those below the cursor by then are dropped as old.
	let setup = local(Kind::Data, live(ms(100))).buffering(8_192);
	let mut rig = Rig::new(&setup, "").await;
	rig.run("o0").await;
	for at in 1..=500 {
		rig.run(&format!("g{at}")).await;
	}
	rig.run("end").await;
	let read = read_bounded(&mut rig, 8_192).await;
	assert!(read.ends_with(&["500".to_string(), "done".to_string()]), "{read:?}");
	assert!(read.len() < 501, "nothing was skipped: {}", read.len());

	// Endpoint markers count too, rather than being read past in search of a frame.
	let setup = local(Kind::Video, live(ms(30_000))).buffering(1_024);
	let mut rig = Rig::new(&setup, "").await;
	rig.run("o0 r").await;
	rig.run(&format!("g{},20 end", ["10e"; 2_000].join(","))).await;
	let read = read_bounded(&mut rig, 1_024).await;
	assert!(read.ends_with(&["20".to_string(), "done".to_string()]), "{read:?}");
}

/// A decoded payload is a view of its wire frame, which stays allocated while the view is held, so a view
/// that leaves out most of its wire frame is copied out: what holds the frame after the reader, such as an
/// export's jitter buffer, retains only its payload. Here each is 1 byte behind a large LOC property block.
#[kio::test]
async fn a_small_view_of_a_large_wire_frame_is_copied_out() {
	const PADDING: usize = 60_000;

	// A QUIC varint, which is all LOC's framing needs.
	fn varint(buf: &mut Vec<u8>, value: usize) {
		match value {
			0..64 => buf.push(value as u8),
			64..16_384 => buf.extend_from_slice(&(value as u16 | 0x4000).to_be_bytes()),
			_ => buf.extend_from_slice(&(value as u32 | 0x8000_0000).to_be_bytes()),
		}
	}

	let track = track_producer();
	let mut consumer = Consumer::new(track.subscribe(live(ms(30_000))), Wire::loc(Kind::Data));
	let mut padded = Lazy::new(&track);
	for at in (0..8).map(|k| k * 1_000) {
		// An unknown video-config property (0x0d) padding the frame, then the timestamp (0x10).
		let mut props = Vec::new();
		varint(&mut props, 0x0d);
		varint(&mut props, PADDING);
		props.resize(props.len() + PADDING, 0);
		varint(&mut props, 0x10 - 0x0d);
		varint(&mut props, at);
		let mut wire = Vec::new();
		varint(&mut wire, props.len());
		wire.extend_from_slice(&props);
		wire.push(0xAD);
		padded.write_frame(ts(at as u64), wire).unwrap();
	}
	let _finished = padded.finish().unwrap();
	for at in 0..8 {
		let frame = consumer.read_frame().await.unwrap().unwrap();
		assert_eq!((frame.timestamp, &frame.payload[..]), (ts(at * 1_000), &[0xAD][..]));
		// The group still holds its wire frames, so a view of one would share it.
		assert!(frame.payload.is_unique(), "the payload still shares its wire frame");
	}
}

// ---- Durations ----

/// Round-trips each sample's duration on the wire, as CMAF does, without a real init segment: a frame is
/// `[duration_us: u64 LE]` at its transport timestamp.
struct DurationWire;

impl ContainerTrait for DurationWire {
	type Error = crate::Error;

	fn write(&self, group: &mut crate::container::Writer<'_>, frames: &[Frame]) -> Result<(), Self::Error> {
		for frame in frames {
			group.write_frame(frame.timestamp, frame.payload.clone())?;
		}
		Ok(())
	}

	fn decode(&self, frame: moq_net::frame::Frame) -> Result<Vec<Frame>, Self::Error> {
		let duration = u64::from_le_bytes(frame.payload[..].try_into().expect("a duration"));
		Ok(vec![Frame {
			timestamp: frame.timestamp,
			decode: None,
			payload: frame.payload,
			keyframe: false,
			duration: Some(ts(duration)),
		}])
	}
}

/// A stalled group whose frame covers up to the next group's start is skipped at once, however large the
/// max delay. One whose frame ends short of it is waited for, and its late frame still read.
#[kio::test]
async fn a_duration_reaching_the_next_group_ends_a_stalled_one() {
	for (lasts, finished, reads) in [
		(33_000, true, &[0, 33_000][..]),
		(33_000, false, &[0, 33_000]),
		(10_000, false, &[0, 20_000, 33_000]),
	] {
		let track = track_producer();
		let mut consumer = Consumer::new(track.subscribe(live(ms(10_000))), DurationWire);
		let write = |group: &mut Lazy, at, lasts: u64| {
			let lasts = Bytes::from(lasts.to_le_bytes().to_vec());
			group.write_frame(ts(at), lasts).unwrap();
		};
		let [mut stalled, mut next] = [Lazy::new(&track), Lazy::new(&track)];
		write(&mut stalled, 0, lasts);
		write(&mut next, 33_000, 33_000);
		let _next = next.finish().unwrap();
		let _track = track.finish().unwrap();
		let mut stalled = Some(stalled);
		if finished {
			let _stalled = stalled.take().unwrap().finish().unwrap();
		}
		let mut read = Vec::new();
		loop {
			match consumer.poll_read(&kio::Waiter::noop()) {
				Poll::Ready(Ok(Some(Read::Frame { frame, .. }))) => read.push(frame.timestamp),
				Poll::Ready(Ok(None)) => break,
				Poll::Pending => {
					let mut late = stalled.take().expect("only the stalled group is waited for");
					write(&mut late, 20_000, 10_000);
					let _late = late.finish().unwrap();
				}
				other => panic!("{other:?}"),
			}
		}
		assert_eq!(read, reads.iter().map(|at| ts(*at)).collect::<Vec<_>>());
	}
}

// ---- Resuming across routes ----

#[tokio::test(start_paused = true)]
async fn truncated_resumed_group_skips_to_the_next_clean_group() {
	// One publisher identity behind every route, so each may resume the others.
	let identity = moq_net::Identity::random();
	let origin = crate::source::produce_origin();
	let route = |cost: u64| {
		moq_net::origin::RouteOptions::hidden()
			.with_identity(identity.clone(), 0)
			.with_cost(cost)
	};
	let first = origin.route("live", route(5)).unwrap();
	let info = hang::container::track_info(hang::catalog::PRIORITY.video);
	let first_track = first.broadcast().create_track("video", info.clone()).unwrap();
	first.announce().unwrap();
	let broadcast = origin.consume().request("live", None).await.unwrap();
	let track = broadcast
		.track("video")
		.unwrap()
		.subscribe(within(ms(2_000)))
		.await
		.unwrap();
	let format = Wire::legacy(Kind::Data);
	let mut consumer = Consumer::new(track, Wire::legacy(Kind::Data));

	let mut open = Lazy::new(&first_track);
	format.write(&mut open.writer(), &[media(0, MEDIA)]).unwrap();

	// Each cheaper route takes over beyond group 0 without holding its continuation,
	// while the first route stays up but silent. They carry the same broadcast, so each
	// holds every group from 1 on. The open group is given up once the track runs a
	// full budget past it.
	let mut sources = Vec::new();
	for sequence in 1..=4 {
		let source = origin.route("live", route(5 - sequence)).unwrap();
		let track = source.broadcast().create_track("video", info.clone()).unwrap();
		source.announce().unwrap();
		let mut demand = track.demand();
		while !demand.wanted_changed().await.unwrap() {}
		if sequence == 1 {
			assert_eq!(consumer.read_frame().await.unwrap().unwrap().timestamp, ts(0));
		}
		for sequence in 1..=sequence {
			let mut group = Lazy::new(&track);
			format
				.write(&mut group.writer(), &[media(sequence * 1_000_000, MEDIA)])
				.unwrap();
			let _finished = group.finish().unwrap();
		}
		sources.push((source, track));
	}

	let waiter = kio::Waiter::noop();

	// The aborted group 0 says it was cut, then skips straight to its successor; a short
	// clean group emits GroupEnd.
	assert!(
		matches!(consumer.poll_event(&waiter), Poll::Ready(Ok(Some(Event::Cut { .. })))),
		"the cut is said before the successor"
	);
	let event = consumer.poll_event(&waiter);
	let Poll::Ready(Ok(Some(Event::Frame { frame, .. }))) = event else {
		panic!(
			"expected a successor frame, current={}; pending={}",
			consumer.current,
			event.is_pending()
		);
	};
	assert_eq!(frame.timestamp, ts(1_000_000));
	assert!(frame.keyframe);
	assert_eq!(consumer.current, 1_000_000);
	// Once the front settles on the newest route, whose info may still be in flight: a
	// short close waits to see whether that route holds more.
	assert!(
		matches!(
			kio::wait(|waiter| consumer.poll_event(waiter)).await,
			Ok(Some(Event::GroupEnd))
		),
		"the complete successor still emits its clean boundary"
	);
	assert_eq!(consumer.read_frame().await.unwrap().unwrap().timestamp, ts(2_000_000));
}

/// A reader has caught up once it read up to the publisher's largest, or nothing of that is to come.
#[tokio::test(start_paused = true)]
async fn caught_up_is_the_largest_read_or_lost() {
	let track = track_producer();
	let waiter = kio::Waiter::noop();
	let mut reader = Consumer::new(track.subscribe(all()), Wire::legacy(Kind::Audio));
	assert_eq!(drained(&mut reader), "");
	assert!(reader.caught_up(&waiter), "no group yet");

	let write = |group: &mut Lazy, at| {
		let wire = Wire::legacy(Kind::Audio);
		wire.write(&mut group.writer(), &[media(at, MEDIA)]).unwrap();
	};
	let mut open = Lazy::new(&track);
	write(&mut open, 0);
	assert!(!reader.caught_up(&waiter), "a frame unread");
	drained(&mut reader);
	assert!(reader.caught_up(&waiter), "an open group read to its live edge");
	write(&mut open, 10_000);
	assert!(!reader.caught_up(&waiter), "another frame of it");
	drained(&mut reader);
	open.finish().unwrap();
	drained(&mut reader);
	assert!(reader.caught_up(&waiter), "a finished group");

	let mut lost = Lazy::new(&track);
	write(&mut lost, 20_000);
	assert!(!reader.caught_up(&waiter), "a group unread");
	lost.abort();
	drained(&mut reader);
	assert!(reader.caught_up(&waiter), "a group that never will be");
}
