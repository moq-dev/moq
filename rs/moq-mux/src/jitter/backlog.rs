//! A PCR-paced multiplex over a path narrower than it, drained oldest first: the backlog grows
//! until the relay expires each group the delay past its end, as `export ts` subscribes.

use std::time::Duration;

use super::*;

/// The multiplex, about 9.6 Mb/s: 25 fps video, sent [`AHEAD`] of its decode time, and AAC
/// sent as it decodes, grouped by the second.
const FPS: f64 = 25.0;
const AHEAD: f64 = 0.5;
const KEYFRAME: usize = 200_000;
/// The video's bytes a second.
const VIDEO: f64 = 1_184_000.0;
const AUDIO_FPS: f64 = 48_000.0 / 1_024.0;
const AUDIO: usize = 400;
/// A cue's bytes, as an ID3 or SCTE-35 section.
const CUE: usize = 100;
/// From the relay to us, in seconds.
const ONE_WAY: f64 = 0.05;
/// When the export joins, in seconds of the source.
const JOIN: f64 = 10.0;

/// What [`run`] saw.
struct Run {
	/// When a push failed, in seconds of the source, and why.
	err: Option<(f64, Error)>,
	/// How many frames went out, and how many video frames of those decode in the media's last
	/// group or [`STEER`], whichever is longer.
	out: usize,
	tail: usize,
	/// How many frames the relay expired before the path took them.
	expired: usize,
}

struct Frame {
	sent: f64,
	track: u16,
	decode: f64,
	bytes: usize,
	sync: bool,
	/// Its group, which the relay gives up at `expires` s of the source.
	group: u64,
	expires: f64,
}

/// A path: `rate` b/s from `onset` s after the join (wide before it), to an export holding
/// `delay`, the video in groups of `gop` s, the audio in groups of `audio` s, or none, and a
/// cue every `cue` s in a group of its own, or none.
struct Path {
	rate: f64,
	onset: f64,
	delay: f64,
	gop: f64,
	audio: Option<f64>,
	cue: Option<f64>,
}

/// The multiplex's frames over `path`, from the newest group at [`JOIN`] for `secs`, each
/// expiring once the live media runs `max_age` past the end of its group.
fn multiplex(path: &Path, secs: f64, max_age: f64) -> Vec<Frame> {
	let end = JOIN + secs;
	let gop = (path.gop * FPS) as u64;
	let picture = ((VIDEO * gop as f64 / FPS - KEYFRAME as f64) / (gop - 1) as f64) as usize;
	let first = (JOIN * FPS) as u64 / gop * gop;
	let video = (first..(end * FPS) as u64).map(|k| {
		let decode = k as f64 / FPS;
		let ends = ((k / gop + 1) * gop) as f64 / FPS;
		Frame {
			sent: decode - AHEAD,
			track: 1,
			decode,
			bytes: if k % gop == 0 { KEYFRAME } else { picture },
			sync: k % gop == 0,
			group: k / gop,
			// The relay's newest frame is the video, sent ahead.
			expires: ends + max_age - AHEAD,
		}
	});
	let start = first as f64 / FPS;
	let audio = (start * AUDIO_FPS).ceil() as u64..(end * AUDIO_FPS) as u64;
	let audio = path.audio.into_iter().flat_map(|length| {
		audio.clone().map(move |k| {
			let decode = k as f64 / AUDIO_FPS;
			let group = (decode / length).floor();
			Frame {
				sent: decode,
				track: 2,
				decode,
				bytes: AUDIO,
				sync: true,
				group: group as u64,
				// Each track's groups age against its own newest frame.
				expires: (group + 1.0) * length + max_age,
			}
		})
	});
	let cues = path.cue.into_iter().flat_map(|every| {
		((start / every).ceil() as u64..(end / every) as u64).map(move |k| {
			let decode = k as f64 * every;
			Frame {
				sent: decode,
				track: 3,
				decode,
				bytes: CUE,
				sync: true,
				group: k,
				expires: decode + max_age,
			}
		})
	});
	let mut frames: Vec<Frame> = video.chain(audio).chain(cues).collect();
	frames.sort_by(|a, b| a.sent.total_cmp(&b.sent));
	frames
}

/// Run `secs` of the multiplex over `path`, oldest group first, from its newest group at [`JOIN`],
/// whose relay expires a group once the live media runs `max_age` past its end; the path widens
/// again `widens` s in. The export hears of a skip with the next frame of the track it cost, and
/// of a group with its first frame the path delivers.
async fn run(path: &Path, max_age: f64, widens: f64, secs: f64) -> Run {
	let delay = Duration::from_secs_f64(path.delay);
	// What the path takes, in the order the relay sends it: a frame of a group the relay gave up
	// before the path finished it is lost, and the path is busy until then.
	let mut busy = JOIN;
	let mut arrivals = Vec::new();
	let mut expired = 0;
	let mut skipped = [false; 3];
	let mut groups = [None; 3];
	for frame in multiplex(path, secs, max_age) {
		let begin = busy.max(frame.sent);
		let narrow = (JOIN + path.onset..JOIN + widens).contains(&begin);
		let rate = if narrow { path.rate } else { 1e9 };
		let done = begin + frame.bytes as f64 * 8.0 / rate;
		let skip = &mut skipped[frame.track as usize - 1];
		if done > frame.expires {
			expired += 1;
			*skip = true;
			busy = busy.max(frame.expires);
			continue;
		}
		busy = done;
		// The first of its group the path delivers opens it, as the export reads it.
		let opens = groups[frame.track as usize - 1].replace(frame.group) != Some(frame.group);
		let delivered = Delivered {
			opens,
			gap: std::mem::take(skip),
		};
		arrivals.push((done + ONE_WAY, delivered, frame));
	}
	arrivals.sort_by(|a, b| a.0.total_cmp(&b.0));

	let origin = kio::clock::now();
	let clock = kio::clock::Deadlines::new(origin);
	let _entered = clock.enter();
	let at = |secs: f64| origin.saturating_add(Duration::from_secs_f64(secs));
	let mut buffer = Buffer::new(delay);
	buffer.expect(
		[Some(1), path.audio.map(|_| 2), path.cue.map(|_| 3)]
			.into_iter()
			.flatten(),
	);
	let waiter = kio::Waiter::noop();
	let mut run = Run {
		err: None,
		out: 0,
		tail: 0,
		expired,
	};
	let tail = JOIN + secs - STEER.as_secs_f64().max(path.gop);
	let take = |buffer: &mut Buffer<u16, ()>, run: &mut Run, now: f64| {
		while let Poll::Ready(next) = buffer.poll_next(&waiter) {
			match next {
				Ok(ready) => {
					run.out += 1;
					run.tail += usize::from(ready.track == 1 && ready.decode.as_nanos() as f64 / 1e9 >= tail);
				}
				Err(err) => {
					run.err.get_or_insert((now, err));
					return;
				}
			}
		}
	};
	for (arrived, delivered, frame) in arrivals {
		while let Some(due) = buffer.next_deadline().filter(|due| *due < at(arrived)) {
			clock.advance(due.max(clock.now()));
			take(&mut buffer, &mut run, arrived);
		}
		if run.err.is_some() {
			return run;
		}
		clock.advance(at(arrived).max(clock.now()));
		let arrival = Arrival {
			arrived: at(arrived),
			read: at(arrived),
			deadline_floor: None,
			decode: Decode::from_nanos((frame.decode * 1e9).round() as i128),
			restart: 0,
			sync: frame.sync,
			leading: false,
			bytes: frame.bytes,
			delivered,
			item: (),
		};
		if let Err(err) = buffer.push(frame.track, arrival) {
			run.err = Some((frame.decode, err));
			return run;
		}
		take(&mut buffer, &mut run, frame.decode);
	}
	while run.err.is_none()
		&& let Some(due) = buffer.next_deadline()
	{
		clock.advance(due.max(clock.now()));
		take(&mut buffer, &mut run, JOIN + secs);
	}
	run
}

/// The paths `export ts` was measured over, 6 or 8 Mb/s under the 9.6 Mb/s multiplex with 1 s
/// groups, from the join or after a minute on a wide path; and groups six and twenty times the
/// delay, the longer beside audio and cues grouped on their own.
const NARROW: [Path; 10] = [
	Path {
		rate: 6e6,
		onset: 0.0,
		delay: 5.75,
		gop: 1.0,
		audio: Some(1.0),
		cue: None,
	},
	Path {
		rate: 8e6,
		onset: 0.0,
		delay: 5.75,
		gop: 1.0,
		audio: Some(1.0),
		cue: None,
	},
	Path {
		rate: 8e6,
		onset: 0.0,
		delay: 11.71,
		gop: 1.0,
		audio: Some(1.0),
		cue: None,
	},
	Path {
		rate: 8e6,
		onset: 60.0,
		delay: 2.0,
		gop: 1.0,
		audio: Some(1.0),
		cue: None,
	},
	Path {
		rate: 6e6,
		onset: 60.0,
		delay: 5.75,
		gop: 1.0,
		audio: Some(1.0),
		cue: None,
	},
	Path {
		rate: 6e6,
		onset: 0.0,
		delay: 1.0,
		gop: 6.0,
		audio: Some(1.0),
		cue: None,
	},
	// Groups twenty times the delay, the video alone and joined at a group's start: no group
	// ends, so none can expire, until the lag is far past the delay.
	Path {
		rate: 6e6,
		onset: 0.0,
		delay: 0.5,
		gop: 10.0,
		audio: None,
		cue: None,
	},
	// The same with the audio in groups as long, whose every frame is a sync frame but opens no
	// group.
	Path {
		rate: 6e6,
		onset: 0.0,
		delay: 0.5,
		gop: 10.0,
		audio: Some(10.0),
		cue: None,
	},
	// The same with a cue every 3 s: a cue's group says nothing of the video's, which the relay
	// expires only once it has a successor of its own.
	Path {
		rate: 6e6,
		onset: 0.0,
		delay: 0.5,
		gop: 10.0,
		audio: Some(10.0),
		cue: Some(3.0),
	},
	// The same with the audio in 1 s groups, whose every frame opens one.
	Path {
		rate: 6e6,
		onset: 0.0,
		delay: 0.5,
		gop: 10.0,
		audio: Some(1.0),
		cue: None,
	},
];

fn case(path: &Path) -> String {
	let Path {
		rate,
		onset,
		delay,
		gop,
		audio,
		cue,
	} = path;
	format!(
		"{rate} b/s from {onset} s, {delay} s delay, {gop} s groups, audio in {audio:?} s groups, cues every {cue:?} s"
	)
}

/// The relay expires what the path cannot deliver within the delay, so the backlog stops growing
/// within a group of it: the export loses those pictures, and those late behind the backlog, and
/// carries on to the end, through the rate window that read the backlog's growth as a source far
/// slower than ours.
#[tokio::test(start_paused = true)]
async fn a_narrow_path_drained_oldest_first_loses_only_late_pictures() {
	for path in &NARROW {
		let case = case(path);
		let secs = RATE_WINDOW + 120.0;
		let run = run(path, path.delay, secs, secs).await;
		assert!(run.err.is_none(), "{case}: {:?}", run.err);
		assert!(run.expired > 0, "{case}: the relay expired nothing");
		assert!(
			run.tail > 0,
			"{case}: no video went out at the end ({} frames in all)",
			run.out
		);
	}
}

/// The same paths where nothing expires, as a subscription reaching back into history: the
/// backlog grows without end, as a source far slower than ours does, and the export fails on it,
/// as drift or, where each frame lags the last past the step a hold suspects, as a lag.
#[tokio::test(start_paused = true)]
async fn a_narrow_path_whose_backlog_never_expires_fails() {
	for path in &NARROW {
		let case = case(path);
		let run = run(path, f64::INFINITY, 300.0, 300.0).await;
		assert_eq!(run.expired, 0, "{case}");
		assert!(
			matches!(run.err, Some((_, Error::Drift { .. } | Error::Lag))),
			"{case}: {:?}",
			run.err
		);
	}
}

/// The same paths widening again after minutes: the backlog drains, its pictures reaching us
/// further ahead of the clock than the ones the relay expired, and the export carries on.
#[tokio::test(start_paused = true)]
async fn a_narrow_path_that_widens_again_carries_on() {
	for path in &NARROW {
		let case = case(path);
		let run = run(path, path.delay, 400.0, 600.0).await;
		assert!(run.err.is_none(), "{case}: {:?}", run.err);
		assert!(run.tail > 0, "{case}: no video went out at the end");
	}
}
