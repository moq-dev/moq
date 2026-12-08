//! Serving the transcript track.
//!
//! Nothing is transcribed until someone asks, through the two demand paths moq-net exposes:
//!
//! - A subscriber reaching the live edge starts a live session: the source audio streams to the
//!   backend from its newest group on, and each utterance it hears is published as it is heard. The
//!   session ends once no subscriber reaches the live edge, finalizing the utterance in progress so
//!   its group ends whole.
//! - A reader missing a past span (a fetch, or a time start no held group places) gets a fill. A
//!   group the transcriber kept answers it as published. A span no run heard is transcribed from a
//!   lead-in before it, up to the next span a run heard, whose start ends any utterance running
//!   into it: groups never overlap, and a kept group never changes.

use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use kio::clock::Instant;
use moq_net::track::{FillGroups, Requests};

use crate::Error;
use crate::audio::{Reader, Source};
use crate::backend::{self, Backend, Command, Format};
use crate::recognize::{self, Output, Recognizer};
use crate::store::{Kept, Live, Store};
use crate::timeline::Timeline;

/// How long the source may send no audio before the session is kept alive. Deepgram closes a
/// stream idle for ten seconds. The first idle tick with an utterance open finalizes it instead,
/// since the backend can't hear its end without audio.
const KEEPALIVE: Duration = Duration::from_secs(3);

/// How long a closing session may take to deliver its last results.
const DRAIN: Duration = Duration::from_secs(10);

/// How much audio past the span asked for a run hears before it may stop, so an utterance that
/// starts in the span is heard to its end.
const MARGIN: Duration = Duration::from_secs(2);

/// What every serving task shares.
#[derive(Clone)]
pub(crate) struct Context {
	/// The source rendition being transcribed, once the catalog has one.
	pub source: tokio::sync::watch::Receiver<Option<Source>>,
	pub backend: Backend,
	pub sessions: crate::Sessions,
	pub lead_in: Duration,
	pub store: Store,
	/// The language the final segments agreed on, for the catalog.
	pub lang: tokio::sync::watch::Sender<Option<String>>,
	/// Runs into past spans take turns, so two never transcribe the same gap.
	pub runs: Arc<tokio::sync::Mutex<()>>,
}

/// Serve the transcript track until it closes, a session fails, or the transcriber ends.
pub(crate) async fn serve(ctx: Context, request: moq_net::track::Request) -> Result<(), Error> {
	// Taken before accepting, so a fill racing the acceptance queues instead of failing.
	let requests = request.requests();
	let claims = requests.clone();
	let producer = request.accept(hang::container::track_info(hang::catalog::PRIORITY.text));
	// A failed session drops the track, which a subscriber still wanting it asks for again. Only
	// the source ending finishes this one, once any live session drained.
	tokio::select! {
		result = live(&ctx, &producer, &claims) => result?,
		result = fills(&ctx, requests) => result?,
	};
	if ended(&ctx) {
		drop(producer.finish()?);
	}
	Ok(())
}

/// Whether the transcriber is ending: it dropped its source sender.
fn ended(ctx: &Context) -> bool {
	ctx.source.has_changed().is_err()
}

/// Resolves once the transcriber is ending.
async fn ending(ctx: &Context) {
	let mut source = ctx.source.clone();
	while source.changed().await.is_ok() {}
}

/// Marks the live session in the store while it lives.
struct Listening<'a>(&'a Store);

impl<'a> Listening<'a> {
	fn new(store: &'a Store) -> Self {
		store.set_live(Some(Live::Starting));
		Self(store)
	}
}

impl Drop for Listening<'_> {
	fn drop(&mut self) {
		self.0.set_live(None);
	}
}

/// Whether `subscription` reaches the live edge: some range follows it or joins at it. A range
/// wholly in the past reads history, which fills serve.
fn reaches_live(subscription: &moq_net::track::Subscription) -> bool {
	subscription
		.ranges
		.iter()
		.any(|range| range.end.is_none() || matches!(range.start, moq_net::track::Start::Live { .. }))
}

/// Wait until a subscriber reaches the live edge, or none does, returning at once if that holds.
/// Errors once the track closed.
async fn wanted(producer: &moq_net::track::Producer, wanted: bool) -> moq_net::Result<()> {
	// Read through the change cursor alone, so a change after any read is reported. A clone
	// copies it, and nothing polls the accepted track's, so it starts at no subscriber.
	let mut cursor = producer.clone();
	let mut subscription = None;
	let noop = kio::Waiter::noop();
	while let std::task::Poll::Ready(changed) = cursor.poll_subscription_changed(&noop) {
		subscription = changed?;
	}
	while subscription.as_ref().is_some_and(reaches_live) != wanted {
		subscription = cursor.subscription_changed().await?;
	}
	Ok(())
}

/// The live path: a session while a subscriber reaches the live edge, until the track closes or
/// the transcriber ends.
async fn live(ctx: &Context, producer: &moq_net::track::Producer, claims: &Requests) -> Result<(), Error> {
	// The rendition the last session read to its end, which a new session waits to see replaced.
	let mut finished: Option<String> = None;
	loop {
		tokio::select! {
			result = wanted(producer, true) => if result.is_err() {
				// The track closed: nothing left to serve.
				return Ok(());
			},
			() = ending(ctx) => return Ok(()),
		}
		// Marked before anything waits, so a run starting now keeps clear of the session.
		let _listening = Listening::new(&ctx.store);
		let mut sources = ctx.source.clone();
		let source = tokio::select! {
			source = sources.wait_for(|source| source.as_ref().is_some_and(|source| finished.as_ref() != Some(&source.track))) => match source {
				Ok(source) => source.clone().expect("waited for a source"),
				Err(_) => return Ok(()),
			},
			_ = wanted(producer, false) => continue,
		};
		let _session = tokio::select! {
			session = ctx.sessions.acquire() => session,
			_ = wanted(producer, false) => continue,
			() = ending(ctx) => return Ok(()),
		};
		if ended(ctx) {
			return Ok(());
		}
		if session(ctx, &source, producer, claims).await? {
			finished = Some(source.track.clone());
		}
	}
}

/// One live session, until no subscriber reaches the live edge or the source track ends,
/// returning whether the source track ended.
async fn session(
	ctx: &Context,
	source: &Source,
	producer: &moq_net::track::Producer,
	claims: &Requests,
) -> Result<bool, Error> {
	let mut reader = source.live().await?;
	// Where the session hears from is marked before the backend handshake, so a run racing it
	// stops short of the audio it joined at.
	let first = tokio::select! {
		chunk = reader.next() => chunk?,
		_ = wanted(producer, false) => return Ok(false),
	};
	let Some(first) = first else {
		return Ok(true);
	};
	let start = first.timestamp;
	ctx.store.set_live(Some(Live::From(start)));

	let (mut sender, mut receiver) = ctx.backend.open(&Format { rate: reader.rate() }).await?;
	let mut timeline = Timeline::new(reader.rate());
	// A run may have heard past where this session starts: its groups start no earlier.
	let mut recognizer = Recognizer::new(ctx.store.end(), None);
	let mut writer = Writer::new(claims, ctx);
	let mut finished = false;
	// Where the audio counted as heard in the store ends.
	let mut heard = start;

	let result: Result<(), Error> = async {
		timeline.push(first.timestamp, first.len());
		sender.send(Command::Audio(first.samples)).await?;
		let mut idle = kio::clock::now().saturating_add(KEEPALIVE);
		// Whether the backend was asked to finalize since it last heard audio.
		let mut finalized = false;
		let mut closing: Option<Instant> = None;
		loop {
			let deadline = closing.unwrap_or(idle);
			tokio::select! {
				chunk = reader.next(), if closing.is_none() => match chunk? {
					Some(chunk) => {
						// The backend hears no break in audio it was never sent: at audio the read
						// skipped it is asked to finalize, as at a pause in delivery.
						if chunk.skipped && !finalized {
							timeline.split();
							sender.send(Command::Finalize).await?;
						}
						timeline.push(chunk.timestamp, chunk.len());
						sender.send(Command::Audio(chunk.samples)).await?;
						idle = kio::clock::now().saturating_add(KEEPALIVE);
						finalized = false;
					}
					// The source track ended.
					None => {
						finished = true;
						sender.send(Command::Close).await?;
						closing = Some(kio::clock::now().saturating_add(DRAIN));
					}
				},
				event = receiver.recv() => match event? {
					Some(event) => {
						if let Some(event) = map(&timeline, event) {
							writer.apply(recognizer.event(event))?;
							progress(&ctx.store, &mut heard, writer.finished, &mut reader);
						}
					}
					None => return Ok(()),
				},
				_ = wanted(producer, false), if closing.is_none() => {
					sender.send(Command::Close).await?;
					closing = Some(kio::clock::now().saturating_add(DRAIN));
				}
				() = kio::clock::sleep_until(deadline) => {
					if closing.is_some() {
						return Err(Error::Backend("the session did not close".into()));
					}
					// Without audio the backend hears no utterance end. An utterance still revising
					// a segment is asked to finalize it, once; any other, or one asked already, ends
					// with what was heard, and later answers from before the pause are dropped.
					let command = match recognizer.open() {
						Some(_) if recognizer.revising() && !finalized => {
							timeline.split();
							Command::Finalize
						}
						Some(_) => {
							writer.apply(recognizer.advance(timeline.split()))?;
							progress(&ctx.store, &mut heard, writer.finished, &mut reader);
							Command::KeepAlive
						}
						None => Command::KeepAlive,
					};
					finalized = true;
					sender.send(command).await?;
					idle = kio::clock::now().saturating_add(KEEPALIVE);
				}
			}
		}
	}
	.await;

	let result = result.and_then(|()| writer.apply(recognizer.close()));
	let heard_to = match &result {
		Ok(()) => timeline.end().unwrap_or(start),
		// What was heard up to the last whole group is kept; the group cut short is not.
		Err(_) => {
			writer.abort();
			writer.finished
		}
	};
	progress(&ctx.store, &mut heard, heard_to, &mut reader);
	result.map(|()| finished)
}

/// Count a live session's audio as heard from `heard` up to `to`, moving `heard` there. No group
/// starts before the latest one finished ends, so a time start into a pause before it is answered
/// while the session runs. Each call records only what is new, and the reader forgets the skips
/// it accounted for.
fn progress(store: &Store, heard: &mut u64, to: u64, reader: &mut Reader) {
	if to <= *heard {
		return;
	}
	hear(store, *heard..to, reader);
	reader.forget(to);
	*heard = to;
}

/// Count `span` as heard, but for the audio `reader` skipped, which a later run may still get.
fn hear(store: &Store, span: Range<u64>, reader: &Reader) {
	let mut at = span.start;
	for skipped in reader.skipped(span.end) {
		store.hear(at..skipped.start.min(span.end));
		at = at.max(skipped.end);
	}
	store.hear(at..span.end);
}

/// The fetch path: serve each fill as it arrives.
async fn fills(ctx: &Context, requests: Requests) -> Result<(), Error> {
	let mut tasks = tokio::task::JoinSet::new();
	loop {
		tokio::select! {
			fill = requests.requested_fill() => match fill {
				Ok(Some(fill)) => {
					let (ctx, claims) = (ctx.clone(), requests.clone());
					tasks.spawn(async move {
						if let Err(err) = serve_fill(&ctx, &claims, &fill).await {
							tracing::warn!(%err, "transcript fill failed");
							fill.refuse_groups(fill.floor()..fill.end(), moq_net::Error::Stream(moq_net::StreamError::Internal));
						}
					});
				}
				// The track ended.
				Ok(None) | Err(_) => return Ok(()),
			},
			Some(result) = tasks.join_next() => if let Err(err) = result {
				tracing::warn!(%err, "transcript fill panicked");
			},
		}
	}
}

/// Answer one fill from what was kept, transcribing what no run heard.
async fn serve_fill(ctx: &Context, claims: &Requests, fill: &FillGroups) -> Result<(), Error> {
	let cancel = moq_net::Error::Stream(moq_net::StreamError::Cancel);
	let Some(source) = ctx.source.borrow().clone() else {
		// Nothing to transcribe yet: a later reader asks again.
		fill.refuse_groups(fill.floor()..fill.end(), cancel);
		return Ok(());
	};
	// A reader that left stops its fill waiting for a turn, a session, or a run it no longer wants.
	tokio::select! {
		result = async {
			let _turn = ctx.runs.lock().await;
			match fill.is_time_start() {
				true => time_start(ctx, &source, claims, fill).await,
				false => span(ctx, &source, claims, fill).await,
			}
		} => result,
		() = withdrawn(fill.clone()) => Ok(()),
	}
}

/// Resolves once no reader waits on `fill`.
async fn withdrawn(mut fill: FillGroups) {
	while fill.wanted_changed().await.is_some() {}
}

/// Where a run into `time` stops: the next heard span, or where the live session hears from. `None`
/// when the live session hears `time` itself, which it publishes.
fn ceiling(ctx: &Context, time: u64, edge: u64) -> Option<Option<u64>> {
	let live = ctx.store.live().map(|live| match live {
		// It hears from the newest source group on.
		Live::Starting => edge,
		Live::From(start) => start,
	});
	if live.is_some_and(|live| live <= time) {
		return None;
	}
	Some(ctx.store.ceiling(time).into_iter().chain(live).min())
}

/// A reader's time start: the newest group starting from the floor through the time, or the
/// silence it falls in.
async fn time_start(ctx: &Context, source: &Source, claims: &Requests, fill: &FillGroups) -> Result<(), Error> {
	let time = fill.start().group;
	let floor = fill.floor();
	if let Some((key, kept)) = answer(ctx, floor, time) {
		publish(claims, Some(fill), key, &kept)?;
		return Ok(());
	}
	if ctx.store.heard(time) {
		// A run heard silence here.
		fill.drop_groups(time..time + 1);
		return Ok(());
	}

	let cancel = moq_net::Error::Stream(moq_net::StreamError::Cancel);
	let Some(edge) = source.edge().await? else {
		fill.refuse_groups(time..time + 1, cancel);
		return Ok(());
	};
	let Some(ceiling) = ceiling(ctx, time, edge) else {
		// The live session hears it: a later reader finds its group.
		fill.refuse_groups(time..time + 1, cancel);
		return Ok(());
	};
	let lo = ctx.store.floor(time).max(floor);
	let from = lo.max(time.saturating_sub(ctx.lead_in.as_micros() as u64));
	let heard = run(
		ctx,
		source,
		Run {
			from,
			to: ceiling.unwrap_or(edge),
			ceiling,
			until: time,
			time: Some(time),
		},
	)
	.await?;

	// Asked of the store again, by the same rule, so the answer never depends on which run heard it.
	let answer = answer(ctx, floor, time);
	for (key, kept) in heard {
		if answer.as_ref().is_none_or(|(answer, _)| *answer != key) {
			publish(claims, None, key, &kept)?;
		}
	}
	match answer {
		Some((key, kept)) => publish(claims, Some(fill), key, &kept)?,
		// The run heard silence there.
		None if ctx.store.heard(time) => fill.drop_groups(time..time + 1),
		// It skipped the audio there, which a later reader may still get.
		None => fill.refuse_groups(time..time + 1, cancel),
	}
	Ok(())
}

/// The kept group answering a time start: the newest starting from `floor` through `time`, once it
/// holds the time or a run heard on from its end through the time, so the reader starts at its end.
fn answer(ctx: &Context, floor: u64, time: u64) -> Option<(u64, Kept)> {
	ctx.store
		.newest(floor..=time)
		.filter(|(_, kept)| kept.end > time || ctx.store.unheard(kept.end..time + 1).is_empty())
}

/// A run of keys: every kept group starting in it, transcribing the parts no run heard.
async fn span(ctx: &Context, source: &Source, claims: &Requests, fill: &FillGroups) -> Result<(), Error> {
	let keys = fill.start().group..fill.end();
	let mut answered = std::collections::BTreeSet::new();
	for (key, kept) in ctx.store.groups(keys.clone()) {
		publish(claims, Some(fill), key, &kept)?;
		answered.insert(key);
	}

	let edge = source.edge().await?;
	for gap in ctx.store.unheard(keys.clone()) {
		// Past the source's newest group there is nothing to hear yet.
		let Some(edge) = edge.filter(|edge| *edge >= gap.start) else {
			break;
		};
		// Nor where the live session hears.
		let Some(ceiling) = ceiling(ctx, gap.start, edge) else {
			break;
		};
		let to = ceiling.unwrap_or(edge);
		let from = ctx
			.store
			.floor(gap.start)
			.max(gap.start.saturating_sub(ctx.lead_in.as_micros() as u64));
		let heard = run(
			ctx,
			source,
			Run {
				from,
				to,
				ceiling,
				until: gap.end.min(to),
				time: None,
			},
		)
		.await?;
		for (key, kept) in heard {
			let inside = keys.contains(&key);
			publish(claims, inside.then_some(fill), key, &kept)?;
			if inside {
				answered.insert(key);
			}
		}
	}

	// Every heard key that starts no group is silence. What is still unheard lies past the
	// source's audio: refused for now, since nothing says no group will start there.
	let unheard = ctx.store.unheard(keys.clone());
	let mut at = keys.start;
	for gap in unheard.iter().cloned().chain(std::iter::once(keys.end..keys.end)) {
		drop_between(fill, at..gap.start, &answered);
		at = gap.end;
	}
	for gap in unheard {
		fill.refuse_groups(gap, moq_net::Error::Stream(moq_net::StreamError::Cancel));
	}
	Ok(())
}

/// Drop every key in `span` but those `answered`.
fn drop_between(fill: &FillGroups, span: Range<u64>, answered: &std::collections::BTreeSet<u64>) {
	let mut at = span.start;
	for key in answered.range(span.clone()) {
		if *key > at {
			fill.drop_groups(at..*key);
		}
		at = key + 1;
	}
	if at < span.end {
		fill.drop_groups(at..span.end);
	}
}

/// Publish a kept group: through `fill` when it answers the fill, or else straight onto the track.
/// A group the track already holds is left alone.
fn publish(claims: &Requests, fill: Option<&FillGroups>, key: u64, kept: &Kept) -> Result<(), Error> {
	let (group, skip) = match fill {
		Some(fill) => (fill.accept(key, None)?, fill.frame_start(key) as usize),
		None => {
			let Some(first) = kept.frames.first() else {
				return Ok(());
			};
			(claims.claim_group(first.clone())?, 1)
		}
	};
	let Some(mut group) = group else {
		return Ok(());
	};
	for frame in kept.frames.iter().skip(skip) {
		group.write_frame(frame.clone())?;
	}
	group.finish_at(kept.end)?;
	Ok(())
}

/// One run into a past span.
struct Run {
	/// Where the audio sent starts, a lead-in before the span asked for. Groups starting before it
	/// are not published.
	from: u64,
	/// The source group containing this time is the last read.
	to: u64,
	/// The next heard span or live session, which no group reaches.
	ceiling: Option<u64>,
	/// The run may stop once its audio passes this, with nothing left open.
	until: u64,
	/// A time start, which the run hears until a group contains or follows it.
	time: Option<u64>,
}

/// Transcribe one past span, keeping and returning the groups it heard, oldest first.
async fn run(ctx: &Context, source: &Source, run: Run) -> Result<Vec<(u64, Kept)>, Error> {
	let _session = ctx.sessions.acquire().await;
	let mut reader = source.span(run.from, run.to).await?;
	let (mut sender, mut receiver) = ctx.backend.open(&Format { rate: reader.rate() }).await?;
	let mut timeline = Timeline::new(reader.rate());
	// The first source group read may start before `from`: speech under way there is keyed at
	// `from`, where what this run heard reliably starts.
	let mut recognizer = Recognizer::new(run.from, run.ceiling);
	let mut collector = Collector::default();
	let ceiling = run.ceiling.unwrap_or(u64::MAX);
	let until = run.until.saturating_add(MARGIN.as_micros() as u64);

	let mut closing: Option<Instant> = None;
	loop {
		let deadline = closing.unwrap_or_else(|| kio::clock::now().saturating_add(DRAIN));
		tokio::select! {
			chunk = reader.next(), if closing.is_none() => match chunk? {
				Some(chunk) if chunk.timestamp < ceiling => {
					// As in a live session: no group spans audio the read skipped.
					if chunk.skipped {
						timeline.split();
						sender.send(Command::Finalize).await?;
					}
					timeline.push(chunk.timestamp, chunk.len());
					sender.send(Command::Audio(chunk.samples)).await?;
				}
				// The span is read, or reached the next heard one.
				_ => {
					sender.send(Command::Close).await?;
					closing = Some(kio::clock::now().saturating_add(DRAIN));
				}
			},
			event = receiver.recv() => match event? {
				Some(event) => {
					if let Some(event) = map(&timeline, event) {
						collector.apply(recognizer.event(event))?;
					}
					let past = timeline.end().is_some_and(|end| end >= until);
					let found = run.time.is_none_or(|time| collector.groups.iter().any(|(_, kept)| kept.end > time));
					if closing.is_none() && past && found && recognizer.open().is_none() {
						sender.send(Command::Close).await?;
						closing = Some(kio::clock::now().saturating_add(DRAIN));
					}
				}
				None => break,
			},
			() = kio::clock::sleep_until(deadline), if closing.is_some() => {
				return Err(Error::Backend("the session did not close".into()));
			}
		}
	}
	collector.apply(recognizer.close())?;
	if let Some(lang) = collector.lang.take() {
		ctx.lang.send_replace(Some(lang));
	}

	let start = run.from;
	let end = timeline.end().unwrap_or(start).min(ceiling);
	for (key, kept) in &collector.groups {
		ctx.store.insert(*key, kept.clone());
	}
	hear(&ctx.store, start..end, &reader);
	Ok(collector.groups)
}

/// A backend event on the source clock, tagged with the stretch it falls in, or `None` when it
/// falls before the audio still mapped.
///
/// A result belongs to the stretch of its first word, or of its window's start with none. Words
/// from a later stretch are dropped and every end is clamped to the stretch's audio, so no result
/// reaches across a break.
fn map(timeline: &Timeline, event: backend::Event) -> Option<recognize::Event> {
	Some(match event {
		backend::Event::Onset(at) => recognize::Event::Onset(timeline.source(at)?),
		backend::Event::End(at) => recognize::Event::End(timeline.source_end(at)?),
		backend::Event::Heard(heard) => {
			let window = timeline.source(heard.start)?;
			let mut stretch = None;
			let mut words = Vec::with_capacity(heard.words.len());
			let mut dropped = false;
			for word in heard.words {
				let start = timeline.source(word.start)?;
				let stretch = *stretch.get_or_insert(start.stretch);
				if start.stretch > stretch {
					dropped = true;
					continue;
				}
				words.push((word, start.at));
			}
			let stretch = stretch.unwrap_or(window.stretch);
			let limit = timeline.stretch_end(stretch)?;
			let end = |at| timeline.source_end(at).map(|point| point.at.min(limit));
			// Dropped words leave the transcript: what is left reads as its words.
			let text = match dropped {
				true => words
					.iter()
					.map(|(word, _)| word.text.as_str())
					.collect::<Vec<_>>()
					.join(" "),
				false => heard.text,
			};
			let words = words
				.into_iter()
				.map(|(word, start)| {
					Some(recognize::Word {
						start,
						end: end(word.end)?,
						text: word.text,
						confidence: word.confidence,
						lang: word.lang,
					})
				})
				.collect::<Option<Vec<_>>>()?;
			recognize::Event::Heard(recognize::Heard {
				start: window.at.min(limit),
				end: end(heard.end)?,
				final_: heard.final_,
				finalized: heard.finalized,
				stretch,
				text,
				words,
			})
		}
	})
}

/// A frame of `payload` presented at `timestamp`, in the hang framing, riding the transport at the
/// newest time its group reached so the group's times never decrease.
fn wire(timestamp: u64, payload: Bytes, latest: Option<u64>) -> Result<moq_net::frame::Frame, Error> {
	let mut buf = BytesMut::with_capacity(8 + payload.len());
	hang::container::Frame {
		timestamp: moq_net::Timestamp::from_micros(timestamp)?,
		payload,
	}
	.encode(&mut buf)?;
	let transport = latest.map_or(timestamp, |latest| latest.max(timestamp));
	Ok(moq_net::frame::Frame::new(
		moq_net::Timestamp::from_micros(transport)?,
		buf.freeze(),
	))
}

/// The group a writer is filling.
struct Open {
	key: u64,
	/// `None` when another writer already holds the key: this group's frames are dropped.
	group: Option<moq_net::group::Producer>,
	frames: Vec<moq_net::frame::Frame>,
	latest: u64,
}

/// Writes a live session's groups onto the track as they are heard, keeping each once finished.
struct Writer<'a> {
	claims: &'a Requests,
	ctx: &'a Context,
	open: Option<Open>,
	/// Where the latest finished group ends.
	finished: u64,
}

impl<'a> Writer<'a> {
	fn new(claims: &'a Requests, ctx: &'a Context) -> Self {
		Self {
			claims,
			ctx,
			open: None,
			finished: 0,
		}
	}

	fn apply(&mut self, outputs: Vec<Output>) -> Result<(), Error> {
		for output in outputs {
			match output {
				Output::Frame {
					group,
					timestamp,
					payload,
				} => match &mut self.open {
					Some(open) if open.key == group => {
						let frame = wire(timestamp, payload, Some(open.latest))?;
						open.latest = open.latest.max(timestamp);
						if let Some(producer) = &mut open.group {
							producer.write_frame(frame.clone())?;
						}
						open.frames.push(frame);
					}
					_ => {
						self.abort();
						let frame = wire(timestamp, payload, None)?;
						let producer = self.claims.claim_group(frame.clone())?;
						self.open = Some(Open {
							key: group,
							group: producer,
							frames: vec![frame],
							latest: timestamp,
						});
					}
				},
				Output::Finish { group, end } => {
					let Some(open) = self.open.take_if(|open| open.key == group) else {
						continue;
					};
					if let Some(producer) = open.group {
						producer.finish_at(end)?;
						self.ctx.store.insert(
							group,
							Kept {
								end,
								frames: open.frames,
							},
						);
					}
					self.finished = end;
				}
				Output::Lang(lang) => {
					self.ctx.lang.send_replace(Some(lang));
				}
			}
		}
		Ok(())
	}

	/// Abandon the group in progress: it never ended, so it is incomplete.
	fn abort(&mut self) {
		if let Some(Open {
			group: Some(producer), ..
		}) = self.open.take()
		{
			producer.abort();
		}
	}
}

/// Collects a run's groups, published only once the run ends.
#[derive(Default)]
struct Collector {
	open: Option<Open>,
	groups: Vec<(u64, Kept)>,
	lang: Option<String>,
}

impl Collector {
	fn apply(&mut self, outputs: Vec<Output>) -> Result<(), Error> {
		for output in outputs {
			match output {
				Output::Frame {
					group,
					timestamp,
					payload,
				} => match &mut self.open {
					Some(open) if open.key == group => {
						open.frames.push(wire(timestamp, payload, Some(open.latest))?);
						open.latest = open.latest.max(timestamp);
					}
					_ => {
						self.open = Some(Open {
							key: group,
							group: None,
							frames: vec![wire(timestamp, payload, None)?],
							latest: timestamp,
						});
					}
				},
				Output::Finish { group, end } => {
					if let Some(open) = self.open.take_if(|open| open.key == group) {
						self.groups.push((
							group,
							Kept {
								end,
								frames: open.frames,
							},
						));
					}
				}
				Output::Lang(lang) => self.lang = Some(lang),
			}
		}
		Ok(())
	}
}
