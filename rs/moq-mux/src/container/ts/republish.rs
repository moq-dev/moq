//! One program of a multiplex, republished on its path whenever the source changes.

use std::collections::VecDeque;

use bytes::Bytes;

use super::error::{Error, Result};
use super::{Ext, Import, Step, stats};
use crate::catalog;

/// Imports one program of a multiplex as a broadcast on `origin`, republishing the path under a
/// new identity each time the source changes.
///
/// The single-program sibling of [`Programs`](super::Programs). Each identity is created hidden
/// and announced once its catalog first goes out: a relay queries a broadcast's tracks the moment
/// it is announced, so one announced any sooner would be asked for tracks it cannot serve yet.
///
/// A change of source is a [`Step`]: the source's clock moving onto another timeline, or its PAT
/// naming another program, as [`Import::decode_at`] judges it. [`decode_at`](Self::decode_at) then
/// finishes the identity before the step, withdrawing it, and opens the next under a new
/// identity, returning the step as [`Republished`]. Nothing crosses it but the measured mux rate:
/// the new catalog records it from its first media rather than holding for a fresh measurement
/// window, since the multiplex is the same. The new identity waits for the source's own PAT, PMT
/// and next keyframe.
pub struct Republish {
	target: Target,
	identity: Identity,
	/// The input after the last step, which the current identity has not read yet, oldest first,
	/// each chunk with when the transport says it was sent.
	held: VecDeque<(Bytes, Option<kio::clock::Wall>)>,
}

/// The source changed, so [`Republish`] finished the identity before the change and opened the
/// next one, hidden until its catalog goes out.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Republished {
	/// How the source changed.
	pub step: Step,
	/// What the finished identity's elementary streams delivered; see [`Import::stats`].
	pub stats: stats::Snapshot,
}

/// Where and how each identity publishes.
struct Target {
	origin: moq_net::origin::Producer,
	name: moq_net::Path,
	config: catalog::Config,
	program: Option<u16>,
}

impl Target {
	/// Open an identity with `options`, its catalog recording `mux_rate` when the multiplex was
	/// measured already.
	fn open(&self, options: moq_net::origin::RouteOptions, mux_rate: Option<u64>) -> Result<Identity> {
		let route = self.origin.route(self.name.as_str(), options)?;
		// TS carries undecoded elementary streams verbatim, so the catalog carries the `mpegts`
		// extension.
		let mut initial = catalog::hang::Catalog::<Ext>::default();
		initial.ext.mpegts.mux_rate = mux_rate;
		let config = self.config.clone().with_catalog(initial);
		let catalog = catalog::Producer::new(&mut route.broadcast().clone(), config)?;
		let mut import = Import::new(route.broadcast().clone(), catalog.reserve());
		if let Some(program) = self.program {
			import = import.with_program(program);
		}
		let pending = Some(route.broadcast().consume().track(hang::Catalog::DEFAULT_NAME)?);
		Ok(Identity {
			route,
			import,
			catalog,
			pending,
		})
	}
}

/// One identity of the broadcast.
struct Identity {
	/// Created hidden: dropping it retracts the broadcast the importer fills.
	route: moq_net::origin::Route,
	import: Import<Ext>,
	catalog: catalog::Producer<Ext>,
	/// The catalog track until the catalog first goes out, when the route announces.
	pending: Option<moq_net::track::Consumer>,
}

impl Identity {
	/// Announce the broadcast once its catalog has gone out, returning whether it has.
	fn announce_if_listed(&mut self) -> Result<bool> {
		listed(&mut self.pending, &self.route)
	}

	/// Finish the media tracks, then the catalog while it still lists them, dropping both on a
	/// failure.
	///
	/// The `last` identity announces if its drain released the first catalog, and fails when the
	/// input declared no track. One a step ended is withdrawn as it drops, so it does neither: a
	/// source can step before its first catalog goes out, such as within the mux rate's window.
	fn finish(mut self, last: bool) -> Result<Finished> {
		let import = self.import.finish()?;
		// The drain at end of input can release the first catalog. Without one the input declared
		// no track, and announcing would only advertise an empty broadcast.
		let declared = match last {
			true => listed(&mut self.pending, &self.route).and_then(|declared| match declared {
				true => Ok(()),
				false => Err(Error::Empty("it declared a track")),
			}),
			false => Ok(()),
		};
		declared.and_then(|()| Ok(self.catalog.finish()?))?;
		Ok(Finished {
			import,
			_catalog: self.catalog,
			route: self.route,
		})
	}

	/// Finish already-decoded media and the catalog without announcing a hidden broadcast or
	/// failing when no track was declared yet.
	fn finish_partial(mut self) -> Result<Finished> {
		let import = self.import.finish_partial()?;
		self.catalog.finish()?;
		Ok(Finished {
			import,
			_catalog: self.catalog,
			route: self.route,
		})
	}
}

impl Republish {
	/// Import the multiplex onto `name`, its catalogs built from `config`, publishing the first
	/// identity as `identity` and each after it under a fresh one. The first is created now, so
	/// its [`catalog`](Self::catalog) can be filled before any input.
	///
	/// Pass [`Identity::random`](moq_net::Identity::random) unless the identity is shared, such as
	/// across a run's broadcasts; see [`RouteOptions::with_identity`](moq_net::origin::RouteOptions::with_identity).
	pub fn new(
		origin: moq_net::origin::Producer,
		name: impl Into<moq_net::Path>,
		identity: moq_net::Identity,
		config: catalog::Config,
	) -> Result<Self> {
		let target = Target {
			origin,
			name: name.into(),
			config,
			program: None,
		};
		let options = moq_net::origin::RouteOptions::hidden().with_identity(identity, 0);
		let identity = target.open(options, None)?;
		Ok(Self {
			target,
			identity,
			held: VecDeque::new(),
		})
	}

	/// Import only the program with this PAT program number; see [`Import::with_program`].
	pub fn with_program(mut self, program: u16) -> Self {
		self.target.program = Some(program);
		self.identity.import = self.identity.import.with_program(program);
		self
	}

	/// The current identity's broadcast, such as for a track of the caller's own.
	pub fn broadcast(&self) -> &moq_net::broadcast::Producer {
		self.identity.route.broadcast()
	}

	/// The current identity's catalog. Sections set before the importer declares a track ride
	/// the first catalog; set them again on each new identity after [`Republished`].
	pub fn catalog(&self) -> &catalog::Producer<Ext> {
		&self.identity.catalog
	}

	/// The current identity's publisher identity.
	pub fn identity(&self) -> moq_net::Identity {
		self.identity.route.identity()
	}

	/// Demux a chunk of the multiplex into the current identity, announcing it once its catalog
	/// goes out. A trailing partial packet is retained for the next call.
	///
	/// A change of source finishes the identity there and opens the next, returning
	/// [`Republished`] before the next reads anything: the rest of `data` is held for it, read at
	/// the start of the next call. Call again, with no data if there is none, until it returns
	/// `None`. A failure to finish the identity before the step returns that failure, with the
	/// next identity current.
	///
	/// `sent` is when the transport says `data` was sent, as one that holds input (SRT's receive
	/// latency) knows; see [`Import::decode_at`]. Each identity's first timestamp places its clock
	/// at the send time of the input that carried it, instead of at its arrival. Input held while
	/// a step is judged keeps the send time of each chunk it came in, so the identity opened at the
	/// step starts at its own first timestamp's send time, however long the step was judged.
	pub fn decode_at(&mut self, data: &[u8], sent: Option<kio::clock::Wall>) -> Result<Option<Republished>> {
		// Behind held input, `data` queues with its own send time, so a step in it starts the next
		// identity there.
		let data = if self.held.is_empty() || data.is_empty() {
			data
		} else {
			self.held.push_back((Bytes::copy_from_slice(data), sent));
			&[]
		};
		while let Some((chunk, sent)) = self.held.pop_front() {
			if let Some(republished) = self.feed(&chunk, sent)? {
				return Ok(Some(republished));
			}
		}
		self.feed(data, sent)
	}

	/// [`decode_at`](Self::decode_at) with no send time.
	#[deprecated(note = "use `decode_at(data, None)`")]
	pub fn decode(&mut self, data: &[u8]) -> Result<Option<Republished>> {
		self.decode_at(data, None)
	}

	/// Demux `data`, sent at `sent`, into the current identity, or republish at the step it
	/// reaches.
	fn feed(&mut self, data: &[u8], sent: Option<kio::clock::Wall>) -> Result<Option<Republished>> {
		let Some(restart) = self.identity.import.decode_or_restart(data, sent)? else {
			self.identity.announce_if_listed()?;
			return Ok(None);
		};
		self.republish(restart).map(Some)
	}

	/// No input follows: read what the current identity held while judging a step, and
	/// republish at a step it reaches.
	fn settle(&mut self) -> Result<Option<Republished>> {
		match self.identity.import.settle()? {
			Some(restart) => self.republish(restart).map(Some),
			None => Ok(None),
		}
	}

	/// Finish the current identity before `restart`'s step and open the next, holding the input
	/// from the step on for it.
	fn republish(&mut self, restart: super::Restart) -> Result<Republished> {
		let mux_rate = self.identity.catalog.snapshot().ext.mpegts.mux_rate;
		let next = self.target.open(moq_net::origin::RouteOptions::hidden(), mux_rate)?;
		// Ahead of any input still queued, which came after the chunks the step was judged over.
		for chunk in restart.remainder.into_iter().rev() {
			self.held.push_front(chunk);
		}
		// The finished identity ends as it drops, withdrawing its announcement.
		let finished = std::mem::replace(&mut self.identity, next).finish(false)?;
		Ok(Republished {
			step: restart.step,
			stats: finished.stats(),
		})
	}

	/// What every elementary stream of the current identity has delivered; see [`Import::stats`].
	pub fn stats(&self) -> stats::Snapshot {
		self.identity.import.stats()
	}

	/// Finish the current identity's media tracks, then its catalog while it still lists them,
	/// and return the [`Finished`] broadcast.
	///
	/// Input still held after a [`Republished`], or while a step was judged, is read first,
	/// republishing again at any step in it. Fails when the input ended before the identity
	/// declared a track, so nothing was announced. A finish that fails drops every track
	/// unfinished.
	pub fn finish(mut self) -> Result<Finished> {
		loop {
			let next = match self.decode_at(&[], None) {
				Ok(None) => self.settle(),
				next => next,
			};
			match next {
				Ok(Some(republished)) => {
					tracing::warn!(step = %republished.step, "the source changed at end of input; republishing")
				}
				Ok(None) => return self.identity.finish(true),
				Err(err) => return Err(err),
			}
		}
	}

	/// Finish the current identity at the last complete media while cooperatively stopping an
	/// import.
	///
	/// Unlike [`finish`](Self::finish), this discards unfinished PES packets, unclosed video
	/// access units, and input held after a source step, and succeeds without announcing if the
	/// current identity has not declared a track yet.
	pub fn finish_partial(mut self) -> Result<Finished> {
		self.held.clear();
		self.identity.finish_partial()
	}
}

/// Announce `route` once the catalog track `pending` has a group, returning whether it has.
pub(super) fn listed(pending: &mut Option<moq_net::track::Consumer>, route: &moq_net::origin::Route) -> Result<bool> {
	let Some(listed) = pending else {
		return Ok(true);
	};
	if !matches!(
		listed.poll_largest(&kio::Waiter::noop()),
		std::task::Poll::Ready(Some(_))
	) {
		return Ok(false);
	}
	route.announce()?;
	*pending = None;
	Ok(true)
}

/// A [`Republish`] [finished](Republish::finish): every track of its last identity has ended,
/// and they stay servable while it is held.
#[must_use = "dropping it releases the tracks and withdraws the broadcast"]
pub struct Finished {
	import: super::Finished<Ext>,
	_catalog: catalog::Producer<Ext>,
	route: moq_net::origin::Route,
}

impl Finished {
	/// The finished broadcast, such as for a [`Linger`](crate::Linger).
	pub fn broadcast(&self) -> &moq_net::broadcast::Producer {
		self.route.broadcast()
	}

	/// What every elementary stream delivered; see [`Import::stats`].
	pub fn stats(&self) -> stats::Snapshot {
		self.import.stats()
	}
}

#[cfg(test)]
mod tests {
	use super::super::step_test::{SWITCH, flagged_switch, shift};
	use super::*;

	/// 5 s of H.264 and AAC at a constant 400 kb/s, so the first identity measures a rate.
	const CLIP: &[u8] = include_bytes!("test_data/bbb5s_cbr.ts");

	/// A republisher on a fresh origin.
	fn open() -> Republish {
		let origin = crate::source::produce_origin();
		Republish::new(
			origin,
			moq_net::Path::from_static("demo"),
			moq_net::Identity::random(),
			catalog::Config::default(),
		)
		.unwrap()
	}

	/// The wall clock of the current identity's PTS zero, in microseconds.
	fn clock(republish: &Republish) -> u128 {
		let clock = republish.catalog().snapshot().sync.clock.expect("a clock");
		clock.wall().as_micros().unwrap()
	}

	/// Decode `data`, sent `lag` ago when given, returning whether it republished.
	fn decode(republish: &mut Republish, data: &[u8], lag: Option<std::time::Duration>) -> bool {
		let sent = lag.map(|lag| kio::clock::wall().checked_sub(lag).expect("a send time"));
		republish.decode_at(data, sent).unwrap().is_some()
	}

	/// Whether `stats` counts a delivered unit.
	fn delivered(stats: &stats::Snapshot) -> bool {
		stats.streams.values().any(|stream| stream.units > 0)
	}

	/// A switch to an encoder whose clock started hours earlier comes back from `decode_at` as a
	/// value. The identity before it finishes, and the next opens under a new identity, its
	/// catalog carrying the measured mux rate, hidden until that catalog goes out. However the
	/// input is split, the next identity reads it from the step on.
	#[test]
	fn a_switch_republishes_under_a_new_identity_with_the_rate() {
		let _clock = crate::clock::mock();
		let open = || {
			let origin = crate::source::produce_origin();
			Republish::new(
				origin,
				moq_net::Path::from_static("demo"),
				moq_net::Identity::random(),
				catalog::Config::default(),
			)
			.unwrap()
		};
		let mut measured = open();
		assert!(measured.decode_at(CLIP, None).unwrap().is_none());
		let rate = measured.catalog().snapshot().ext.mpegts.mux_rate;
		assert!(rate.is_some(), "the clip measures a rate");

		let mut data = CLIP.to_vec();
		data.extend(shift(CLIP, |_| -SWITCH));
		for chunk in [data.len(), 188 * 7, 1_000] {
			let mut republish = open();
			let first = republish.identity();
			let mut republished = Vec::new();
			for piece in data.chunks(chunk) {
				let mut next = republish.decode_at(piece, None).unwrap();
				while let Some(step) = next {
					assert!(
						!republish.identity.route.is_announced(),
						"{chunk}: announced before its catalog"
					);
					assert_eq!(
						republish.catalog().snapshot().ext.mpegts.mux_rate,
						rate,
						"{chunk}: the next catalog carries the measured rate"
					);
					republished.push(step);
					next = republish.decode_at(&[], None).unwrap();
				}
			}
			let [step] = &republished[..] else {
				panic!("{chunk}: one switch: {republished:?}");
			};
			assert!(
				matches!(step.step, Step::Rewind { flagged: false, .. }),
				"{chunk}: {step:?}"
			);
			assert!(delivered(&step.stats), "{chunk}: the first identity's counts");
			assert_ne!(republish.identity(), first, "{chunk}: a new identity");
			assert!(
				republish.identity.route.is_announced(),
				"{chunk}: the next identity announced with its catalog"
			);
			let finished = republish.finish().unwrap();
			assert!(
				delivered(&finished.stats()),
				"{chunk}: the next identity read the input after the step"
			);
		}
	}

	/// A transport that says when each input was sent places each identity's clock at that send
	/// time. The identity opened at a step starts at the send time of the input carrying its first
	/// timestamp, though the step was judged over later input sent at another time.
	#[kio::test]
	async fn a_switch_places_the_next_clock_at_the_send_time() {
		let switched = shift(CLIP, |_| -SWITCH);
		let mut found = open();
		assert!(found.decode_at(CLIP, None).unwrap().is_none());
		// Split at the packet that decides the step, so judging it waits on the second part.
		let decided = switched
			.chunks(188)
			.position(|packet| found.decode_at(packet, None).unwrap().is_some())
			.expect("a switch");
		let (holding, after) = switched.split_at(decided * 188);

		// The wall clock of each identity's PTS zero, with each part sent `lags[i]` ago when given.
		let clocks = |lags: [Option<std::time::Duration>; 3]| {
			let mut republish = open();
			assert!(!decode(&mut republish, CLIP, lags[0]));
			let first = clock(&republish);
			assert!(!decode(&mut republish, holding, lags[1]), "the step is still judged");
			assert!(decode(&mut republish, after, lags[2]), "a switch");
			assert!(!decode(&mut republish, &[], None));
			[first, clock(&republish)]
		};

		let secs = std::time::Duration::from_secs;
		let arrived = clocks([None; 3]);
		let sent = clocks([Some(secs(60)), Some(secs(40)), Some(secs(20))]);
		assert_eq!(arrived[0] - sent[0], secs(60).as_micros(), "the first identity");
		assert_eq!(
			arrived[1] - sent[1],
			secs(40).as_micros(),
			"the next identity starts at the send time of the part holding the step"
		);
	}

	/// Input held while a step is judged keeps the send time of each chunk it came in: a later
	/// step in a later chunk starts the identity after it at that chunk's send time.
	#[kio::test]
	async fn a_step_in_input_held_while_judging_keeps_its_chunks_send_time() {
		let switched = shift(CLIP, |_| -SWITCH);
		let mut found = open();
		assert!(found.decode_at(CLIP, None).unwrap().is_none());
		// Split at the packet that decides the step, so judging it waits on the second part, which
		// goes forward to the first encoder again.
		let decided = switched
			.chunks(188)
			.position(|packet| found.decode_at(packet, None).unwrap().is_some())
			.expect("a switch");
		let (holding, after) = switched.split_at(decided * 188);
		let mut after = after.to_vec();
		after.extend(CLIP);

		// The wall clock of the last identity's PTS zero, with each part sent `lags[i]` ago when
		// given.
		let last = |lags: [Option<std::time::Duration>; 3]| {
			let mut republish = open();
			assert!(!decode(&mut republish, CLIP, lags[0]));
			assert!(!decode(&mut republish, holding, lags[1]), "the step is still judged");
			assert!(decode(&mut republish, &after, lags[2]), "back");
			assert!(decode(&mut republish, &[], None), "forward, in the second part");
			assert!(!decode(&mut republish, &[], None));
			clock(&republish)
		};

		let secs = std::time::Duration::from_secs;
		let arrived = last([None; 3]);
		let sent = last([Some(secs(60)), Some(secs(40)), Some(secs(20))]);
		assert_eq!(
			arrived - sent,
			secs(20).as_micros(),
			"the last identity starts at the send time of the part its step is in"
		);
	}

	/// Input passed to `decode_at` while held input is still being read keeps its own send time: a
	/// step in it starts the identity after it at that send time, not at the held input's.
	#[kio::test]
	async fn input_queued_behind_held_input_keeps_its_send_time() {
		let back = shift(CLIP, |_| -SWITCH);
		// Back to an encoder hours earlier, then forward to the first again, in one chunk.
		let mut first = CLIP.to_vec();
		first.extend(&back);
		first.extend(CLIP);
		// The wall clock of the last identity's PTS zero, with each chunk sent `lags[i]` ago when
		// given.
		let last = |lags: [Option<std::time::Duration>; 2]| {
			let mut republish = open();
			assert!(decode(&mut republish, &first, lags[0]), "back");
			// Passed while the input after the first step is still held.
			assert!(decode(&mut republish, &back, lags[1]), "forward, in the held input");
			assert!(
				decode(&mut republish, &[], None),
				"back again, in the input queued behind it"
			);
			assert!(!decode(&mut republish, &[], None));
			clock(&republish)
		};

		let secs = std::time::Duration::from_secs;
		let arrived = last([None; 2]);
		let sent = last([Some(secs(60)), Some(secs(40))]);
		assert_eq!(
			arrived - sent,
			secs(40).as_micros(),
			"the last identity starts at the send time of the chunk its step is in"
		);
	}

	/// A source that steps in the same chunk as its first media, before its first catalog went
	/// out, republishes rather than failing: only the last identity has to declare a track.
	#[test]
	fn a_switch_before_the_first_catalog_republishes() {
		let _clock = crate::clock::mock();
		// 1.5 s of input, then the step, all in one chunk.
		let mut data = CLIP[..400 * 188].to_vec();
		data.extend(shift(CLIP, |_| -SWITCH));
		let origin = crate::source::produce_origin();
		let mut republish = Republish::new(
			origin,
			moq_net::Path::from_static("demo"),
			moq_net::Identity::random(),
			catalog::Config::default(),
		)
		.unwrap();
		let first = republish.identity.route.clone();
		let step = republish.decode_at(&data, None).unwrap().expect("a switch");
		assert!(matches!(step.step, Step::Rewind { .. }), "{step:?}");
		assert!(!first.is_announced(), "the first identity never went out");
		assert!(republish.decode_at(&[], None).unwrap().is_none());
		let finished = republish.finish().unwrap();
		assert!(delivered(&finished.stats()));
	}

	/// The new PAT resolves a switch even when none of the old clock or media PIDs return.
	#[test]
	fn a_pid_changing_switch_republishes_on_decode() {
		let _clock = crate::clock::mock();
		let origin = crate::source::produce_origin();
		let mut republish = Republish::new(
			origin,
			moq_net::Path::from_static("demo"),
			moq_net::Identity::random(),
			catalog::Config::default(),
		)
		.unwrap();
		let first = republish.identity();
		let decoded = republish.decode_at(&flagged_switch(), None).unwrap();
		assert!(matches!(
			decoded.unwrap().step,
			Step::Identity {
				transport_stream_id: 7,
				program_number: 1
			}
		));
		let finished = republish.finish().unwrap();
		assert_ne!(finished.route.identity(), first, "the switch republished");
		assert!(
			delivered(&finished.stats()),
			"the next identity read the input after the step"
		);
	}

	/// Held input that fails to decode at the finish drops the identity reading it unfinished, so
	/// its readers get an error rather than a clean end.
	#[tokio::test(start_paused = true)]
	async fn a_failure_in_held_input_drops_the_identity() {
		let mut data = CLIP.to_vec();
		data.extend(shift(CLIP, |_| -SWITCH));
		// A second program appearing mid-stream ends an import that picked none.
		data.extend(
			super::super::fixture::Mux::default()
				.pat(&[(1, 0x100), (2, 0x200)])
				.bytes(),
		);
		let origin = crate::source::produce_origin();
		let mut republish = Republish::new(
			origin,
			moq_net::Path::from_static("demo"),
			moq_net::Identity::random(),
			catalog::Config::default(),
		)
		.unwrap();
		republish.decode_at(&data, None).unwrap().expect("a switch");
		// The next identity's media tracks only exist within the finish, so read its catalog, which
		// drops with them.
		let mut catalog = republish
			.broadcast()
			.consume()
			.track(hang::Catalog::DEFAULT_NAME)
			.unwrap()
			.subscribe(None)
			.await
			.unwrap();
		let err = republish.finish().err().expect("two programs");
		assert!(matches!(err, Error::MultiplePrograms { .. }), "{err}");
		let ended = kio::clock::timeout(std::time::Duration::from_secs(1), async {
			loop {
				if let Err(err) = catalog.recv_group().await.transpose()? {
					return Some(err);
				}
			}
		})
		.await
		.expect("the catalog ends");
		assert!(
			matches!(ended, Some(moq_net::Error::Dropped)),
			"the catalog ends unfinished, not cleanly: {ended:?}"
		);
	}

	/// Input that ends before declaring a track fails, and nothing was announced.
	#[test]
	fn an_input_with_no_track_fails_unannounced() {
		let _clock = crate::clock::mock();
		let origin = crate::source::produce_origin();
		let republish = Republish::new(
			origin,
			moq_net::Path::from_static("demo"),
			moq_net::Identity::random(),
			catalog::Config::default(),
		)
		.unwrap();
		let route = republish.identity.route.clone();
		let err = republish.finish().err().expect("nothing was declared");
		assert!(matches!(err, Error::Empty("it declared a track")), "{err}");
		assert!(!route.is_announced());
	}
}
