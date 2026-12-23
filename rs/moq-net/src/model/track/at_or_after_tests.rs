//! [`Producer::at_or_after`] against the append it answers for. `js/net/src/at-or-after.test.ts`
//! replays the same fixture and checks the same property.

use bytes::Bytes;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use super::*;

/// What a track holds before the clock is read, in its own ticks.
#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Op {
	/// The frames of a group appended at the first.
	append: Vec<u64>,
	/// The frames of a group created at the first, in any order.
	create: Vec<u64>,
	/// The exclusive end either group finishes at.
	end: Option<u64>,
	drop: Option<(u64, u64)>,
	skip: Option<(u64, u64)>,
	/// The start of a group the cache lets go of.
	evict: Option<u64>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
	name: String,
	timescale: u64,
	ops: Vec<Op>,
	/// The clock's value and scale.
	at: (u64, u64),
	expected: (u64, u64),
}

fn timed(units: u64) -> Producer {
	let info = Info::default().with_timescale(Timescale::new(units).unwrap());
	Producer::new(Arc::new(broadcast::Info::default()), "test", info)
}

fn frame(track: &Producer, tick: u64) -> frame::Frame {
	let at = Timestamp::new(tick, track.info().timescale.unwrap()).unwrap();
	frame::Frame::new(at, Bytes::from_static(b"x"))
}

/// Apply `op`, returning the group it left open. A step the track refuses changes nothing.
fn apply(track: &Producer, op: &Op) -> Option<group::Producer> {
	let requests = track.requests();
	if let Some((start, end)) = op.drop {
		requests.drop_groups(start..end).unwrap();
	}
	if let Some((start, end)) = op.skip {
		requests.skip_groups(start..end);
	}
	if let Some(start) = op.evict {
		track.evict(start);
	}
	let (first, rest, group) = match (&op.append[..], &op.create[..]) {
		([first, rest @ ..], _) => (*first, rest, track.append_group(frame(track, *first))),
		(_, [first, rest @ ..]) => (*first, rest, requests.create_group(frame(track, *first))),
		_ => return None,
	};
	let mut group = group.ok()?;
	let mut latest = first;
	for &tick in rest {
		group.write_frame(frame(track, tick)).ok()?;
		latest = tick;
	}
	match op.end {
		Some(end) => {
			drop(group.finish_at(end.max(latest)));
			None
		}
		None => Some(group),
	}
}

#[test]
fn matches_the_shared_cases() {
	let cases: Vec<Case> = serde_json::from_str(include_str!("../../../fixtures/at-or-after.json")).unwrap();
	for case in cases {
		let track = timed(case.timescale);
		let _open: Vec<_> = case.ops.iter().filter_map(|op| apply(&track, op)).collect();
		let at = Timestamp::from_scale(case.at.0, case.at.1).unwrap();
		let got = track.at_or_after(at).unwrap();
		assert_eq!(
			(got.value(), got.scale().unwrap().as_u64()),
			case.expected,
			"{}",
			case.name
		);
		let _accepted = track
			.append_group(frame::Frame::new(got, Bytes::new()))
			.unwrap_or_else(|err| panic!("{}: {err}", case.name));
	}
}

/// Groups `from` at a time, with rising frames and maybe an end a few ticks past the last.
fn group() -> impl Strategy<Value = (Vec<u64>, Option<u64>)> {
	(
		0u64..60,
		proptest::collection::vec(0u64..4, 0..4),
		proptest::option::of(0u64..8),
	)
		.prop_map(|(start, steps, end)| {
			let mut frames = vec![start];
			for step in steps {
				frames.push(frames[frames.len() - 1] + step);
			}
			let end = end.map(|past| frames[frames.len() - 1] + past);
			(frames, end)
		})
}

fn op() -> impl Strategy<Value = Op> {
	let run = || (0u64..70, 1u64..12).prop_map(|(start, len)| Some((start, start + len)));
	prop_oneof![
		4 => group().prop_map(|(append, end)| Op { append, end, ..Default::default() }),
		2 => group().prop_map(|(create, end)| Op { create, end, ..Default::default() }),
		1 => run().prop_map(|drop| Op { drop, ..Default::default() }),
		1 => run().prop_map(|skip| Op { skip, ..Default::default() }),
		1 => (0u64..60).prop_map(|start| Op { evict: Some(start), ..Default::default() }),
	]
}

proptest::proptest! {
	/// Whatever a track holds, the next append takes what the helper returns, and refuses every
	/// tick the helper moved past.
	#[test]
	fn the_next_append_takes_it(ops in proptest::collection::vec(op(), 0..12), clock in 0u64..80_000) {
		let track = timed(1000);
		let _open: Vec<_> = ops.iter().filter_map(|op| apply(&track, op)).collect();
		let at = Timestamp::from_micros(clock).unwrap();
		let got = track.at_or_after(at).unwrap();
		let tick = track.info().rescale(got).unwrap().value();
		let read = clock / 1000;
		if tick == read {
			prop_assert_eq!(got, at);
			prop_assert_eq!(got.scale(), at.scale());
		}
		for refused in read..tick {
			// Refused before the append records anything, so the track is as it was.
			prop_assert!(track.append_group(frame(&track, refused)).is_err(), "{} fits before {}", refused, tick);
		}
		track
			.append_group(frame::Frame::new(got, Bytes::new()))
			.map(drop)
			.map_err(|err| TestCaseError::fail(format!("{tick}: {err}")))?;
	}
}

#[test]
fn an_untimed_track_or_a_mismatched_time_is_refused() {
	let mismatch = |res| matches!(res, Err(Error::Stream(StreamError::TimestampMismatch)));
	let untimed = Producer::new(Arc::new(broadcast::Info::default()), "test", None);
	assert!(mismatch(untimed.at_or_after(Timestamp::unscaled(3))));
	assert!(mismatch(untimed.at_or_after(Timestamp::from_millis(3).unwrap())));
	assert!(mismatch(timed(1000).at_or_after(Timestamp::unscaled(3))));
}

#[test]
fn a_track_at_its_last_tick_has_nothing_after_it() {
	let track = timed(1000);
	let last = (1 << 61) - 1;
	let _open = track.append_group(frame(&track, last)).unwrap();
	assert!(matches!(
		track.at_or_after(Timestamp::from_millis(5).unwrap()),
		Err(Error::Stream(StreamError::TimestampMismatch))
	));
}

/// Counts the warnings and debug lines a track logs.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<(tracing::Level, String)>>>);

impl tracing::Subscriber for Lines {
	fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
		true
	}
	fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
		tracing::span::Id::from_u64(1)
	}
	fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
	fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
	fn event(&self, event: &tracing::Event<'_>) {
		struct Text(String);
		impl tracing::field::Visit for Text {
			fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
				self.0 += &format!("{field}={value:?} ");
			}
		}
		let mut text = Text(String::new());
		event.record(&mut text);
		if text.0.contains("moved a timestamp") {
			self.0.lock().unwrap().push((*event.metadata().level(), text.0));
		}
	}
	fn enter(&self, _: &tracing::span::Id) {}
	fn exit(&self, _: &tracing::span::Id) {}
}

#[test]
fn only_the_first_move_warns() {
	let lines = Lines::default();
	tracing::subscriber::with_default(lines.clone(), || {
		let track = timed(1000);
		let at = Timestamp::from_millis(5).unwrap();
		track.at_or_after(at).unwrap();
		assert!(lines.0.lock().unwrap().is_empty(), "a time that fits is quiet");
		let _open = track.append_group(frame::Frame::new(at, Bytes::new())).unwrap();
		track.at_or_after(at).unwrap();
		// Clones share the track, so they share its one warning.
		track.clone().at_or_after(at).unwrap();
	});
	let lines = lines.0.lock().unwrap();
	let levels: Vec<_> = lines.iter().map(|(level, _)| *level).collect();
	assert_eq!(levels, [tracing::Level::WARN, tracing::Level::DEBUG]);
	assert!(lines[0].1.contains("track=test"), "{}", lines[0].1);
}
