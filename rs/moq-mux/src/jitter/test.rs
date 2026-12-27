//! The buffer driven by scripted frames, whose release times are exact, and by synthetic arrival
//! traces, whose every run [`play`] checks the same invariants on.

use super::*;

const DELAY: Duration = Duration::from_millis(100);

fn secs(secs: f64) -> Duration {
	Duration::from_secs_f64(secs)
}

fn ms(ms: u64) -> Duration {
	Duration::from_millis(ms)
}

fn decode(ms: u64) -> Decode {
	Decode::from_nanos(i128::from(ms) * 1_000_000)
}

fn arrival<T>(arrived: Instant, at: u64, item: T) -> Arrival<T> {
	Arrival {
		arrived,
		read: arrived,
		deadline_floor: None,
		decode: decode(at),
		restart: 0,
		sync: true,
		leading: false,
		bytes: 0,
		delivered: Delivered::default(),
		item,
	}
}

/// The same frame, read after its source restarted its timeline `restart` times.
fn after<T>(restart: u64, arrival: Arrival<T>) -> Arrival<T> {
	Arrival { restart, ..arrival }
}

/// Every frame due by now, in order, with its generation. Panics on a poll error.
fn released<T>(buffer: &mut Buffer<u16, T>) -> Vec<(T, u64)> {
	let mut out = Vec::new();
	while let Poll::Ready(next) = buffer.poll_next(&kio::Waiter::noop()) {
		let ready = next.expect("no poll error");
		out.push((ready.item, ready.generation));
	}
	out
}

/// Every frame due by now, in order.
fn due<T>(buffer: &mut Buffer<u16, T>) -> Vec<T> {
	released(buffer).into_iter().map(|(item, _)| item).collect()
}

/// The acquiring publisher's next frame that is due.
fn preview<T>(buffer: &mut Buffer<u16, T>) -> Ready<u16, T> {
	let Poll::Ready(Ok(ready)) = buffer.poll_pending(&kio::Waiter::noop()) else {
		panic!("the replacement is ready");
	};
	ready
}

fn full<T>(buffer: &mut Buffer<u16, T>, track: u16) -> bool {
	buffer.full(&track, &kio::Waiter::noop())
}

// ---- The driver ----

/// A frame [`play`] sends.
struct Sent {
	arrived: Instant,
	track: u16,
	/// Its place on the source's timeline before any step, in seconds.
	slot: f64,
	decode: Decode,
	restart: u64,
	sync: bool,
	leading: bool,
	delivered: Delivered,
}

/// A frame that went out.
struct Out {
	track: u16,
	decode: Decode,
	generation: u64,
	/// When it went out, and how long after it arrived it was due, in seconds.
	at: Instant,
	held: f64,
}

/// What [`play`] saw.
pub(super) struct Run {
	start: Instant,
	/// Why the export failed, and the slot of the last frame read by then.
	err: Option<(f64, Error)>,
	out: Vec<Out>,
	/// Whether the source kept each track in decode order between restarts, as [`Arrival`] asks.
	ordered: bool,
	pushed: u64,
	dropped: u64,
	trimmed: u64,
	/// What the last push did.
	last: Option<Push>,
	/// The source's rate measured as each frame arrived, in ppm, with when that was, in seconds.
	rates: Vec<(f64, f64)>,
	/// The clock's rate off ours at the end, in ppm.
	clock: f64,
	/// Whether any track was ever suspected of a lag.
	suspected: bool,
	out_of_tolerance: u64,
	margin: Option<f64>,
	offset: Option<f64>,
}

/// Feed `frames` through `buffer` as they arrive, polling whenever something falls due as the
/// caller's timer would, until the export fails or the source closes and everything drained.
///
/// Whatever the arrivals, the output never runs ahead of its deadlines, backwards in decode time or
/// back to an earlier generation, the clock keeps to what 13818-1 allows, and every frame read
/// either goes out or is counted.
fn play(mut buffer: Buffer<u16, Instant>, frames: Vec<Sent>) -> Run {
	let start = kio::clock::now();
	let clock = kio::clock::Deadlines::new(start);
	let _entered = clock.enter();
	let mut run = Run {
		start,
		err: None,
		out: Vec::new(),
		ordered: true,
		pushed: 0,
		dropped: 0,
		trimmed: 0,
		last: None,
		rates: Vec::new(),
		clock: 0.0,
		suspected: false,
		out_of_tolerance: 0,
		margin: None,
		offset: None,
	};
	let mut slot = 0.0;
	let mut steered: Option<Clock> = None;
	let mut read = BTreeMap::new();
	let mut frames = frames.into_iter().peekable();
	while let Some(arrived) = frames.peek().map(|frame| frame.arrived) {
		while let Some(due) = buffer.next_deadline().filter(|due| *due < arrived)
			&& run.err.is_none()
		{
			clock.advance(due.max(clock.now()));
			run.take(&mut buffer, slot);
		}
		clock.advance(arrived.max(clock.now()));
		// Frames that arrive together are read together.
		while run.err.is_none()
			&& let Some(frame) = frames.next_if(|frame| frame.arrived == arrived)
		{
			slot = frame.slot;
			let last = read.insert(frame.track, (frame.restart, frame.decode));
			run.ordered &= last.is_none_or(|last| last <= (frame.restart, frame.decode));
			let pushed = buffer.push(
				frame.track,
				Arrival {
					decode: frame.decode,
					restart: frame.restart,
					sync: frame.sync,
					leading: frame.leading,
					delivered: frame.delivered,
					..arrival(arrived, 0, arrived)
				},
			);
			match pushed {
				Ok(push) => run.last = Some(push),
				Err(err) => run.err = Some((slot, err)),
			}
			run.pushed += 1;
			run.suspected |= !buffer.steer.suspect.is_empty();
			if let Some(rate) = buffer.drift() {
				run.rates.push((since(start, arrived) as f64 / 1e9, rate * 1e6));
			}
			if let Some(now) = buffer.clock {
				assert!(now.drift.abs() <= MAX_DRIFT, "{slot} s: drift {}", now.drift);
				if let Some(last) = steered.replace(now).filter(|last| last.generation == now.generation) {
					let elapsed = (now.base.as_nanos() - last.base.as_nanos()) as f64 / 1e9;
					let slewed = (now.drift - last.drift).abs();
					assert!(
						slewed <= MAX_SLEW * elapsed.max(0.0) * (1.0 + 1e-9),
						"{slot} s: slewed {slewed} in {elapsed} s"
					);
				}
			}
		}
		run.take(&mut buffer, slot);
		if run.err.is_some() {
			break;
		}
	}
	while let Some(due) = buffer.next_deadline()
		&& run.err.is_none()
	{
		clock.advance(due.max(clock.now()));
		run.take(&mut buffer, slot);
	}
	run.dropped = buffer.dropped();
	run.trimmed = buffer.trimmed();
	run.clock = buffer.clock.map_or(0.0, |clock| clock.drift * 1e6);
	run.out_of_tolerance = buffer.out_of_tolerance();
	run.margin = buffer.margin();
	run.offset = buffer.offset();
	if run.err.is_none() {
		assert_eq!(
			run.out.len() as u64 + run.dropped + run.trimmed,
			run.pushed,
			"every frame goes out or is counted"
		);
	}
	run
}

impl Run {
	/// Let go of every frame due by now.
	fn take(&mut self, buffer: &mut Buffer<u16, Instant>, slot: f64) {
		while self.err.is_none()
			&& let Poll::Ready(next) = buffer.poll_next(&kio::Waiter::noop())
		{
			let ready = match next {
				Ok(ready) => ready,
				Err(err) => {
					self.err = Some((slot, err));
					return;
				}
			};
			let at = kio::clock::now();
			// A zero delay holds nothing.
			assert!(
				buffer.delay.is_zero() || at >= ready.deadline,
				"{slot} s: went out before its deadline"
			);
			if let Some(last) = self.out.last() {
				assert!(
					last.generation <= ready.generation,
					"{slot} s: a generation went out after the next"
				);
			}
			let last = self.out.iter().rev().take(256).find(|out| out.track == ready.track);
			if let Some(last) = last.filter(|last| self.ordered && last.generation == ready.generation) {
				assert!(last.decode <= ready.decode, "{slot} s: went out of decode order");
			}
			self.out.push(Out {
				track: ready.track,
				decode: ready.decode,
				generation: ready.generation,
				at,
				held: since(ready.item, ready.deadline) as f64 / 1e9,
			});
		}
	}

	/// The export neither failed nor lost more than `dropped` frames, and ended on `generation`.
	#[track_caller]
	pub(super) fn carried_on(&self, case: &str, generation: u64, dropped: u64) {
		assert!(self.err.is_none(), "{case}: {:?}", self.err);
		assert!(self.dropped <= dropped, "{case}: {} dropped", self.dropped);
		assert_eq!(self.last, Some(Push::Queued), "{case}: still dropping at the end");
		assert_eq!(self.out.last().map(|out| out.generation), Some(generation), "{case}");
	}

	/// It failed as drift on a slot in `within`.
	#[track_caller]
	fn drifted(&self, case: &str, within: std::ops::Range<f64>) {
		let Some((at, Error::Drift { .. })) = &self.err else {
			panic!("{case}: {:?}, {} dropped", self.err, self.dropped);
		};
		assert!(within.contains(at), "{case}: failed {at} s in");
	}

	/// It failed as a lag on a slot in `within`.
	#[track_caller]
	fn lagged(&self, case: &str, within: std::ops::Range<f64>) {
		let Some((at, Error::Lag)) = &self.err else {
			panic!("{case}: {:?}, {} dropped", self.err, self.dropped);
		};
		assert!(within.contains(at), "{case}: failed {at} s in");
	}

	/// The furthest the source's rate measured from `from` seconds on was off `ppm`.
	fn off(&self, ppm: f64, from: f64) -> f64 {
		let rates = self.rates.iter().filter(|(at, _)| *at >= from);
		rates.map(|(_, rate)| (rate - ppm).abs()).fold(0.0, f64::max)
	}

	/// The rate measured at the end was `ppm`, within `by`.
	#[track_caller]
	fn measured(&self, case: &str, ppm: f64, by: f64) {
		let (_, rate) = self.rates.last().expect("a measurement");
		assert!((rate - ppm).abs() < by, "{case}: measured {rate} ppm");
	}

	/// What went out as [`script`] writes it: `at:` before the frames that went out at `at` ms, each
	/// with a `'` per generation.
	fn script(&self) -> String {
		let mut script = Vec::new();
		let mut last = None;
		for out in &self.out {
			let at = (since(self.start, out.at) as f64 / 1e6).round() as u64;
			let stamp = match last.replace(at) == Some(at) {
				true => String::new(),
				false => format!("{at}:"),
			};
			let track = TRACKS.as_bytes()[usize::from(out.track) - 1] as char;
			let marks = "'".repeat(out.generation as usize);
			script.push(format!("{stamp}{track}{}{marks}", out.decode.as_nanos() / 1_000_000));
		}
		script.join(" ")
	}
}

/// The letters of tracks 1 to 3 in a [`script`].
const TRACKS: &str = "vad";

/// Play the frames of `input`: `at:` sets when the ones after it arrive, in ms, and each is its
/// track's letter and its decode time in ms, then a `'` per restart its source made by then, and `-`
/// when it is no sync frame or `<` when it is a leading picture.
fn script(mut buffer: Buffer<u16, Instant>, expect: &str, input: &str) -> Run {
	let track = |letter: char| TRACKS.find(letter).expect("a track") as u16 + 1;
	buffer.expect(expect.chars().map(track));
	let start = kio::clock::now();
	let mut at = 0;
	let frames = input.split_whitespace().map(|token| {
		let frame = token.rsplit_once(':').map_or(token, |(stamp, frame)| {
			at = stamp.parse().expect("an arrival");
			frame
		});
		let digits = frame[1..].trim_end_matches(['\'', '-', '<']);
		let marks = &frame[1 + digits.len()..];
		Sent {
			arrived: start.saturating_add(ms(at)),
			track: track(frame.chars().next().expect("a track")),
			slot: at as f64 / 1e3,
			decode: decode(digits.parse().expect("a decode time")),
			restart: marks.matches('\'').count() as u64,
			sync: !marks.contains(['-', '<']),
			leading: marks.contains('<'),
			delivered: Delivered::default(),
		}
	});
	let frames = frames.collect();
	play(buffer, frames)
}

/// How many frames of a kind `count` tracks send in `secs` at the default 10 fps.
const fn frames(count: u64, secs: u64) -> u64 {
	count * secs * 10
}

/// A synthetic source and the path from it, in seconds. Each frame is sent as it decodes, `lag`
/// later on its way, and decodes `step` past its slot, for a source that moves its timeline.
pub(super) struct Trace<'a> {
	delay: f64,
	secs: f64,
	fps: f64,
	/// How much slower than ours the source's clock runs.
	ppm: f64,
	tracks: &'static [u16],
	/// Whether each frame has up to 8 ms of jitter, moving every steering step.
	jitter: bool,
	lag: Box<dyn Fn(u16, f64) -> f64 + 'a>,
	step: Box<dyn Fn(u16, f64) -> f64 + 'a>,
	sends: Box<dyn Fn(u16, f64) -> bool + 'a>,
	mark: Box<dyn Fn(u16, f64) -> (bool, bool, u64) + 'a>,
}

/// `secs` of two tracks at 10 fps, every frame opening a group, through a buffer holding `delay`.
pub(super) fn trace<'a>(delay: f64, secs: f64) -> Trace<'a> {
	Trace {
		delay,
		secs,
		fps: 10.0,
		ppm: 0.0,
		tracks: &[1, 2],
		jitter: true,
		lag: Box::new(|_, _| 0.0),
		step: Box::new(|_, _| 0.0),
		sends: Box::new(|_, _| true),
		mark: Box::new(|_, _| (true, false, 0)),
	}
}

impl<'a> Trace<'a> {
	pub(super) fn fps(self, fps: f64) -> Self {
		Self { fps, ..self }
	}

	fn ppm(self, ppm: f64) -> Self {
		Self { ppm, ..self }
	}

	fn tracks(self, tracks: &'static [u16]) -> Self {
		Self { tracks, ..self }
	}

	fn smooth(self) -> Self {
		Self { jitter: false, ..self }
	}

	/// How late each track's frame sent at a time reaches us, though never before the one ahead of it.
	pub(super) fn lag(self, lag: impl Fn(u16, f64) -> f64 + 'a) -> Self {
		Self {
			lag: Box::new(lag),
			..self
		}
	}

	fn step(self, step: impl Fn(u16, f64) -> f64 + 'a) -> Self {
		Self {
			step: Box::new(step),
			..self
		}
	}

	/// Whether each track sends its frame at a time at all.
	fn sends(self, sends: impl Fn(u16, f64) -> bool + 'a) -> Self {
		Self {
			sends: Box::new(sends),
			..self
		}
	}

	/// Whether each frame opens an upstream group, being its sync frame, whether the upstream skipped
	/// media before it, and how often the source restarted its timeline by then.
	fn mark(self, mark: impl Fn(u16, f64) -> (bool, bool, u64) + 'a) -> Self {
		Self {
			mark: Box::new(mark),
			..self
		}
	}

	pub(super) fn run(&self) -> Run {
		let start = kio::clock::now();
		let mut frames = Vec::new();
		for &track in self.tracks {
			let mut last = start;
			for k in 0..(self.secs * self.fps) as u64 {
				let slot = k as f64 / self.fps;
				let sent = slot * (1.0 + self.ppm * 1e-6);
				if !(self.sends)(track, sent) {
					continue;
				}
				let jitter = match self.jitter {
					true => ((slot / 2.0) as u64 * 3 % 5) as f64 * 0.002,
					false => 0.0,
				};
				// A track sent ahead still reaches nobody before the source started.
				let at = (sent + (self.lag)(track, sent) + jitter).max(0.0);
				last = last.max(start.saturating_add(secs(at)));
				let (opens, gap, restart) = (self.mark)(track, slot);
				frames.push(Sent {
					arrived: last,
					track,
					slot,
					decode: Decode::from_nanos(((slot + (self.step)(track, slot)) * 1e9).round() as i128),
					restart,
					sync: opens,
					leading: false,
					delivered: Delivered { opens, gap },
				});
			}
		}
		frames.sort_by_key(|frame| frame.arrived);
		let mut buffer = Buffer::new(secs(self.delay));
		buffer.expect(self.tracks.iter().copied());
		play(buffer, frames)
	}
}

/// `before` until `at`, then `then` of the time since.
fn from(at: f64, sent: f64, then: impl Fn(f64) -> f64) -> f64 {
	if sent >= at { then(sent - at) } else { 0.0 }
}

// ---- Exact release schedules ----

#[kio::test]
async fn frames_go_out_a_delay_after_they_decode() {
	// Why, whether the clock anchors on the first frame, the tracks an acquisition waits for, what
	// arrives, what goes out, and how many frames are dropped and trimmed.
	#[rustfmt::skip]
	let cases = [
		("the decode order rules across tracks, and a tie goes to the lower one", true, "",
			"0:v0 v40 30:a20 a40", "100:v0 120:a20 140:v40 a40", (0, 0)),
		("a late frame drops its track's until a sync frame", true, "",
			"0:v0 a0 200:v40- v200- v240 a180", "100:v0 a0 280:a180 340:v240", (2, 0)),
		("a resumed sync frame loses its leading frames, and the next keeps them", true, "",
			"0:v0 200:v40- v200 v240< v280- v320 v360<", "100:v0 300:v200 380:v280 420:v320 460:v360", (2, 0)),
		// Before anything went out there is nothing to keep in step with, unless frames would decode
		// out of order on one clock.
		("a forward restart before the first release keeps one clock", true, "",
			"0:v0 a900 5:v900' v940' a940", "100:v0 1000:v900 a900 1040:v940 a940", (0, 0)),
		("so does one while the clock is acquired", false, "", "0:v0 v40'", "60:v0 100:v40", (0, 0)),
		("a regression before the first release opens a clock", true, "", "0:v80 v40'", "100:v80 v40'", (0, 0)),
		("so does one while acquiring", false, "", "0:v80 v40' v60'", "100:v80 v40' 120:v60'", (0, 0)),
		("and one while re-acquiring", false, "",
			"0:v0 400:v5000' v4000''", "100:v0 500:v5000' v4000''", (0, 0)),
		("every track joins a new generation, whether or not it saw the restart", true, "",
			"0:v0 a0 d0 1000:v5000' 1010:a5000 d5000' a5020", "100:v0 a0 d0 1100:v5000' a5000' d5000' 1120:a5020'", (0, 0)),
		("one sent behind joins the acquisition, whose clock leaves it the delay", false, "va",
			"0:v0 a0 1000:v5000' 1050:a5000 1070:a5020", "100:v0 a0 1150:v5000' a5000' 1170:a5020'", (0, 0)),
		("a track unheard since the restart keeps the lead measured before it", false, "va",
			"0:v300 a0 1000:v5000' 1300:a5000'", "100:a0 400:v300 1400:v5000' a5000'", (0, 0)),
		("the new clock follows the deadlines queued on the old one", false, "va",
			"0:v300 a0 150:v400 v5000' a5000'", "100:a0 400:v300 500:v400 v5000' a5000'", (0, 0)),
		("generations go out in turn, though the new clock puts a frame earlier", true, "",
			"0:v0 v40 a20 110:v5000' a4900 a5020", "100:v0 120:a20 140:v40 a4900' 210:v5000' 230:a5020'", (0, 0)),
		("a frame of the old timeline is late on the new, though it decodes ahead", false, "v",
			"0:v10000 d10000 1000:v20000' 1110:d10040 d20040", "100:v10000 d10000 1100:v20000' 1140:d20040'", (1, 0)),
		("or behind", false, "v",
			"0:v10000 d10000 1000:v0' 1110:d10040 d40", "100:v10000 d10000 1100:v0' 1140:d40'", (1, 0)),
		("a skip whose timeline carried on keeps the clock and drops what it made late", false, "",
			"0:a0 350:a200 a300", "100:a0 400:a300", (1, 0)),
		("a skip that leaps past the delay opens a generation", false, "",
			"0:a0 110:a5000", "100:a0 210:a5000'", (0, 0)),
		("a frame a little fresher after a skip does not", false, "a",
			"0:a0 1000:a1020", "100:a0 1120:a1020", (0, 0)),
		("a joiner anchors on its freshest frame and trims what that makes late", false, "",
			"0:v0 v40- v80- v120- v160- v200- 40:v240 v280-", "140:v240 180:v280", (0, 6)),
		("on the track sent latest, so that one keeps the delay", false, "va",
			"0:v300 20:a20", "120:a20 400:v300", (0, 0)),
		("waiting two delays at most for a silent track", false, "va", "0:v0", "200:v0", (0, 0)),
		("and no longer than a held frame is due", false, "", "0:v0 v60-", "40:v0 100:v60", (0, 0)),
		("a start group its source cut short goes out ahead of the hole", false, "",
			"0:v0 40:v40- 120:v120", "100:v0 140:v40 220:v120", (0, 0)),
	];
	let mut wrong = Vec::new();
	for (case, replay, expect, input, out, counted) in cases {
		let buffer = Buffer::new(DELAY);
		let run = script(if replay { buffer.replay() } else { buffer }, expect, input);
		assert!(run.err.is_none(), "{case}: {:?}", run.err);
		let went = (run.script(), (run.dropped, run.trimmed));
		if went != (out.to_string(), counted) {
			wrong.push(format!("{case}: {went:?}, not {out:?} {counted:?}"));
		}
	}
	assert!(wrong.is_empty(), "{wrong:#?}");
	// A zero delay holds nothing: frames read together go out in decode order, however late.
	let run = script(Buffer::new(Duration::ZERO), "", "0:v0 v40 a20 1000:a40");
	assert_eq!(run.script(), "0:v0 a20 v40 1000:a40");
}

/// The keyframe a joiner holds while the export starts is read early and passes, while the rest of
/// its group, read later, is older than the delay. The keyframe goes with them, rather than out
/// alone ahead of a hole.
#[kio::test]
async fn a_join_drops_its_group_whole() {
	let mut buffer = Buffer::new(DELAY);
	buffer.push(1, arrival(kio::clock::now(), 0, "v0")).unwrap();
	kio::clock::sleep(ms(250)).await;
	for (at, sync, item) in [(40, false, "v40"), (80, false, "v80"), (400, true, "v400")] {
		let frame = arrival(kio::clock::now(), at, item);
		buffer.push(1, Arrival { sync, ..frame }).unwrap();
	}
	kio::clock::sleep(secs(1.0)).await;
	assert_eq!(due(&mut buffer), ["v400"]);
	assert_eq!((buffer.dropped(), buffer.trimmed()), (0, 3));
}

/// Arrival before the deadline does not rescue an acquisition frame read after it.
/// Reading exactly at the deadline still keeps it.
#[kio::test]
async fn acquisition_drops_timely_arrivals_only_when_read_past_their_deadline() {
	for at in [99, 100, 101] {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY);
		kio::clock::sleep(DELAY).await;
		let read = kio::clock::now();
		let cached = arrival(start, at, "cached");
		buffer.push(1, Arrival { read, ..cached }).unwrap();
		// This freshest frame puts the cached frame's deadline at start + `at` ms.
		buffer.push(1, arrival(read, 200, "fresh")).unwrap();
		kio::clock::sleep(DELAY).await;
		let kept = at >= 100;
		let expected: &[_] = if kept { &["cached", "fresh"] } else { &["fresh"] };
		assert_eq!(due(&mut buffer), expected, "due at {at} ms, read at 100 ms");
		assert_eq!((buffer.dropped(), buffer.trimmed()), (0, u64::from(!kept)));
	}
}

/// A shed drops what is due before the cut and resumes the track at its next sync frame
/// already queued, losing that frame's leading frames too, as a late frame would.
#[kio::test]
async fn a_shed_resumes_at_the_next_queued_sync_frame() {
	let start = kio::clock::now();
	let mut buffer = Buffer::new(DELAY).replay();
	let push = |buffer: &mut Buffer<u16, u64>, at, sync, leading| {
		let frame = arrival(start, at, at);
		let pushed = buffer.push(1, Arrival { sync, leading, ..frame }).unwrap();
		assert_eq!(pushed, Push::Queued);
	};
	push(&mut buffer, 0, true, false);
	kio::clock::sleep(DELAY).await;
	assert_eq!(due(&mut buffer), [0]);
	for (at, sync, leading) in [
		(40, false, false),
		(80, false, false),
		(120, true, false),
		(160, false, true),
		(200, false, false),
		(240, true, false),
		(280, false, true),
	] {
		push(&mut buffer, at, sync, leading);
	}
	buffer.shed(start.saturating_add(ms(200)));
	assert_eq!(buffer.dropped(), 3, "two stale frames and a leading one");
	kio::clock::sleep(secs(1.0)).await;
	assert_eq!(due(&mut buffer), [120, 200, 240, 280]);
}

/// Decode times run below zero, and where the timeline's zero lies moves no deadline.
#[kio::test]
async fn moving_media_zero_preserves_acquisition_and_deadlines() {
	let start = kio::clock::now();
	for replay in [false, true] {
		let [mut negative, mut positive] = [0, 1_000_000_000].map(|offset| {
			let mut buffer = Buffer::new(DELAY);
			if replay {
				buffer = buffer.replay();
			}
			buffer.expect([1, 2]);
			for (key, nanos, item) in [(2, 0, "audio"), (1, -22_223, "video"), (1, -11_112, "next")] {
				let decode = Decode::from_nanos(nanos + offset);
				let frame = arrival(start, 0, item);
				buffer.push(key, Arrival { decode, ..frame }).unwrap();
			}
			buffer
		});
		kio::clock::sleep(2 * DELAY).await;
		assert_eq!(due(&mut negative), ["video", "next", "audio"]);
		assert_eq!(due(&mut positive), ["video", "next", "audio"]);
		for nanos in [-22_223, -11_112, 0, 11_111] {
			let at = negative.at(0, Decode::from_nanos(nanos));
			assert!(at.is_some());
			assert_eq!(at, positive.at(0, Decode::from_nanos(nanos + 1_000_000_000)));
		}
	}
}

/// Frames of one decode time go out by track, even when a steering step between their
/// pushes put their deadlines a nanosecond apart: the order is the media's, not the
/// moment each was read.
#[kio::test]
async fn a_steering_step_does_not_reorder_a_tie() {
	let start = kio::clock::now();
	let mut buffers = [[1, 2], [2, 1]].map(|[first, second]| {
		let mut buffer = Buffer::new(DELAY).replay();
		buffer.push(first, arrival(start, 100, first)).unwrap();
		let clock = buffer.clock.as_mut().unwrap();
		clock.anchor = clock.anchor.saturating_add(Duration::from_nanos(1));
		buffer.push(second, arrival(start, 100, second)).unwrap();
		buffer
	});
	kio::clock::sleep(secs(1.0)).await;
	for buffer in &mut buffers {
		assert_eq!(due(buffer), [1, 2]);
	}
}

// ---- Arrival traces ----

/// A source whose clock runs off ours by up to the 30 ppm 13818-1 allows loses no frame
/// over a day, and settles at its rate. Within it the freshest frames are held the delay to
/// 10 ms once converged; at the limit the clock cannot run past the source's to win back
/// what reaching its rate under the slew limit cost, 30 ppm squared over twice the slew
/// (162 ms), so it holds there.
#[kio::test]
async fn the_clock_follows_a_drifting_source_for_a_day() {
	for (ppm, bound) in [(30.0, 0.170), (-30.0, 0.170), (25.0, 0.010), (-25.0, 0.010)] {
		let day = trace(0.5, 24.0 * 3_600.0).tracks(&[1]).fps(0.5).ppm(ppm).smooth();
		let run = day.run();
		let case = format!("{ppm} ppm");
		run.carried_on(&case, 0, 0);
		run.measured(&case, -ppm, 0.1);
		assert_eq!(run.out_of_tolerance, 0, "{case}");
		assert!(
			(run.clock - ppm).abs() < 0.5,
			"{case}: the clock settled at {}",
			run.clock
		);
		let settled = &run.out[run.out.len() * 2 / 3..];
		let worst = settled.iter().map(|out| (out.held - 0.5).abs()).fold(0.0, f64::max);
		assert!(worst <= bound, "{case}: held {worst} s off the delay");
		// One track queued nowhere: every frame's spare is its slack, the delay and the offset.
		let (margin, offset) = (run.margin.expect("a margin"), run.offset.expect("an offset"));
		assert!(offset.abs() <= bound, "{case}: offset {offset} s");
		assert!(
			(margin - 0.5 - offset).abs() < 0.001,
			"{case}: margin {margin} s, offset {offset} s"
		);
	}
}

/// A source further off than the clock may follow is counted, and fails once it has used
/// half the delay, before any frame goes late, though the clock has not reached its limit.
#[kio::test]
async fn a_source_past_the_drift_limit_fails() {
	for ppm in [40.0, -40.0, 400.0, -400.0] {
		let run = trace(0.5, 6.0 * 3_600.0).tracks(&[1]).fps(0.5).ppm(ppm).smooth().run();
		let case = format!("{ppm} ppm");
		run.drifted(&case, 0.0..f64::INFINITY);
		assert!(run.out_of_tolerance > 0, "{case}: not counted");
		assert_eq!(run.dropped, 0, "{case}");
		let off = run.out.last().unwrap().held - 0.5;
		assert!(
			(0.24..0.26).contains(&off.abs()),
			"{case}: failed {off} s off the delay"
		);
	}
}

/// What moves the arrivals of a source within the limit without its clock moving, moves neither
/// the rate measured nor the clock.
#[kio::test]
async fn latency_does_not_read_as_drift() {
	for ppm in [20.0, -20.0] {
		let source = |secs| trace(0.5, secs).fps(2.0).ppm(ppm).smooth();

		// Four minutes of queueing: less than half the window.
		let spell = 1_500.0..1_740.0;
		let run = source(2_400.0)
			.tracks(&[1])
			.lag(|_, sent| if spell.contains(&sent) { 0.2 } else { 0.0 })
			.run();
		run.carried_on("a spell of queueing", 0, 0);
		assert!(run.off(-ppm, RATE_WINDOW) < 0.01, "a spell of queueing moved the rate");

		// The track sent latest wanders with how full its encoder's buffer is, so the rate is
		// measured on the steady one, though that has the spell.
		let run = source(2_400.0)
			.lag(|track, sent| match track {
				1 => 0.2 - 0.1 * (sent * std::f64::consts::TAU / 900.0).cos(),
				_ if spell.contains(&sent) => 0.2,
				_ => 0.0,
			})
			.run();
		run.carried_on("a wandering track", 0, 0);
		assert_eq!(run.out_of_tolerance, 0);
		let off = run.off(-ppm, RATE_WINDOW + 60.0);
		assert!(off < 0.5, "a wandering track moved the rate {off} ppm");

		// The first frames reached us late, so the clock was anchored late, and the first floors, a few
		// ms apart over two seconds, measure a rate far past the limit.
		for phase in [0, 3] {
			trace(0.5, 600.0)
				.tracks(&[1])
				.ppm(ppm)
				.smooth()
				.lag(|_, sent| {
					let jitter = ((sent / 2.0) as u64 * 3 + phase) % 5;
					jitter as f64 * 0.002 + if sent < 1.0 { 0.45 } else { 0.0 }
				})
				.run()
				.carried_on("a late start", 0, 0);
		}
	}

	// Closing a late start is the clock's own steering, not what the rate cost: hours later a rise in
	// latency long enough to move the measured rate past the limit does not fail.
	let rise = 14_000.0..14_600.0;
	let run = trace(0.5, 16_000.0).tracks(&[1]).fps(2.0).smooth();
	run.lag(|_, sent| match sent {
		..1.0 => 0.45,
		_ if rise.contains(&sent) => 0.04,
		_ => 0.0,
	})
	.run()
	.carried_on("a rise after a late start", 0, 0);

	// The track sent latest stops, its last frames queued longer or not: the floors are still
	// measured against its lead.
	for queued in [0.0, 0.4] {
		let run = trace(0.5, 300.0)
			.smooth()
			.sends(|track, sent| track == 1 || sent < 60.0);
		run.lag(|track, sent| match track {
			1 => 0.0,
			_ if sent < 56.0 => 0.7,
			_ => 0.7 + queued,
		})
		.run()
		.carried_on("the track sent latest stopping", 0, 0);
	}

	// Frequent spikes at a short delay leave the floors closing.
	let spiky = trace(0.2, 600.0).ppm(25.0);
	let run = spiky.lag(|_, sent| if sent % 1.5 < 0.1 { 0.08 } else { 0.0 }).run();
	run.carried_on("spikes", 0, 0);
	run.measured("spikes", -25.0, 2.0);

	// Each group sent whole once encoded, as fMP4 with a fragment per GOP, is the source's steady
	// arrival, not a step.
	for (gop, ppm) in [(1.0, 25.0), (1.5, -25.0)] {
		let rate = 1.0 + ppm * 1e-6;
		let bursts = trace(2.0, RATE_WINDOW * 1.5).ppm(ppm);
		let run = bursts
			.lag(|_, sent| ((sent / rate / gop).floor() + 1.0) * gop * rate - sent)
			.run();
		run.carried_on("bursts", 0, 0);
		run.measured("bursts", -ppm, 1.0);
	}
}

/// Latency that moves by under half the delay while the export starts, queueing that builds or a
/// backlog that drains, never fails or drops a frame, on one track or on `just test ts --full`'s
/// shape: video sent up to 0.65 s ahead, wandering, beside two audio tracks sent as they decode.
#[kio::test]
async fn start_up_latency_never_fails() {
	for tracks in [&[1][..], &[1, 2, 3]] {
		for draining in [false, true] {
			for ramp in [5.0, 20.0] {
				for start in [0.0, 6.0] {
					let run = trace(0.9, start + ramp + 60.0).tracks(tracks).smooth();
					let run = run.lag(|track, sent| {
						let built = 0.4 * ((sent - start) / ramp).clamp(0.0, 1.0);
						let latency = if draining { 0.4 - built } else { built };
						let ahead = match track == 1 && tracks.len() > 1 {
							true => 0.5 + 0.15 * (sent * std::f64::consts::TAU / 7.0).sin(),
							false => 0.0,
						};
						latency - ahead
					});
					let case = format!("{tracks:?}, draining {draining} over {ramp} s from {start} s");
					run.run().carried_on(&case, 0, 0);
				}
			}
		}
	}
}

/// A source that pauses and resumes where it stopped has every later frame reach us the pause
/// behind its slot. A pause the delay absorbs keeps the clock and the output unbroken; one past it
/// re-acquires the clock once, a delay behind the frames after it. Neither drops a frame nor reads
/// the lag as drift.
#[kio::test]
async fn a_paused_source_carries_on() {
	for (at, pause, ppm, generation) in [
		(7.5, 1.0, -25.0, 0),
		(7.5, 2.5, 25.0, 1),
		(120.0, 1.0, 25.0, 0),
		(120.0, 2.5, 0.0, 1),
	] {
		let run = trace(2.0, at + 1.5 * RATE_WINDOW).ppm(ppm);
		let run = run.lag(|_, sent| from(at, sent, |_| pause)).run();
		let case = format!("{pause} s pause at {at} s, {ppm} ppm");
		run.carried_on(&case, generation, 0);
		run.measured(&case, -ppm, 1.0);
	}

	let pause = |sent, pause| from(20.0, sent, |_| pause);
	let wander = |sent: f64, by: f64, over: f64| by * (1.0 - (sent * std::f64::consts::TAU / over).cos());
	trace(2.0, 60.0)
		.lag(|track, sent| pause(sent, 2.5) + if track == 1 { wander(sent, 0.15, 3.0) } else { 0.0 })
		.run()
		.carried_on("through a wandering send-ahead", 1, 0);
	// A pause between the delay and the delay plus a track's lead leaves that track on time, though it
	// is the same pause.
	for (ahead, paused) in [(0.3, 2.2), (0.8, 2.5)] {
		trace(2.0, 60.0)
			.lag(|track, sent| pause(sent, paused) + if track == 1 { ahead } else { 0.0 })
			.run()
			.carried_on("absorbed by the track sent ahead", 1, 0);
	}
	trace(1.0, 60.0)
		.lag(|_, sent| pause(sent, 1.5) + if (sent * 10.0).round() % 10.0 == 0.0 { 0.06 } else { 0.0 })
		.run()
		.carried_on("each keyframe 60 ms behind its slot", 1, 0);
	trace(1.0, 60.0)
		.fps(0.8)
		.lag(|_, sent| pause(sent, 1.5))
		.run()
		.carried_on("no second frame before the hold ends", 1, 0);
	// Each track is judged over the time it was held, not over the hold's.
	trace(0.5, 60.0)
		.lag(|track, sent| pause(sent, 1.0) + if track == 2 { 0.4 } else { 0.0 })
		.run()
		.carried_on("a track joining the hold late", 1, 0);
	// Each alone is short of a step past the delay, and together they are not.
	trace(2.0, 480.0)
		.lag(|_, sent| pause(sent, 1.8) + from(400.0, sent, |_| 0.4))
		.run()
		.carried_on("a pause after an absorbed one", 1, frames(2, 1));
	trace(2.0, 120.0)
		.lag(|_, sent| pause(sent, 2.5) + from(24.0, sent, |_| 1.0) + from(81.5, sent, |_| 2.5))
		.run()
		.carried_on("a pause a minute after a re-acquisition", 2, frames(2, 1));
}

/// A stall whose backlog drains is no pause: it drops what it made late, if anything, and the
/// clock is kept.
#[kio::test]
async fn a_stall_that_drains_keeps_the_clock() {
	for (at, ppm) in [(7.5, 25.0), (120.0, -25.0)] {
		trace(2.0, at + 400.0)
			.ppm(ppm)
			.lag(|_, sent| from(at, sent, |t| (1.1 - t / 11.0).max(0.0)))
			.run()
			.carried_on("within the delay", 0, 0);
	}
	trace(2.0, 120.0)
		.lag(|_, sent| from(20.0, sent, |t| (2.5 - t / 11.0).max(0.0)))
		.run()
		.carried_on("past the delay", 0, frames(2, 7));
	// Shorter than half the window, even early, when only a few floors were measured before it.
	for (at, length) in [(5.0, 3.0), (5.0, 60.0), (5.0, 290.0), (1_200.0, 290.0)] {
		let end = at + length;
		let run = trace(0.5, end + 30.0).tracks(&[1]).smooth();
		let run = run.lag(|_, sent| {
			if sent < end {
				from(at, sent, |t| length - t)
			} else {
				0.0
			}
		});
		let run = run.run();
		run.carried_on("drained at once", 0, u64::MAX);
		assert!(run.dropped > 0, "nothing was late");
	}
	trace(2.0, 60.0)
		.lag(|_, sent| match sent {
			_ if (20.95..21.05).contains(&sent) => 4.8,
			_ => from(20.0, sent, |_| 2.5),
		})
		.run()
		.carried_on("soon after a re-acquisition", 1, frames(2, 1));
	// The lag the drained backlog keeps is judged from the frame before it.
	trace(2.0, 120.0)
		.lag(|_, sent| from(20.0, sent, |t| (4.0 - 0.5 * t).max(2.5)))
		.run()
		.carried_on("down to a lag past the delay", 1, frames(2, 5));
	// Ten minutes into a sparse track's silence, a burst whose first frames are late: it never missed
	// every deadline for a window.
	let run = trace(1.0, 720.0).smooth().tracks(&[1, 2, 3]);
	let run = run
		.sends(|track, sent| track != 3 || sent < 0.05 || (700.0..700.55).contains(&sent))
		.lag(|track, sent| if track == 3 && sent > 1.0 { 701.2 - sent } else { 0.0 })
		.run();
	run.carried_on("a sparse track's", 0, 10);
	assert!(run.dropped > 0, "nothing of the burst was late");
}

/// A lag that grows for a while and then drains is congestion, whatever the growth looks like
/// while it lasts: it drops what it made late.
#[kio::test]
async fn a_lag_that_stops_growing_carries_on() {
	let grown = |run: Run, case| {
		run.carried_on(case, 0, run.pushed / 4);
		assert!(run.dropped > 0, "{case}: nothing was late");
	};
	let once = trace(2.0, 60.0).lag(|_, sent| match sent {
		20.0..22.5 => 2.5 + (sent - 20.0) / 9.0,
		_ => 0.0,
	});
	grown(once.run(), "through one hold");
	// A path congested for 2 s of every 20 behind a drop-tail queue holding two delays: a keyframe's
	// burst fills it at once, half the media's pace gets through, then it drains at twice the pace.
	let bursts = trace(0.5, 90.0).lag(|_, sent| match sent % 20.0 {
		into @ 17.0..19.0 => 0.6 + (into - 17.0) * 0.5,
		into @ 19.0..20.0 => 1.6 - (into - 19.0),
		_ => 0.0,
	});
	grown(bursts.run(), "through several, again and again");
	// The video sent latest grows its lag through one hold, then a lone late frame opens another and
	// the path falls silent for longer than the delay, while the audio keeps arriving on time. The lone
	// frame shows the track's cadence from its last frame, so the hold is a stall.
	let lone = trace(0.5, 30.0).fps(25.0).lag(|track, sent| match (track, sent) {
		(1, ..20.0) => 0.3,
		(1, ..20.34) => 0.9 + (sent - 20.0) * 0.5,
		(1, ..20.38) => 1.06,
		(1, _) => (22.2 - sent).max(0.3),
		(_, 20.0..23.0) => 0.3,
		_ => 0.0,
	});
	grown(lone.run(), "then a lone late frame");
	// A lag rebased as the source's new phase, or whose track falls silent past a steering step, ends
	// the suspicion and the growth it saw, so growth long after is the first in a row.
	let run = trace(2.0, 341.5)
		.lag(|_, sent| match sent {
			..20.0 => 0.0,
			..21.8 => 2.5 + (sent - 20.0) / 9.0,
			..340.0 => 2.8,
			_ => 3.8 + (sent - 340.0) / 9.0,
		})
		.step(|_, sent| from(21.8, sent, |_| 1.0))
		.run();
	assert!(run.err.is_none() && run.dropped > 0, "after a rebase: {:?}", run.err);
	let run = trace(2.0, 41.5)
		.lag(|track, sent| match (track, sent) {
			(2, _) | (_, ..20.0) => 0.0,
			(_, ..21.8) => 2.5 + (sent - 20.0) / 9.0,
			(_, ..40.0) => 5.0,
			_ => 7.5 + (sent - 40.0) / 9.0,
		})
		.step(|track, sent| if track == 1 { from(21.8, sent, |_| 3.5) } else { 0.0 })
		.run();
	assert!(run.err.is_none() && run.dropped > 0, "after a silence: {:?}", run.err);
}

/// A lag no re-acquisition fixes fails, rather than drop every frame without end.
#[kio::test]
async fn a_lag_a_re_acquisition_does_not_fix_fails() {
	let again = |sent| from(20.0, sent, |_| 2.5) + from(21.0, sent, |_| 2.5);
	let run = trace(2.0, 60.0).lag(|_, sent| again(sent)).run();
	run.lagged("again before the clock steered", 21.0..60.0);
	// The source closes before the hold it opens is judged, so a poll fails.
	let run = trace(2.0, 22.5).lag(|_, sent| again(sent)).run();
	run.lagged("proven after the source closed", 21.0..22.5);
	assert_eq!(run.pushed, 450);
	trace(2.0, 60.0)
		.lag(|track, sent| if track == 1 { from(20.0, sent, |_| 2.5) } else { 0.0 })
		.run()
		.lagged("on one track", 20.0..60.0);
	// Resuming at 90 % of the media's pace, on every track or one the others' steering does not clear.
	for (delay, lagging, ppm) in [(2.0, 2, 25.0), (2.0, 2, -25.0), (3.0, 1, 0.0), (0.5, 2, 0.0)] {
		trace(delay, 120.0)
			.ppm(ppm)
			.lag(|track, sent| match track <= lagging {
				true => from(20.0, sent, |t| delay * 1.3 + t / 9.0),
				false => 0.0,
			})
			.run()
			.lagged("growing without end", 20.0..45.0);
	}
}

/// A feed that does not keep up with its media fails within a few groups, once its cost was read
/// as latency, and a path's or a pause's does not.
#[kio::test]
async fn a_feed_off_its_medias_pace_fails() {
	let feed = |secs| trace(1.0, secs).smooth();
	let run = trace(0.5, 3_600.0).tracks(&[1]).ppm(220_000.0).smooth().run();
	run.drifted("an importer starved of CPU", 0.0..10.0);
	let (_, err) = run.err.unwrap();
	assert!(err.to_string().contains("-220000.0 ppm"), "the wrong rate: {err}");

	let slow = |sent: f64| from(60.0, sent, |t| t * 0.22);
	feed(600.0).ppm(30_000.0).run().drifted("3 % slow", 0.0..150.0);
	feed(600.0).ppm(-30_000.0).run().drifted("3 % fast", 0.0..150.0);
	// Each frame lags the last by 200 ms, under the 250 ms step a 1 s delay suspects.
	feed(600.0)
		.ppm(2_000_000.0)
		.run()
		.drifted("a third of real time", 0.0..150.0);
	feed(600.0)
		.lag(|_, sent| slow(sent))
		.run()
		.drifted("82 % after a minute", 60.0..150.0);

	// A trimmed backlog drains ahead of the clock until the skip leaves the rate window, or a restart
	// forgets it.
	for (restart, failed) in [
		(f64::INFINITY, 5.0 + RATE_WINDOW..65.0 + RATE_WINDOW),
		(100.0, 100.0..160.0),
	] {
		feed(900.0)
			.ppm(-30_000.0)
			.mark(|_, slot| (true, (5.0..5.1).contains(&slot), u64::from(slot >= restart)))
			.run()
			.drifted("3 % fast after a skip", failed);
	}

	// Six seconds at 82 % cost latency once, whatever pause the clock re-acquired after between, or a
	// track silent since before one.
	let slowed = |at, sent| from(at, sent, |t| t.min(6.0) * 0.22);
	feed(300.0)
		.lag(|_, sent| slowed(60.0, sent))
		.run()
		.carried_on("slowed once", 1, u64::MAX);
	for pause in [0.0, 3.0] {
		feed(300.0)
			.lag(|_, sent| slowed(60.0, sent) + from(130.0, sent, |_| pause) + slowed(200.0, sent))
			.run()
			.drifted("slowed twice", 200.0..300.0);
	}
	let cue = || {
		feed(600.0)
			.tracks(&[1, 2, 3])
			.sends(|track, sent| track != 3 || sent < 0.05)
	};
	let paused = |sent| from(30.0, sent, |_| 3.0) + slowed(60.0, sent);
	cue()
		.lag(|_, sent| paused(sent))
		.run()
		.carried_on("beside a silent cue", 2, u64::MAX);
	cue()
		.lag(|_, sent| paused(sent) + slowed(200.0, sent))
		.run()
		.drifted("twice, beside a silent cue", 200.0..600.0);

	// A relay expires a lag only at a group boundary of the lagging track, so without one it fails once
	// every deadline was missed for a window: a cue's groups say nothing of the video's.
	let endless = |lag: fn(f64) -> f64| {
		let feed = feed(800.0).tracks(&[1]).lag(move |_, sent| lag(sent));
		feed.mark(|_, slot| (slot == 0.0, false, 0)).run()
	};
	endless(|_| 0.0).carried_on("one group at real time", 0, 0);
	endless(|sent| from(60.0, sent, |t| t * 0.22)).lagged("in one group", 550.0..626.0);
	feed(600.0)
		.tracks(&[1, 3])
		.sends(|track, sent| track == 1 || sent.fract() < 0.05)
		.lag(|track, sent| slow(sent) - if track == 3 { 0.3 } else { 0.0 })
		.mark(|track, slot| (track == 3 || slot % 200.0 == 0.0, false, 0))
		.run()
		.drifted("in the video's group", 200.0..260.0);
}

/// A timeline that steps with no marker, by more than the delay absorbs, re-acquires the clock
/// instead of reading the step as drift, whatever else the tracks do around it.
#[kio::test]
async fn an_unmarked_step_re_acquires_the_clock() {
	for (at, step) in [
		(30.0, 16_844.5),
		(30.0, -16_844.5),
		(30.0, 2.0),
		(700.0, -2.0),
		(700.0, 16_844.5),
	] {
		// The timeline starts well past zero, so a step back stays on it.
		let run = trace(0.5, at + 60.0).step(|_, sent| 20_000.0 + from(at, sent, |_| step));
		run.run().carried_on(&format!("{step:+} s at {at} s"), 1, 0);
	}
	let paused = |secs| trace(2.0, secs).lag(|_, sent| from(20.0, sent, |_| 2.5));
	// The late frames of the old timeline anchor nothing.
	paused(60.0)
		.step(|track, sent| from(if track == 2 { 20.0 } else { 23.0 }, sent, |_| 100.0))
		.run()
		.carried_on("on one track across a pause", 1, 30);
	paused(60.0)
		.step(|_, sent| from(20.05, sent, |_| 100.0))
		.run()
		.carried_on("on every held track", 1, 2);
	// The step settles the held frames on a new clock, where the stepped frame would make its deadline,
	// and still opens a generation of its own.
	paused(60.0)
		.step(|track, sent| if track == 1 { from(20.65, sent, |_| -1.7) } else { 0.0 })
		.run()
		.carried_on("back behind a held lag", 2, 0);
	let run = paused(60.0)
		.step(|track, sent| {
			if track == 1 && (20.65..20.75).contains(&sent) {
				-0.15
			} else {
				0.0
			}
		})
		.run();
	assert!(run.err.is_none(), "back among held frames: {:?}", run.err);
	// Judged from the last frame held, so none goes out behind one decoding later.
	for track in [1, 2] {
		let out = run.out.iter().filter(|out| out.track == track);
		assert!(
			out.is_sorted_by_key(|out| (out.generation, out.decode)),
			"track {track}"
		);
	}
}

/// A lag on one track moves only that track's floors, and only once its own frames have lagged
/// half the window: neither leaves a step for the fit to read as drift.
#[kio::test]
async fn a_lag_rebases_only_its_own_track() {
	let wander = |sent: f64| 0.2 * (1.0 + (sent * std::f64::consts::TAU / 97.0).sin());
	let at = 20.0;
	// The other track, a second ahead in decode time, has lagged that long.
	let clears = at + RATE_WINDOW / 2.0 - 0.5;
	let run = trace(2.0, clears + RATE_WINDOW)
		.lag(|track, sent| match track {
			1 if (at..clears).contains(&sent) => 1.0,
			1 => 0.0,
			_ => wander(sent),
		})
		.run();
	run.carried_on("clearing at the half window", 0, 0);
	assert!(
		run.off(0.0, clears + 5.0) < 1.0,
		"measured {} ppm",
		run.off(0.0, clears + 5.0)
	);
	// The steady track's own spell is still on when the wandering one is rebased.
	let rebased = at + RATE_WINDOW / 2.0;
	let run = trace(2.0, rebased + RATE_WINDOW)
		.lag(|track, sent| match track {
			1 => wander(sent) + from(at, sent, |_| 1.0),
			_ if (rebased - 20.0..rebased + 20.0).contains(&sent) => 1.0,
			_ => 0.0,
		})
		.run();
	run.carried_on("a spell beside a lasting lag", 0, 0);
	assert!(run.off(0.0, rebased) < 1.0, "measured {} ppm", run.off(0.0, rebased));
}

/// A track that crosses a restart after the others stays on the previous generation until it does,
/// whether its lead was measured, its old timeline runs on, or its new one rewinds.
#[kio::test]
async fn a_track_crossing_a_restart_late_keeps_the_generations_in_turn() {
	// Sent further behind than the new generation's acquisition lasts.
	let cross = |at: f64, tail: f64| {
		trace(0.1, at + 2.0)
			.lag(|track, _| if track == 2 { 0.3 } else { 0.0 })
			.mark(move |track, slot| (true, false, u64::from(slot >= at + if track == 2 { tail } else { 0.0 })))
			.step(move |track, sent| from(at + if track == 2 { tail } else { 0.0 }, sent, |_| 15.0))
			.run()
	};
	cross(4.0, 0.0).carried_on("with its lead measured", 1, 0);
	// No lead covers the old frame read after the new generation's first went out.
	let run = cross(1.0, 0.1);
	assert!(run.err.is_none(), "before any lead: {:?}", run.err);
	// The new timeline rewinds past the old one's decode times.
	let crosses = |track| if track == 2 { 13.0 } else { 10.0 };
	let run = trace(2.0, 20.0)
		.mark(|track, slot| (true, false, u64::from(slot >= crosses(track))))
		.step(|track, sent| from(crosses(track), sent, |_| -10.0))
		.run();
	run.carried_on("onto a rewound timeline", 1, frames(1, 3));
	assert!(
		!run.suspected,
		"the first frame there was compared with the old timeline"
	);
	// A track sent ahead that skips a second of its own is due its lead past the others.
	trace(0.1, 12.0)
		.fps(25.0)
		.lag(|track, _| if track == 2 { -0.3 } else { 0.0 })
		.sends(|track, sent| track == 1 || !(8.0..9.0).contains(&sent))
		.run()
		.carried_on("not crossing at all", 0, 0);
}

/// Whatever latency does short of half the delay, on any mix of tracks sent ahead, frame rates,
/// clock rates and silences, every frame goes out on the first clock, none held longer than the
/// delay and what the latency moved by.
#[kio::test]
async fn absorbed_latency_never_shows() {
	for seed in 0..40 {
		let mut random = super::opened::Random(seed);
		let mut pick = |from: f64, to: f64| from + (to - from) * random.below(1_000) as f64 / 1e3;
		let delay = pick(0.3, 3.0);
		let (fps, ppm) = (pick(2.0, 30.0), pick(-25.0, 25.0));
		let ahead = [0.0, pick(0.0, delay), pick(0.0, delay)];
		let silent = pick(10.0, 50.0);
		// Latency holds or ramps between random levels.
		let levels: Vec<f64> = (0..16).map(|_| pick(0.0, 0.4 * delay)).collect();
		let ramps = pick(0.0, 1.0) < 0.5;
		let latency = |sent: f64| {
			let at = sent / 4.0;
			let (from, to) = (levels[at as usize % 16], levels[(at as usize + 1) % 16]);
			if ramps { from + (to - from) * at.fract() } else { from }
		};
		let run = trace(delay, 60.0).tracks(&[1, 2, 3]).fps(fps).ppm(ppm);
		let run = run
			.lag(|track, sent| latency(sent) - ahead[usize::from(track) - 1])
			.sends(|track, sent| track != 3 || !(silent..silent + 3.0).contains(&sent))
			.run();
		let case = format!("seed {seed}");
		run.carried_on(&case, 0, 0);
		let held = run.out.iter().map(|out| out.held).fold(0.0, f64::max);
		let most = delay + ahead[1].max(ahead[2]) + 0.4 * delay + 0.02;
		assert!(held <= most, "{case}: held {held} s, past {most} s");
	}
}

/// Whatever a source does, pauses, steps, restarts, stalls and rates past any clock's on tracks of
/// their own, a run keeps [`play`]'s invariants, whether or not it fails.
#[kio::test]
async fn any_trace_keeps_the_invariants() {
	let (mut failed, mut moved, mut dropped) = (0, 0, 0);
	for seed in 0..120 {
		let mut random = super::opened::Random(seed);
		let mut pick = |from: f64, to: f64| from + (to - from) * random.below(1_000) as f64 / 1e3;
		let delay = pick(0.1, 2.0);
		let ppm = if pick(0.0, 1.0) < 0.8 {
			pick(-30.0, 30.0)
		} else {
			pick(-1e5, 1e5)
		};
		// Each event is on one track or, past the last, on all of them.
		let events: Vec<_> = (0..6)
			.map(|_| {
				(
					pick(0.0, 5.0) as u16,
					pick(0.0, 60.0),
					pick(0.2, 4.0),
					pick(0.0, 6.0) as u8,
					pick(-20.0, 20.0),
				)
			})
			.collect();
		let of = |track: u16, sent: f64| {
			let events = events
				.iter()
				.filter(move |(on, at, ..)| (*on >= 3 || *on == track) && sent >= *at);
			events.map(move |&(_, at, size, kind, step)| (sent - at, size, kind, step))
		};
		let run = trace(delay, 60.0)
			.ppm(ppm)
			.lag(|track, sent| {
				let lag = of(track, sent).map(|(since, size, kind, _)| match kind {
					0 => size * delay,
					1 | 2 => (size * delay - since).max(0.0),
					_ => 0.0,
				});
				lag.sum()
			})
			.step(|track, sent| of(track, sent).filter(|event| event.2 >= 4).map(|event| event.3).sum())
			.mark(|track, slot| {
				let restarts = of(track, slot).filter(|event| event.2 == 5).count() as u64;
				(((slot * 10.0).round() as u64).is_multiple_of(5), false, restarts)
			})
			.run();
		failed += usize::from(run.err.is_some());
		moved += usize::from(run.out.last().is_some_and(|out| out.generation > 0));
		dropped += usize::from(run.dropped > 0);
	}
	// The traces reach what they are meant to.
	assert!(
		failed > 10 && moved > 10 && dropped > 10,
		"{failed} failed, {moved} moved, {dropped} dropped"
	);
}

/// Two buffers fed the same frames with different arrival skew, every frame inside its deadline,
/// emit the same order.
#[kio::test]
async fn arrival_skew_does_not_change_the_order() {
	for seed in 0..50 {
		let mut random = super::opened::Random(seed);
		let mut runs = [0, 90].map(|skew| {
			let mut frames = vec!["0:v0".to_string()];
			let mut random_frames: Vec<_> = (1..40u64)
				.map(|k| {
					let decode = k / 2 * 20;
					let track = TRACKS.as_bytes()[(k * 7 % 3) as usize] as char;
					(decode + random.below(skew + 1), track, decode)
				})
				.collect();
			random_frames.sort();
			let mut last = BTreeMap::new();
			// A track's frames stay in order.
			random_frames.retain(|&(_, track, decode)| {
				let last = last.entry(track).or_insert(0);
				let kept = *last <= decode;
				*last = decode.max(*last);
				kept
			});
			frames.extend(
				random_frames
					.iter()
					.map(|(at, track, decode)| format!("{at}:{track}{decode}")),
			);
			let run = script(Buffer::new(DELAY).replay(), "", &frames.join(" "));
			run.carried_on("skewed", 0, 0);
			run.out.iter().map(|out| (out.decode, out.track)).collect::<Vec<_>>()
		});
		assert!(runs.iter_mut().all(|run| run.is_sorted()), "seed {seed}: {runs:?}");
	}
}

// ---- Handoffs ----

const HANDOFF: Duration = Duration::from_millis(500);

/// A pending publisher cannot clobber active expected tracks or automatic clock jumps.
#[kio::test]
async fn pending_keys_and_active_timeline_jumps_use_independent_clocks() {
	let start = kio::clock::now();
	let mut buffer = Buffer::new(HANDOFF).replay();
	buffer.expect([0]);
	buffer.push(0, arrival(start, 0, "A0")).unwrap();
	buffer.start([1], [1]);
	buffer.push(1, arrival(start, 10_000, "B1")).unwrap();
	buffer.expect([0, 2]);
	buffer.expect_pending([1, 3], [1, 3]);
	buffer.push(2, arrival(start, 0, "A2")).unwrap();
	buffer.push(3, arrival(start, 10_000, "B3")).unwrap();
	kio::clock::sleep(HANDOFF).await;
	assert_eq!(due(&mut buffer), ["A0", "A2"]);
	let first = preview(&mut buffer);
	assert_eq!((first.item, first.generation), ("B1", 0));
	buffer.hold_pending(first);
	assert!(full(&mut buffer, 1));
	let next = preview(&mut buffer);
	assert_eq!((next.item, next.generation), ("B3", 0));
	buffer
		.push(0, after(1, arrival(kio::clock::now(), 0, "A restart")))
		.unwrap();
	buffer.push(3, arrival(kio::clock::now(), 10_020, "B next")).unwrap();
	kio::clock::sleep(ms(20)).await;
	let next = preview(&mut buffer);
	assert_eq!(
		(next.item, next.generation),
		("B next", 0),
		"B's clock kept its deadline"
	);
	kio::clock::sleep(HANDOFF - ms(20)).await;
	assert_eq!(released(&mut buffer), [("A restart", 1)]);
}

#[kio::test]
async fn a_drifting_pending_clock_can_be_discarded_independently() {
	let start = kio::clock::now();
	let clock = kio::clock::Deadlines::new(start);
	let _entered = clock.enter();
	let mut buffer = Buffer::new(HANDOFF);
	buffer.start([1], [1]);
	for frame in 0..3600 {
		let at = start.saturating_add(Duration::from_micros(frame * 500 * 1001));
		clock.advance(at);
		if buffer.push(1, arrival(at, frame * 500, "replacement")).is_err() {
			break;
		}
		while buffer.poll_pending(&kio::Waiter::noop()).is_ready() {}
	}
	assert!(buffer.pending_failed());
	assert!(buffer.poll_pending(&kio::Waiter::noop()).is_pending());
	buffer.cancel();
	assert!(!buffer.pending_failed());
	buffer.push(0, arrival(clock.now(), 0, "active")).unwrap();
	clock.advance(clock.now().saturating_add(HANDOFF));
	assert_eq!(due(&mut buffer), ["active"]);
}

/// A caller can hold B's first issued item, cancel before adoption, and resume A on its clock, at
/// its next sync frame, since the frames after its cut tail may reference it.
#[kio::test]
async fn cancelling_an_issued_replacement_keeps_the_active_clock() {
	let start = kio::clock::now();
	let mut buffer = Buffer::new(HANDOFF).replay();
	buffer.push(0, arrival(start, 0, "A0")).unwrap();
	buffer.push(0, arrival(start, 100, "A tail")).unwrap();
	buffer.lose(&0, true);
	buffer.start([1], [1]);
	buffer.push(1, arrival(start, 10_000, "B")).unwrap();
	buffer.lose(&1, true);
	buffer.lose(&1, true);
	kio::clock::sleep(HANDOFF).await;
	assert_eq!(due(&mut buffer), ["A0"]);
	let first = preview(&mut buffer);
	buffer.commit(first).unwrap();
	assert_eq!(buffer.reporting().dropped(), 2, "the commit drops A's tail");
	assert!(matches!(
		buffer.push(0, arrival(start, 200, "A retired")),
		Err(Error::Retired)
	));
	kio::clock::sleep(ms(100)).await;
	assert_eq!(due(&mut buffer), ["B"]);
	buffer.cancel();
	assert_eq!(buffer.reporting().dropped(), 2);
	assert_eq!(buffer.at(0, decode(200)), Some(start.saturating_add(HANDOFF + ms(200))));
	let now = kio::clock::now();
	let delta = arrival(now, 150, "A delta");
	assert_eq!(buffer.push(0, Arrival { sync: false, ..delta }).unwrap(), Push::Waiting);
	buffer.push(0, arrival(now, 200, "A resumed")).unwrap();
	buffer.start([2], [2]);
	buffer.push(2, arrival(now, 20_000, "C")).unwrap();
	kio::clock::sleep(ms(100)).await;
	assert_eq!(due(&mut buffer), ["A resumed"]);
	kio::clock::sleep(ms(400)).await;
	let first = preview(&mut buffer);
	buffer.commit(first).unwrap();
	assert_eq!(released(&mut buffer), [("C", 1)]);
	buffer.adopted();
	assert_eq!(buffer.reporting().dropped(), 0);
}

/// A commit that moves the replacement's deadlines later to keep the output in order moves
/// what its frames had to spare with them: the margin of a whole second, and before one has
/// passed, the least so far.
#[kio::test]
async fn a_commit_shift_moves_the_spare_with_the_deadlines() {
	for whole in [false, true] {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(HANDOFF).replay();
		buffer.push(0, arrival(start, 0, "A0")).unwrap();
		buffer.push(0, arrival(start, 100, "A1")).unwrap();
		buffer.start([1], [1]);
		buffer.push(1, arrival(start, 10_000, "B")).unwrap();
		kio::clock::sleep(HANDOFF + ms(100)).await;
		assert_eq!(due(&mut buffer), ["A0", "A1"]);
		if whole {
			// A second after B's first, the next completes B's window.
			kio::clock::sleep(ms(400)).await;
			buffer.push(1, arrival(kio::clock::now(), 11_000, "B1")).unwrap();
		}
		let engine = buffer.replacement_engine().unwrap();
		assert_eq!(engine.margin().is_some(), whole);
		let before = engine.spare_seen().unwrap();
		assert!((before - 0.5).abs() < 1e-6, "B arrived a delay ahead: {before} s");
		// A1 went out 100 ms after B's first deadline, so the commit shifts B 100 ms later.
		let first = preview(&mut buffer);
		buffer.commit(first).unwrap();
		let after = buffer.replacement_engine().unwrap().spare_seen().unwrap();
		assert!((after - 0.6).abs() < 1e-6, "whole {whole}: {after} s");
	}
}

/// A restart the old publisher is still acquiring at commit is dropped with the old tail.
#[kio::test]
async fn a_commit_drops_the_old_publishers_acquiring_restart() {
	let mut buffer = Buffer::new(HANDOFF);
	buffer.push(0, arrival(kio::clock::now(), 0, "A0")).unwrap();
	kio::clock::sleep(HANDOFF).await;
	assert_eq!(released(&mut buffer), [("A0", 0)]);
	buffer.start([1], [1]);
	buffer.push(1, arrival(kio::clock::now(), 10_000, "B")).unwrap();
	kio::clock::sleep(ms(10)).await;
	let restart = after(1, arrival(kio::clock::now(), 5_000, "A restart"));
	buffer.push(0, restart).unwrap();
	kio::clock::sleep(HANDOFF - ms(10)).await;
	// A's acquisition has 10 ms left to run, so only the commit can settle it.
	let first = preview(&mut buffer);
	buffer.commit(first).unwrap();
	assert_eq!(released(&mut buffer), [("B", 2)]);
	assert_eq!(buffer.reporting().dropped(), 1);
}

/// A replacement shifted behind what already went out fails past the clock's range.
#[kio::test]
async fn a_handoff_past_the_clock_range_returns_overflow() {
	let start = kio::clock::now();
	let mut buffer = Buffer::new(DELAY).replay();
	// A's clock runs a millisecond behind B's, so B shifts behind A's last frame out.
	buffer.push(0, arrival(start.saturating_add(ms(1)), 0, "A")).unwrap();
	buffer.start([1], [1]);
	buffer.push(1, arrival(start, 0, "B first")).unwrap();
	let last = Instant::ZERO.checked_add(Duration::from_nanos(u64::MAX)).unwrap();
	let decode = Decode::from_nanos((last - start - DELAY).as_nanos() as i128);
	let frame = arrival(start, 0, "B last");
	buffer.push(1, Arrival { decode, ..frame }).unwrap();
	kio::clock::sleep(DELAY + ms(1)).await;
	assert_eq!(due(&mut buffer), ["A"]);
	let first = preview(&mut buffer);
	assert_eq!(buffer.commit(first), Err(moq_net::TimeOverflow));
}

/// Each switch goes out at the delay its replacement's clock acquired, not after the old
/// program's tail, so latency does not build up switch after switch, and every frame
/// after a switch is the replacement's.
#[kio::test]
async fn repeated_switches_keep_the_delay() {
	const TICK: Duration = Duration::from_millis(100);
	let start = kio::clock::now();
	let mut buffer = Buffer::<u16, Instant>::new(HANDOFF).replay();
	// Publisher `key` stamps each frame `key * 100 s` past the time it sends it.
	let push = |buffer: &mut Buffer<u16, Instant>, key: u16| {
		let now = kio::clock::now();
		let at = u64::from(key) * 100_000 + (now - start).as_millis() as u64;
		assert_eq!(buffer.push(key, arrival(now, at, now)).unwrap(), Push::Queued);
	};
	// Every frame due now goes out the delay after it arrived, in generation order, and
	// all from `key`.
	let drain = |buffer: &mut Buffer<u16, Instant>, key: u16, generation: &mut u64| {
		let mut count = 0;
		while let Poll::Ready(Ok(ready)) = buffer.poll_next(&kio::Waiter::noop()) {
			assert_eq!(ready.track, key, "an old frame after the switch");
			assert_eq!(kio::clock::now() - ready.item, HANDOFF);
			assert!(ready.generation >= *generation);
			*generation = ready.generation;
			count += 1;
		}
		count
	};
	let mut generation = 0;
	for key in 0..4 {
		if key > 0 {
			buffer.start([key], [key]);
			let first = loop {
				push(&mut buffer, key - 1);
				push(&mut buffer, key);
				drain(&mut buffer, key - 1, &mut generation);
				if let Poll::Ready(Ok(first)) = buffer.poll_pending(&kio::Waiter::noop()) {
					break first;
				}
				kio::clock::sleep(TICK).await;
			};
			let dropped = buffer.reporting().dropped();
			buffer.commit(first).unwrap();
			// The old tail still queued, the delay's worth read since the frame due now, is cut.
			assert_eq!(buffer.reporting().dropped() - dropped, 5);
			assert_eq!(drain(&mut buffer, key, &mut generation), 1);
			buffer.adopted();
		}
		for _ in 0..20 {
			kio::clock::sleep(TICK).await;
			push(&mut buffer, key);
			drain(&mut buffer, key, &mut generation);
		}
	}
	assert_eq!(generation, 3);
}

/// A replacement publisher whose clock re-acquired on a lag, once committed, still fails a
/// lag the re-acquisition did not fix, though the commit renumbers its generations.
#[kio::test]
async fn a_committed_resync_fails_a_second_lag() {
	let start = kio::clock::now();
	let clock = kio::clock::Deadlines::new(start);
	let _entered = clock.enter();
	let waiter = kio::Waiter::noop();
	let mut buffer = Buffer::new(secs(2.0));
	buffer.push(0, arrival(start, 0, "A")).unwrap();
	clock.advance(start.saturating_add(secs(2.0)));
	assert_eq!(due(&mut buffer), ["A"]);
	buffer.start([1], [1]);
	let base = clock.now();
	let mut committed = false;
	let failed = (0..100u64).find_map(|k| {
		let sent = k as f64 / 10.0;
		let lag = from(3.0, sent, |_| 2.5) + from(6.0, sent, |_| 2.5);
		let arrived = base.saturating_add(secs(sent + lag));
		clock.advance(arrived.max(clock.now()));
		if committed {
			while let Poll::Ready(next) = buffer.poll_next(&waiter) {
				if let Err(err) = next {
					return Some((sent, err));
				}
			}
		} else {
			while let Poll::Ready(ready) = buffer.poll_pending(&waiter) {
				buffer.hold_pending(ready.expect("no preview error"));
			}
			// The clock re-acquired a delay after the first lagged frame.
			if sent >= 5.0 {
				let first = buffer.take_pending().pop().expect("the replacement's first frame");
				buffer.commit(first).unwrap();
				committed = true;
			}
		}
		let pushed = buffer.push(1, arrival(arrived, k * 100, "B"));
		pushed.err().map(|err| (sent, err))
	});
	assert!(matches!(failed, Some((6.0.., Error::Lag))), "{failed:?}");
}

/// A replacement still previewed, one of whose tracks falls past the delay while the other stays on
/// time, and that closes before the hold is judged, fails its preview poll with the lag and rejects
/// the handoff, rather than reading as one that ended clean.
#[kio::test]
async fn a_lag_proven_while_previewing_rejects_the_replacement() {
	let start = kio::clock::now();
	let mut buffer = Buffer::new(secs(2.0));
	buffer.push(0, arrival(start, 0, "A")).unwrap();
	buffer.start([1, 2], [1, 2]);
	// Track 1 falls 2.5 s behind at 20 s, and the source closes at 24 s.
	let mut failed = None;
	for k in 0..340u64 {
		kio::clock::sleep_until(start.saturating_add(ms(k * 100))).await;
		while failed.is_none()
			&& let Poll::Ready(next) = buffer.poll_pending(&kio::Waiter::noop())
		{
			failed = next.err();
		}
		let at = kio::clock::now();
		match k {
			..200 => buffer.push(1, arrival(at, k * 100, "B")).unwrap(),
			225..235 => buffer.push(1, arrival(at, (k - 25) * 100, "B")).unwrap(),
			_ => Push::Queued,
		};
		if k < 240 {
			buffer.push(2, arrival(at, k * 100, "B")).unwrap();
		}
	}
	assert!(matches!(failed, Some(Error::Lag)), "{failed:?}");
	assert!(buffer.pending_failed(), "the handoff is rejected");
}

/// A cancel resumes the retired publisher without the lag its last acquisition proved as the
/// commit settled it: one of its tracks fell past the delay while the other kept sending.
#[kio::test]
async fn a_cancel_resumes_without_the_retired_lag() {
	let start = kio::clock::now();
	let mut buffer = Buffer::new(HANDOFF);
	buffer.expect([0, 3]);
	buffer.start([1], [1]);
	let mut first = None;
	for k in 0..113u64 {
		let at = start.saturating_add(ms(k * 100));
		kio::clock::sleep_until(at).await;
		due(&mut buffer);
		while let Poll::Ready(ready) = buffer.poll_pending(&kio::Waiter::noop()) {
			first = Some(ready.expect("no preview error"));
		}
		// Track 0 falls a second behind from 10 s; track 3 and the replacement stay on time.
		match k {
			..100 => buffer.push(0, arrival(at, k * 100, "A")).unwrap(),
			110.. => buffer.push(0, arrival(at, (k - 10) * 100, "A late")).unwrap(),
			_ => Push::Queued,
		};
		buffer.push(3, arrival(at, k * 100, "C")).unwrap();
		buffer.push(1, arrival(at, k * 100, "B")).unwrap();
	}
	assert!(buffer.provisional(), "the lagged frames are held");
	buffer.commit(first.expect("the replacement's first frame")).unwrap();
	buffer.cancel();
	let at = start.saturating_add(ms(11_300));
	buffer.push(0, arrival(at, 10_300, "A resumed")).unwrap();
}

// ---- Holds and state ----

/// A buffer of `delay` fed track 1 a frame every 100 ms for 10 s, then nothing until 12.5 s.
async fn stalled(delay: f64) -> (Buffer<u16, &'static str>, Instant) {
	let start = kio::clock::now();
	let mut buffer = Buffer::new(secs(delay));
	for k in 0..100 {
		let at = start.saturating_add(ms(k * 100));
		kio::clock::sleep_until(at).await;
		buffer.push(1, arrival(at, k * 100, "on time")).unwrap();
		due(&mut buffer);
	}
	kio::clock::sleep_until(start.saturating_add(ms(12_500))).await;
	due(&mut buffer);
	(buffer, start)
}

/// A hold a late frame opens keeps projecting and placing on the clock it holds, which still
/// releases what made its deadline, and marks the first frame it queues after what the stall made
/// late as following a loss, not the next frame read.
#[kio::test]
async fn a_lag_hold_keeps_the_clock_it_holds() {
	let (mut buffer, start) = stalled(2.0).await;
	// The stall releases its backlog at once: 10.0 s to 10.4 s miss their deadlines.
	for k in 100..110 {
		let frame = arrival(start.saturating_add(ms(12_500)), k * 100, "backlog");
		buffer.push(1, frame).unwrap();
	}
	assert!(buffer.provisional(), "the late frame opens a hold");
	let at = buffer.at(0, decode(10_100));
	assert!(at.is_some());
	assert_eq!(buffer.projected(&1, 0, decode(10_100)), at);
	// A late section, as a SCTE-35 splice, is still placed on that clock for its floor.
	assert_eq!(buffer.placement(&1, 0, decode(10_100)), at);

	let mut out = Vec::new();
	for k in 105..110 {
		kio::clock::sleep_until(start.saturating_add(ms(k * 100 + 2_000))).await;
		while let Poll::Ready(next) = buffer.poll_next(&kio::Waiter::noop()) {
			let ready = next.expect("no poll error");
			out.push((ready.decode, ready.place.after_loss));
		}
	}
	assert_eq!(buffer.dropped(), 5);
	let expected: Vec<_> = (105..110).map(|k| (decode(k * 100), k == 105)).collect();
	assert_eq!(out, expected);
}

/// A hold whose fresher frames a deadline floor keeps on time ends as the first of them falls
/// due and settles on the clock it held, as one whose frames land back on it does.
#[kio::test]
async fn a_hold_on_floored_frames_settles() {
	let (mut buffer, start) = stalled(2.0).await;
	for k in 100..130 {
		let at = start.saturating_add(ms(k * 100 + 2_500));
		kio::clock::sleep_until(at).await;
		due(&mut buffer);
		let deadline_floor = (k > 100).then(|| at.saturating_add(ms(100)));
		let frame = arrival(at, k * 100, "frame");
		buffer
			.push(
				1,
				Arrival {
					deadline_floor,
					..frame
				},
			)
			.unwrap();
	}
	due(&mut buffer);
	assert_eq!(buffer.clock.map(|clock| clock.generation), Some(0), "the hold settled");
}

/// A pause whose backlog fills the byte budget before a step of its media is read is judged
/// on what it read, and re-anchors as one that delivered the step does: at `--delay 12s`, a
/// budget of 2.7 s of media stops reading short of the 3 s step.
#[kio::test]
async fn a_pause_that_fills_the_byte_budget_re_acquires() {
	let start = kio::clock::now();
	let mut buffer = Buffer::new(secs(12.0)).with_max_bytes(27_000);
	let waiter = kio::Waiter::noop();
	let mut frames = (0..600u64)
		.map(|k| {
			(
				start.saturating_add(ms(k * 100 + if k < 300 { 0 } else { 12_500 })),
				k * 100,
			)
		})
		.peekable();
	// Read as the export does: a frame once it arrived and the buffer has room for it.
	while let Some(&(arrived, at)) = frames.peek() {
		due(&mut buffer);
		let now = kio::clock::now();
		if arrived <= now && !buffer.full(&1, &waiter) {
			let frame = arrival(arrived, at, "frame");
			let frame = Arrival {
				read: now,
				bytes: 1_000,
				..frame
			};
			buffer.push(1, frame).unwrap();
			frames.next();
			continue;
		}
		let wake = [Some(arrived).filter(|arrived| *arrived > now), buffer.next_deadline()];
		kio::clock::sleep_until(wake.into_iter().flatten().min().expect("a wake")).await;
	}
	let generation = buffer.clock.map(|clock| clock.generation);
	assert_eq!(generation, Some(1), "the pause re-acquired");
	assert!(buffer.dropped() <= 1, "{} dropped", buffer.dropped());
}

/// A frame of an old timeline the clock moved on from is neither steered on nor heard to have
/// followed an upstream skip, which a frame of the new one is.
#[kio::test]
async fn a_stray_frame_of_an_old_timeline_moves_no_state() {
	for to in [20_000, 0] {
		let skipped = |at, track| Arrival {
			delivered: Delivered { opens: true, gap: true },
			..arrival(kio::clock::now(), at, track)
		};
		let mut buffer = Buffer::new(DELAY);
		buffer.push(1, arrival(kio::clock::now(), 10_000, 1)).unwrap();
		buffer.push(2, arrival(kio::clock::now(), 10_000, 2)).unwrap();
		kio::clock::sleep(DELAY).await;
		assert_eq!(due(&mut buffer), [1, 2]);
		kio::clock::sleep(secs(1.0)).await;
		buffer.push(1, after(1, skipped(to, 1))).unwrap();
		kio::clock::sleep(DELAY).await;
		assert_eq!(released(&mut buffer), [(1, 1)]);
		assert_eq!(buffer.push(2, skipped(10_040, 2)).unwrap(), Push::Late);
		assert_eq!(buffer.fed.gap, Some(to as f64 / 1e3), "the new timeline's skip alone");
		assert!(buffer.steer.floor.is_none(), "the old frame was steered on");
	}
}

/// A forgotten track leaves nothing to judge the next track of its key by, and nothing that grows
/// as a catalog swaps one rendition for another under a new name.
#[kio::test]
async fn forgetting_a_track_leaves_no_state() {
	let start = kio::clock::now();
	let mut buffer = Buffer::new(secs(1.0));
	buffer.expect([1, 2]);
	for k in 0..112 {
		let at = start.saturating_add(ms(k * 100));
		kio::clock::sleep_until(at).await;
		due(&mut buffer);
		if k < 100 || k == 106 {
			buffer.push(1, arrival(at, k.min(100) * 100, "video")).unwrap();
		}
		buffer.push(2, arrival(at, k * 100, "audio")).unwrap();
	}
	assert!(buffer.steer.suspect.contains_key(&1), "the lagged frame is suspected");
	buffer.forget(&1);
	assert!(!buffer.steer.suspect.contains_key(&1));

	let start = start.saturating_add(secs(100.0));
	let mut buffer = Buffer::new(secs(1.0));
	let mut retired = Vec::new();
	for k in 0..400u64 {
		let at = start.saturating_add(ms(k * 100));
		kio::clock::sleep_until(at).await;
		due(&mut buffer);
		retired.retain(|rendition| {
			let held = buffer.holds(rendition);
			if !held {
				buffer.forget(rendition);
			}
			held
		});
		let rendition = 2 + (k / 20) as u16;
		if k % 20 == 0 && k > 0 {
			retired.push(rendition - 1);
		}
		for track in [1, rendition] {
			let frame = arrival(at, k * 100, "frame");
			let delivered = Delivered {
				opens: true,
				gap: false,
			};
			buffer.push(track, Arrival { delivered, ..frame }).unwrap();
		}
	}
	assert!(retired.is_empty(), "{retired:?} still held");
	let kept: Vec<u16> = buffer.opened.keys().copied().collect();
	assert_eq!(kept, [1, 21], "the renditions it remembers");
}

/// The margin is the least any frame had to spare over a whole second, a frame that missed
/// its deadline included, and holds until the next second has passed. Before a second has
/// passed, the spare seen is the least so far, and nothing while the clock is acquired. The
/// lasting margin skips a late frame the frames since have not repeated, but not on the word
/// of the closing frame alone.
#[kio::test]
async fn the_margin_is_the_least_spare_over_a_second() {
	let start = kio::clock::now();
	let mut acquiring = Buffer::new(DELAY);
	acquiring.push(1, arrival(start, 0, "v")).unwrap();
	assert_eq!(acquiring.spare_seen(), None, "no frame has a deadline yet");

	let mut buffer = Buffer::new(DELAY).replay();
	let near = |seen: Option<f64>, expected: Option<f64>| match (seen, expected) {
		(Some(seen), Some(expected)) => (seen - expected).abs() < 1e-6,
		(seen, expected) => seen == expected,
	};
	// When each frame arrives and decodes, and then the margin, the lasting one and the spare seen.
	for (at, decode, margin, lasting, seen) in [
		(0, 0, None, None, 0.100),
		(30, 40, None, None, 0.100),
		(200, 80, None, None, -0.020),
		// It closed the second alone since, and outweighs none of it.
		(1_000, 1_000, Some(-0.020), Some(-0.020), -0.020),
		(1_500, 1_500, Some(-0.020), Some(0.100), -0.020),
		(1_700, 1_600, Some(-0.020), Some(0.000), -0.020),
		(2_500, 2_500, Some(0.000), None, 0.000),
	] {
		let late = at == 200;
		let pushed = buffer
			.push(1, arrival(start.saturating_add(ms(at)), decode, "v"))
			.unwrap();
		assert_eq!(pushed, if late { Push::Late } else { Push::Queued });
		assert!(near(buffer.margin(), margin), "at {at} ms: {:?}", buffer.margin());
		assert!(
			near(buffer.spare_seen(), Some(seen)),
			"at {at} ms: {:?}",
			buffer.spare_seen()
		);
		if lasting.is_some() {
			assert!(
				near(buffer.lasting_margin(), lasting),
				"at {at} ms: {:?}",
				buffer.lasting_margin()
			);
		}
	}
}

#[test]
fn envelope_keeps_the_upper_floor_when_sample_times_cross() {
	let mut points = VecDeque::new();
	for point in [(0.0, 0.0), (3.0, 3.0), (1.0, 2.0), (1.0, -1.0)] {
		sample(&mut points, point);
	}
	assert_eq!(envelope(&points, 3.0), Some((0.5, 3.0)));
}

/// Two floors from the recovery arm's exact audio clock and wandering video lead.
/// Both envelopes interpolate their two samples, so rounding in their equal depths
/// must not make the changing send-ahead look like source clock drift.
#[test]
fn equal_depths_do_not_turn_a_track_lead_into_clock_drift() {
	let audio = VecDeque::from([(97.0, 9.44999008545876e-10), (98.32, 4.143163449267329e-10)]);
	let video = VecDeque::from([(98.726666, 0.6206660009629188), (99.004, 0.5390000015665989)]);
	let steer = Steer {
		phase: audio.clone(),
		tracks: BTreeMap::from([(1, audio), (2, video)]),
		..Steer::default()
	};
	let (rate, _) = steer.measure([1, 2].iter(), 100.284).unwrap();
	assert!(rate.abs() < MAX_DRIFT, "an exact clock measured {rate} off real time");
}

// ---- Admission ----

/// A fill reads each track's available backlog before acquisition selects a clock.
#[kio::test]
async fn acquisition_observes_every_tracks_available_frames() {
	for order in [[1, 2], [2, 1]] {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(HANDOFF);
		buffer.expect([1, 2]);
		// The held first frames reach the jitter buffer before the rest of the fill.
		for track in [1, 2] {
			buffer.push(track, arrival(start, 0, 0)).unwrap();
		}
		for track in order {
			// Video runs ahead of audio. Acquiring partway through either track
			// sees an incomplete backlog and can trim a different starting group.
			let end = if track == 1 { 1_200 } else { 800 };
			for at in (40..=end).step_by(40) {
				assert!(
					!full(&mut buffer, track),
					"the fill must observe the whole backlog: {order:?}"
				);
				let sync = at % 600 == 0;
				let frame = arrival(start, at, at);
				buffer.push(track, Arrival { sync, ..frame }).unwrap();
			}
		}
		assert!(due(&mut buffer).is_empty());
		assert_eq!(buffer.at(0, decode(800)), Some(start.saturating_add(HANDOFF)));
		kio::clock::sleep(HANDOFF).await;
		assert_eq!(due(&mut buffer)[0], 600, "video begins on its 600 ms group");
	}
}

/// Due output and a future tail each stop reads, while another track and a measured lead
/// keep their own admission windows.
#[kio::test]
async fn admission_respects_due_output_the_future_tail_and_each_tracks_lead() {
	let start = kio::clock::now();
	let mut buffer = Buffer::new(DELAY).replay();
	assert!(!full(&mut buffer, 1));
	buffer.push(1, arrival(start, 0, "v0")).unwrap();
	assert!(
		!full(&mut buffer, 1),
		"a frame inside the delay leaves room to read ahead"
	);
	buffer.push(1, arrival(start, 1, "v1")).unwrap();
	assert!(
		full(&mut buffer, 1),
		"the tail is beyond the delay though the front is not due"
	);
	assert!(!full(&mut buffer, 2), "the future tail only stops its own track");
	buffer.leads.insert(1, Leads::new(0.2));
	assert!(!full(&mut buffer, 1), "a track sent ahead keeps its measured lead");
	buffer.push(1, arrival(start, 201, "v201")).unwrap();
	assert!(full(&mut buffer, 1), "the tail is beyond the delay and lead");
	kio::clock::sleep(DELAY).await;
	assert!(full(&mut buffer, 1));
	assert!(
		!full(&mut buffer, 2),
		"another track's due frame does not stop this one"
	);
	assert_eq!(due(&mut buffer), ["v0"]);
	assert!(
		!full(&mut buffer, 1),
		"time advancing opens room in the admission window"
	);

	let mut buffer = Buffer::new(Duration::ZERO);
	buffer.push(1, arrival(start, 0, "v0")).unwrap();
	assert!(full(&mut buffer, 1));

	// Acquisition measures the video's lead before steering starts.
	let mut buffer = Buffer::new(DELAY);
	buffer.expect([1, 2]);
	buffer.push(1, arrival(kio::clock::now(), 300, "v300")).unwrap();
	buffer.push(2, arrival(kio::clock::now(), 0, "a0")).unwrap();
	kio::clock::sleep(DELAY).await;
	assert_eq!(due(&mut buffer), ["a0"]);
	assert!(!full(&mut buffer, 1));
}

/// A sparse future frame reopens input before the frame itself is due.
#[kio::test]
async fn admission_wakes_when_a_future_tail_enters_the_window() {
	let start = kio::clock::now();
	let mut buffer = Buffer::new(HANDOFF).replay();
	buffer.push(1, arrival(start, 0, "first")).unwrap();
	buffer.push(1, arrival(start, 1_500, "future")).unwrap();
	kio::clock::sleep(HANDOFF).await;
	assert_eq!(due(&mut buffer), ["first"]);
	let reopened = kio::wait(|waiter| {
		loop {
			if !buffer.full(&1, waiter) {
				return Poll::Ready(kio::clock::now());
			}
			if buffer.poll_next(waiter).is_pending() {
				return Poll::Pending;
			}
		}
	})
	.await;
	assert_eq!(reopened, start.saturating_add(ms(1_500)));
}

/// What the buffer copies out of a source's backlog is bounded: by the byte budget alone without a
/// clock to judge frames by or when they share one timestamp, and by the time window when they run
/// ahead. An honest track beside one keeps playing in real time.
#[kio::test]
async fn admission_bounds_a_backlog() {
	const BUDGET: usize = 10_000;
	let sized = |at, bytes| Arrival {
		bytes,
		..arrival(kio::clock::now(), at, ())
	};
	let cost = |bytes| bytes + std::mem::size_of::<Arrival<()>>();
	for bytes in [1_000, 0] {
		let mut buffer = Buffer::new(HANDOFF).with_max_bytes(BUDGET);
		for frame in 0..1_024 {
			if full(&mut buffer, 1) {
				break;
			}
			buffer.push(1, sized(frame * 20, bytes)).unwrap();
		}
		assert_eq!(
			buffer.len(),
			BUDGET.div_ceil(cost(bytes)),
			"acquiring {bytes} byte frames"
		);
		assert!(!full(&mut buffer, 2), "the budget is per track");
	}

	let start = kio::clock::now();
	let mut buffer = Buffer::new(HANDOFF).replay().with_max_bytes(BUDGET);
	let (mut honest, mut fast) = (0, 0);
	for step in 0..500u64 {
		let now = step * 20;
		kio::clock::sleep_until(start.saturating_add(ms(now))).await;
		while honest <= now && !full(&mut buffer, 0) {
			buffer.push(0, sized(honest, 0)).unwrap();
			honest += 20;
		}
		while fast <= 3 * now && !full(&mut buffer, 1) {
			buffer.push(1, sized(fast, 0)).unwrap();
			fast += 20;
		}
		// The dense track stamps every frame it has with the current time.
		while !full(&mut buffer, 2) {
			buffer.push(2, sized(now, 1_000)).unwrap();
		}
		let held = |track| buffer.tracks.get(&track).map_or(0, |track| track.queue.len());
		assert!(
			held(0) + held(1) <= 54,
			"a 500 ms window at 20 ms a frame and a lookahead each"
		);
		assert!(
			held(2) <= BUDGET.div_ceil(cost(1_000)),
			"the dense track holds its byte budget"
		);
		due(&mut buffer);
	}
	assert!(honest >= 9_000, "the honest track still read in real time: {honest}");
}

/// A merge puts tracks in decode order however far apart they are read, across a restart and from
/// before any instant the clock can name, reading on within the budget while it is held.
#[kio::test]
async fn a_merge_orders_tracks_read_far_apart() {
	const BUDGET: usize = 10_000;
	let mut buffer = Buffer::new(Duration::ZERO).with_max_bytes(BUDGET).merging();
	let frame = |at, item| arrival(kio::clock::now(), at, item);
	// Years on, so the other track starts before the clock itself did.
	const LATE: u64 = 100_000_000_000;
	assert!(buffer.hold_merge(true));
	buffer.push(1, frame(LATE, LATE)).unwrap();
	buffer.push(1, after(1, frame(LATE + 20, LATE + 20))).unwrap();
	assert!(!full(&mut buffer, 1), "a held track reads on");
	assert!(due(&mut buffer).is_empty(), "the other track owes an earlier frame");
	for at in [0, 20, LATE + 10] {
		buffer.push(2, frame(at, at)).unwrap();
	}
	assert!(buffer.hold_merge(false));
	assert!(!buffer.hold_merge(false), "told of a change once");
	assert!(full(&mut buffer, 1), "what is due goes out before more is read");
	assert_eq!(due(&mut buffer), [0, 20, LATE, LATE + 10, LATE + 20]);

	// Held for good, it lets the earliest go once a track fills its budget.
	buffer.hold_merge(true);
	let mut pushed = 0;
	while !full(&mut buffer, 1) {
		pushed += 1;
		buffer.push(1, frame(LATE + 20 + pushed, pushed)).unwrap();
	}
	assert_eq!(due(&mut buffer), [1]);
	assert!(!full(&mut buffer, 1));
	assert_eq!(buffer.dropped() + buffer.trimmed(), 0);
}

/// A late delta arriving on either side of a cache stall moves queued audio and
/// future video by exactly the same amount. Neither arrival bursts nor reads that
/// take longer than the media is long say anything about the recording's rate.
#[kio::test]
async fn recording_stalls_move_the_whole_clock() {
	for cached in [true, false] {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY);
		buffer.set_playback(Playback::Recording);
		buffer.push(1, arrival(start, 0, "sync")).unwrap();
		kio::clock::sleep(DELAY).await;
		assert_eq!(due(&mut buffer), ["sync"]);
		buffer.push(2, arrival(start, 80, "audio")).unwrap();
		kio::clock::sleep(ms(3040)).await;
		let read = kio::clock::now();
		let arrived = if cached { start } else { read };
		let delta = Arrival {
			read,
			sync: false,
			..arrival(arrived, 40, "delta")
		};
		assert_eq!(buffer.push(1, delta).unwrap(), Push::Queued);
		assert_eq!(due(&mut buffer), ["delta"]);
		assert_eq!(buffer.front_deadline(), Some(read.saturating_add(ms(40))));
		kio::clock::sleep(ms(40)).await;
		assert_eq!(due(&mut buffer), ["audio"]);
		buffer.push(1, arrival(arrived, 5000, "burst")).unwrap();
		assert_eq!(buffer.front_deadline(), Some(read.saturating_add(ms(4960))));
		assert_eq!((buffer.dropped(), buffer.trimmed()), (0, 0));
	}
}

#[kio::test]
async fn a_recorded_restart_keeps_the_last_old_audio_on_its_own_clock() {
	let start = kio::clock::now();
	let mut buffer = Buffer::new(DELAY);
	buffer.set_playback(Playback::Recording);
	buffer.push(1, arrival(start, 0, "video")).unwrap();
	buffer.push(2, arrival(start, 0, "audio")).unwrap();
	kio::clock::sleep(DELAY).await;
	assert_eq!(due(&mut buffer), ["video", "audio"]);
	buffer
		.push(1, after(1, arrival(start, 2_400_000, "new video")))
		.unwrap();
	buffer.push(2, arrival(start, 40, "old audio")).unwrap();
	buffer
		.push(2, after(1, arrival(start, 2_400_000, "new audio")))
		.unwrap();
	kio::clock::sleep(ms(40)).await;
	assert_eq!(
		released(&mut buffer),
		[("old audio", 0), ("new video", 1), ("new audio", 1)]
	);
}

#[kio::test]
async fn a_stall_resumes_at_the_earliest_overdue_recording_frame() {
	let start = kio::clock::now();
	let mut buffer = Buffer::new(DELAY);
	buffer.set_playback(Playback::Recording);
	buffer.push(1, arrival(start, 0, "sync")).unwrap();
	kio::clock::sleep(DELAY).await;
	assert_eq!(due(&mut buffer), ["sync"]);
	buffer.push(2, arrival(start, 40, "early audio")).unwrap();
	kio::clock::sleep(ms(3080)).await;
	let now = kio::clock::now();
	buffer.push(1, arrival(now, 80, "late video")).unwrap();
	assert_eq!(due(&mut buffer), ["early audio"]);
	assert_eq!(buffer.front_deadline(), Some(now.saturating_add(ms(40))));
	kio::clock::sleep(ms(40)).await;
	assert_eq!(due(&mut buffer), ["late video"]);
}

#[kio::test]
async fn a_future_cue_follows_the_recording_across_restarts() {
	let start = kio::clock::now();
	let mut buffer = Buffer::new(DELAY);
	buffer.set_playback(Playback::Recording);
	buffer.expect([1, 2]);
	buffer.push(1, arrival(start, 0, "video")).unwrap();
	buffer.push(2, arrival(start, 0, "audio")).unwrap();
	buffer.push(3, arrival(start, 2_400_040, "first cue")).unwrap();
	kio::clock::sleep(DELAY).await;
	assert_eq!(due(&mut buffer), ["video", "audio"]);
	for key in [1, 2] {
		buffer.push(key, after(1, arrival(start, 2_400_000, "new"))).unwrap();
	}
	assert_eq!(released(&mut buffer), [("new", 1), ("new", 1)]);
	kio::clock::sleep(ms(40)).await;
	assert_eq!(released(&mut buffer), [("first cue", 1)]);
	buffer.push(3, arrival(start, 3_600_080, "next cue")).unwrap();
	for key in [1, 2] {
		buffer.push(key, after(2, arrival(start, 3_600_000, "again"))).unwrap();
	}
	assert_eq!(released(&mut buffer), [("again", 2), ("again", 2)]);
	kio::clock::sleep(ms(80)).await;
	assert_eq!(released(&mut buffer), [("next cue", 2)]);
}

/// The first post-break PCR can precede the first new media key. The cue
/// can arrive on either side of the media track announcing its restart.
#[kio::test]
async fn a_recorded_cue_between_timelines_does_not_play_out_the_gap() {
	for marked in [false, true] {
		for queued in [false, true] {
			let start = kio::clock::now();
			let mut buffer = Buffer::new(DELAY);
			buffer.set_playback(Playback::Recording);
			buffer.expect([1]);
			buffer.push(1, arrival(start, 600_000, "old")).unwrap();
			buffer.push(2, arrival(start, 600_000, "old cue")).unwrap();
			kio::clock::sleep(DELAY).await;
			assert_eq!(due(&mut buffer), ["old", "old cue"]);
			let cue = || Arrival {
				deadline_floor: Some(kio::clock::now()),
				..after(u64::from(marked), arrival(start, 2_400_050, "cue"))
			};
			if queued {
				buffer.push(2, cue()).unwrap();
			}
			buffer.push(1, after(1, arrival(start, 2_400_300, "new"))).unwrap();
			if !queued {
				buffer.push(2, cue()).unwrap();
			}
			assert_eq!(released(&mut buffer), [("cue", 1), ("new", 1)], "{marked} {queued}");
		}
	}
}
