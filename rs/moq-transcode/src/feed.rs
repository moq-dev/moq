//! The shared live decode: one source subscription and one decoder per
//! source track, fanned out to every rung with live demand.
//!
//! Rungs used to subscribe and decode independently, so N active rungs decoded
//! the same source N times. NVDEC throughput (and upstream bandwidth) then
//! scaled with ladder depth rather than source count. A [`Feed`] decodes each
//! group once and broadcasts the frames; each rung resizes and encodes its own
//! copy (cheap: GPU frames are refcounted).
//!
//! The decode loop runs only while at least one [`Listener`] or [`Demand`]
//! exists: the first subscribes to the source and opens the decoder, dropping
//! the last tears both down. An idle broadcast costs nothing, exactly like the
//! per-rung subscriptions this replaces. That includes the source track handle
//! itself: holding one is interest in the track all the way to its publisher.
//!
//! A [`Demand`] drives the decode without reading the queue, for the
//! [`decoded`](crate::decoded) pull handles: a video feed also leaves each picture in
//! that latest-value slot, which drops what a slow reader never took, and tells it
//! when its source track finishes.

use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use hang::catalog::VideoConfig;
use moq_mux::container::Container as _;
use moq_net::track::{Order, Position, Range, Start, Subscription};
use moq_net::{Timescale, Timestamp};
use tokio::sync::broadcast;

use crate::{Error, decoded};

mod h264;

/// How long a superseded source group stays worth decoding: long enough for its tail to
/// arrive behind its successor's head, and no longer, since the feed is a live reader.
/// An unbounded budget asks for everything the publisher keeps, which a moq-lite-06 hop
/// delivers from its oldest cached group, so a cold start would decode the whole cache
/// before reaching the live edge.
const SUPERSEDED: Duration = Duration::from_secs(1);

/// Frames buffered per listener. A rung that falls further behind than this
/// lags out (skipping to the next group) instead of stalling the other rungs;
/// the decode task itself never blocks on a slow listener.
///
/// Sized for a whole realistic GOP (two seconds at 60 fps, four at 30): a cold
/// start decodes the cached current group as fast as the decoder runs, while the
/// rung is still opening its encoder and then encodes no faster than it decodes,
/// so anything shorter than the burst loses the first group to lag. A frame is
/// dropped from the queue once every listener has read it, so only a rung that
/// is actually behind holds this many.
pub(crate) const CAPACITY: usize = 128;

/// One item of the shared live feed, in stream order.
#[derive(Clone)]
pub(crate) enum Item<T> {
	/// Source starts its publisher declared it never produces, sent ahead of the group above
	/// them, or with the next group when the skip trailed that one. A rung mirroring the source
	/// declares them too, so a lite-07 reader of its output never waits on a pause between groups.
	Skip(std::ops::Range<u64>),
	/// A new source group started; the frames that follow belong to it. Carries its key, which
	/// the output group mirroring it shares.
	Group(u64),
	/// A decoded frame of the current group. Cloning is cheap (`Arc`), and a GPU
	/// frame stays on the GPU for every receiving rung.
	Frame {
		frame: T,
		ready: Option<kio::clock::Instant>,
	},
	/// The current group ended cleanly, with its exclusive end if known.
	End(Option<u64>),
	/// The source track ended cleanly; no more items follow.
	Finished,
	/// The current group will never end: its source read failed, some of it failed to
	/// decode, or this listener fell behind and the queue rolled over. Abandon it and pick up at
	/// the next [`Item::Group`].
	Lost,
}

/// One media type's decoder behind the shared subscription.
pub(crate) trait Source: Clone + Send + Sync + 'static {
	type Options: Send + Sync;
	type Decoder: Send;
	type Frame: Clone + Send;
	/// Whether decoding a group depends on packets from earlier groups.
	const CONTINUOUS: bool;

	fn wire(&self) -> Result<moq_mux::catalog::hang::Wire, Error>;
	fn open(&self, options: &Self::Options) -> impl Future<Output = Result<Self::Decoder, Error>> + Send;
	fn start(_decoder: &mut Self::Decoder, start: u64, sender: &broadcast::Sender<Item<Self::Frame>>) {
		let _ = sender.send(Item::Group(start));
	}
	/// The last group whose references or pictures the decoder still holds.
	fn pending(_decoder: &Self::Decoder) -> Option<Held> {
		None
	}
	/// A pause needs a deadline only while a group still owes output.
	fn waiting(_decoder: &Self::Decoder) -> bool {
		false
	}
	/// Release any deferred boundaries before a discontinuity.
	fn drain(
		_decoder: &mut Self::Decoder,
		_sender: &broadcast::Sender<Item<Self::Frame>>,
	) -> impl Future<Output = Result<(), Error>> + Send {
		std::future::ready(Ok(()))
	}
	fn decode(
		decoder: &mut Self::Decoder,
		frame: moq_mux::container::Frame,
		cached: bool,
		sender: &broadcast::Sender<Item<Self::Frame>>,
	) -> impl Future<Output = Result<(), Error>> + Send;
	/// The source group finished. `end` is its declared exclusive end, in the track's group keys
	/// and as a time, which a track without a timescale has none of.
	fn boundary(
		decoder: &mut Self::Decoder,
		end: Option<(u64, Option<moq_net::Timestamp>)>,
		sender: &broadcast::Sender<Item<Self::Frame>>,
	) -> impl Future<Output = Result<(), Error>> + Send;
	/// Reset after a group that ended before its boundary, discarding what the decoder still
	/// holds of it. An error means the decoder cannot be reused.
	fn lost(
		decoder: &mut Self::Decoder,
		sender: &broadcast::Sender<Item<Self::Frame>>,
	) -> impl Future<Output = Result<(), Error>> + Send;
	/// Pictures the decoder dropped without failing, excluding losses already charged to
	/// deferred groups. The difference across a group belongs to that group alone.
	fn dropped(_decoder: &Self::Decoder) -> u64 {
		0
	}
	fn finish(_decoder: &mut Self::Decoder, _sender: &broadcast::Sender<Item<Self::Frame>>) -> Result<(), Error> {
		Ok(())
	}
	/// A decode session ended with its source track finishing, rather than failing or being
	/// torn down.
	fn finished(_options: &Self::Options) {}
}

/// A finished group the next one may still predict from.
#[derive(Clone, Copy)]
pub(crate) struct Held {
	start: u64,
	/// Its exclusive end, unless the source declared none (such as over moq-lite-06).
	end: Option<u64>,
}

impl Held {
	/// Whether the group at `start` may continue this one. Without a declared end nothing
	/// disproves it for a later group, and the decoder detects a missing reference itself.
	fn continues(&self, start: u64) -> bool {
		self.end.map_or(start > self.start, |end| start == end)
	}
}

pub(crate) struct VideoDecoder {
	sink: moq_video::decode::Sink,
	// A decoder can hold cached pictures until a later input or flush.
	cached: usize,
	leading: Leading,
	length_size: Option<usize>,
	tail: h264::Tail,
	latest: Option<decoded::Writer>,
	decoded: crate::active::Decoded,
	/// Fail the next flush, as a hardware backend does on a corrupt tail picture.
	#[cfg(test)]
	fail_flush: bool,
}

/// Which decoded H.264 pictures lead their group's keyframe, presenting before it.
///
/// The live decoder may still hold the previous GOP they reference, but a fetch decodes the group
/// alone and may not. Both leave them out, so the group is the same either way. H.264 does not say
/// which leading pictures decode without that GOP. H.265 does, and its RADL pictures must stay, so
/// this passes every other codec through.
pub(crate) struct Leading {
	h264: bool,
	/// The group's first picture in decode order, its keyframe.
	keyframe: Option<moq_net::Timestamp>,
}

impl Leading {
	pub(crate) fn new(config: &VideoConfig) -> Self {
		Self {
			h264: matches!(config.codec, hang::catalog::VideoCodec::H264(_)),
			keyframe: None,
		}
	}

	/// Start the next group.
	fn restart(&mut self) {
		self.keyframe = None;
	}

	/// Note a picture of the group, in decode order.
	pub(crate) fn submit(&mut self, timestamp: moq_net::Timestamp) {
		self.keyframe.get_or_insert(timestamp);
	}

	/// Whether a decoded picture leads the group.
	pub(crate) fn contains(&self, timestamp: moq_net::Timestamp) -> bool {
		self.h264 && self.keyframe.is_some_and(|keyframe| timestamp < keyframe)
	}
}

/// How a video feed decodes, and where it leaves the newest picture.
pub(crate) struct VideoOptions {
	pub(crate) decoder: moq_video::decode::Config,
	/// Only once a pull handle was asked for, so a transcoder without one does no slot work.
	pub(crate) latest: Option<decoded::Writer>,
	pub(crate) decoded: crate::active::Decoded,
}

impl Source for VideoConfig {
	type Options = VideoOptions;
	type Decoder = VideoDecoder;
	type Frame = Arc<moq_video::Frame>;
	const CONTINUOUS: bool = false;

	fn wire(&self) -> Result<moq_mux::catalog::hang::Wire, Error> {
		Ok(moq_mux::catalog::hang::Wire::try_from(self)?)
	}

	async fn open(&self, options: &Self::Options) -> Result<Self::Decoder, Error> {
		let leading = Leading::new(self);
		let mut fields = self.interlaced;
		let length_size = if leading.h264
			&& let Some(avcc) = self.description.as_ref().filter(|d| !d.is_empty())
		{
			let avcc = moq_mux::codec::h264::Avcc::parse(avcc).map_err(moq_mux::Error::from)?;
			fields |= avcc.sps.iter().any(|nal| h264::field_coded(nal));
			Some(avcc.length_size)
		} else {
			None
		};
		// The sink keeps a Windows decoder's COM apartment on its own thread.
		Ok(VideoDecoder {
			sink: moq_video::decode::Sink::open(self, &options.decoder).await?,
			cached: 0,
			leading,
			length_size,
			tail: h264::Tail::new(fields),
			latest: options.latest.clone(),
			decoded: options.decoded.clone(),
			#[cfg(test)]
			fail_flush: false,
		})
	}

	fn start(decoder: &mut Self::Decoder, start: u64, sender: &broadcast::Sender<Item<Self::Frame>>) {
		decoder.tail.start(start, Self::dropped(decoder), sender);
	}

	fn pending(decoder: &Self::Decoder) -> Option<Held> {
		decoder.tail.held()
	}

	fn waiting(decoder: &Self::Decoder) -> bool {
		decoder.tail.waiting()
	}

	async fn drain(decoder: &mut Self::Decoder, sender: &broadcast::Sender<Item<Self::Frame>>) -> Result<(), Error> {
		let Err(err) = decoder.flush(sender, false).await else {
			return Ok(());
		};
		if decoder.leading.keyframe.is_some() {
			return Err(err);
		}
		// Only the deferred groups lost pictures. Reset again so the next one starts clean.
		tracing::warn!(%err, "could not finish decoding the deferred source groups");
		decoder.flush(sender, true).await
	}

	fn finished(options: &Self::Options) {
		if let Some(latest) = &options.latest {
			latest.finished();
		}
	}

	async fn decode(
		decoder: &mut Self::Decoder,
		frame: moq_mux::container::Frame,
		cached: bool,
		sender: &broadcast::Sender<Item<Self::Frame>>,
	) -> Result<(), Error> {
		// A video frame with no payload is a group endpoint or a discontinuity marker, never a
		// picture, and the producer's contract is that no consumer submits it to a decoder: to
		// a Jetson's, an empty access unit is an end of stream.
		if frame.payload.is_empty() {
			return Ok(());
		}
		let picture =
			!decoder.leading.h264 || frame.keyframe || h264::owes_picture(&frame.payload, decoder.length_size);
		if decoder.leading.h264 && picture {
			let gradual = (frame.keyframe || decoder.leading.keyframe.is_none())
				&& decoder.tail.keyframe(&frame.payload, decoder.length_size);
			if decoder.leading.keyframe.is_none() && Self::pending(decoder).is_some() {
				if gradual {
					decoder.tail.advance(decoder.sink.lost(), sender);
				} else {
					Self::drain(decoder, sender).await?;
				}
			}
			decoder.tail.submit(frame.timestamp);
		}
		if picture {
			decoder.cached += usize::from(cached);
			decoder.leading.submit(frame.timestamp);
		}
		decoder
			.sink
			.decode(frame.payload, frame.timestamp, frame.keyframe)
			.await?;
		pictures(decoder, sender, false)
	}

	async fn boundary(
		decoder: &mut Self::Decoder,
		end: Option<(u64, Option<moq_net::Timestamp>)>,
		sender: &broadcast::Sender<Item<Self::Frame>>,
	) -> Result<(), Error> {
		// The next group's first picture tells whether it needs these references.
		if decoder.leading.h264
			&& let Some(first) = decoder.leading.keyframe
			&& decoder.tail.can_defer(Self::dropped(decoder))
		{
			decoder
				.tail
				.defer(end.map(|(end, _)| end), first, decoder.cached, sender);
		} else {
			decoder.flush(sender, false).await?;
		}
		decoder.tail.reset_input();
		decoder.cached = 0;
		decoder.leading.restart();
		Ok(())
	}

	async fn lost(decoder: &mut Self::Decoder, sender: &broadcast::Sender<Item<Self::Frame>>) -> Result<(), Error> {
		// A failed group can still have a whole group's pictures ahead of its own.
		decoder.flush(sender, true).await?;
		decoder.tail.reset_input();
		decoder.cached = 0;
		decoder.leading.restart();
		Ok(())
	}

	fn dropped(decoder: &Self::Decoder) -> u64 {
		decoder.sink.lost() - decoder.tail.settled
	}
}

type VideoSender = broadcast::Sender<Item<Arc<moq_video::Frame>>>;

impl VideoDecoder {
	async fn flush(&mut self, sender: &VideoSender, discard_current: bool) -> Result<(), Error> {
		let before = self.sink.lost();
		let flushed = self.sink.flush().await.map_err(Error::from);
		#[cfg(test)]
		let flushed = match std::mem::take(&mut self.fail_flush) {
			true => Err(moq_net::TimeOverflow.into()),
			false => flushed,
		};
		self.tail.flushed(self.sink.lost() - before);
		let result = flushed.and_then(|()| pictures(self, sender, discard_current));
		self.tail.drain(self.sink.lost(), result.is_err(), sender);
		result
	}
}

fn pictures(decoder: &mut VideoDecoder, sender: &VideoSender, discard_current: bool) -> Result<(), Error> {
	while let Some(decoded) = decoder.sink.receive()? {
		let previous = decoder
			.tail
			.picture(decoded.timestamp, decoder.leading.keyframe, decoder.sink.lost(), sender);
		let (leading, cached) = match previous {
			Some(flags) => flags,
			None if discard_current => continue,
			None => {
				let cached = decoder.cached > 0;
				decoder.cached = decoder.cached.saturating_sub(1);
				(decoder.leading.contains(decoded.timestamp), cached)
			}
		};
		let frame = Arc::new(decoded);
		if let Some(latest) = &decoder.latest {
			latest.write(&frame);
		}
		decoder.decoded.record(frame.size());
		if !leading {
			let _ = sender.send(Item::Frame {
				frame,
				ready: (!cached).then(kio::clock::now),
			});
		}
		decoder.tail.advance(decoder.sink.lost(), sender);
	}
	Ok(())
}

/// Handle to the shared live decode of one source track. Cloning shares the
/// same underlying feed.
#[derive(Clone)]
pub(crate) struct Feed<S: Source = VideoConfig> {
	inner: Arc<Inner<S>>,
}

struct Inner<S: Source> {
	/// The source broadcast, queried for media only while listeners exist.
	broadcast: moq_net::broadcast::Consumer,
	/// The source media track's name.
	name: String,
	/// The source rendition's catalog entry (codec + container).
	config: S,
	/// The decoder: which implementation, and where its frames live.
	decoder: S::Options,
	state: Mutex<State<S::Frame>>,
}

struct State<T> {
	/// Open [`Demand`]s, a [`Listener`]'s included.
	listeners: usize,
	running: Option<Running<T>>,
}

struct Running<T> {
	sender: broadcast::Sender<Item<T>>,
	task: tokio::task::JoinHandle<()>,
}

impl<S: Source> Feed<S> {
	pub(crate) fn new(broadcast: moq_net::broadcast::Consumer, name: String, config: S, decoder: S::Options) -> Self {
		Self {
			inner: Arc::new(Inner {
				broadcast,
				name,
				config,
				decoder,
				state: Mutex::new(State {
					listeners: 0,
					running: None,
				}),
			}),
		}
	}

	/// Observe attachment synchronously, before the spawned decoder task gets to run.
	#[cfg(test)]
	pub(crate) fn has_listeners(&self) -> bool {
		self.inner.state.lock().unwrap().listeners != 0
	}

	/// Attach to the live feed, starting the shared decode session if idle.
	/// A listener attached mid-group sees frames without their [`Item::Group`];
	/// wait for the next boundary before producing.
	pub(crate) fn listen(&self) -> Listener<S> {
		let (demand, receiver) = self.attach();
		Listener {
			_demand: demand,
			receiver,
		}
	}

	/// Keep the shared decode session running, starting it if idle, without reading its
	/// items: nothing is queued for a holder, so it never lags or pins a frame.
	pub(crate) fn demand(&self) -> Demand<S> {
		self.attach().0
	}

	fn attach(&self) -> (Demand<S>, broadcast::Receiver<Item<S::Frame>>) {
		let mut state = self.inner.state.lock().unwrap();
		state.listeners += 1;
		// A finished session may not have cleared itself yet (its final lock
		// races this one); subscribing to it would only ever yield Closed, so
		// treat it as idle and start fresh.
		let receiver = match &state.running {
			Some(running) if !running.task.is_finished() => running.sender.subscribe(),
			_ => self.start(&mut state),
		};
		(Demand { feed: self.clone() }, receiver)
	}

	/// Start a fresh session if one ended while demand remains, as the next listener would.
	/// Asked on each source catalog update, so a failure that persists retries at that pace.
	pub(crate) fn revive(&self) {
		let mut state = self.inner.state.lock().unwrap();
		let idle = state.running.as_ref().is_none_or(|running| running.task.is_finished());
		if state.listeners > 0 && idle {
			drop(self.start(&mut state));
		}
	}

	fn start(&self, state: &mut State<S::Frame>) -> broadcast::Receiver<Item<S::Frame>> {
		let (sender, receiver) = broadcast::channel(CAPACITY);
		let task = tokio::spawn(run(self.inner.clone(), sender.clone()));
		state.running = Some(Running { sender, task });
		receiver
	}
}

/// Interest in the shared feed. Dropping the last one, a [`Listener`]'s included,
/// stops the shared subscription and decoder.
pub(crate) struct Demand<S: Source = VideoConfig> {
	feed: Feed<S>,
}

/// One rung's attachment to the shared feed. Dropping it detaches.
pub(crate) struct Listener<S: Source = VideoConfig> {
	_demand: Demand<S>,
	receiver: broadcast::Receiver<Item<S::Frame>>,
}

impl<S: Source> Listener<S> {
	/// The next feed item, or `None` when the feed died mid-stream (a source
	/// error, or a decoder that would not open; a clean source end arrives as
	/// [`Item::Finished`] first).
	pub(crate) async fn recv(&mut self) -> Option<Item<S::Frame>> {
		// scan:allow(error-branch, api): a full or closed channel
		match self.receiver.recv().await {
			Ok(item) => Some(item),
			Err(broadcast::error::RecvError::Lagged(_)) => Some(Item::Lost),
			Err(broadcast::error::RecvError::Closed) => None,
		}
	}
}

impl<S: Source> Drop for Demand<S> {
	fn drop(&mut self) {
		let mut state = self.feed.inner.state.lock().unwrap();
		state.listeners -= 1;
		if state.listeners == 0 {
			// Last listener out: stop decoding and release the subscription.
			if let Some(running) = state.running.take() {
				running.task.abort();
			}
		}
	}
}

/// One decode session: runs until the source ends or errors, then clears
/// itself from the feed state so the next listener starts a fresh session.
async fn run<S: Source>(inner: Arc<Inner<S>>, sender: broadcast::Sender<Item<S::Frame>>) {
	match decode(&inner, &sender).await {
		// Dropping the sender after Finished closes every listener cleanly.
		Ok(()) => {
			let _ = sender.send(Item::Finished);
			// Outside the state lock: the slot releases its hold on this feed.
			S::finished(&inner.decoder);
		}
		// Dropping the sender without Finished reads as an error downstream. A holder keeps its
		// demand, for the next listener or [`Feed::revive`] to start a fresh session on.
		Err(err) => tracing::warn!(%err, "shared decode session failed"),
	}

	let mut state = inner.state.lock().unwrap();
	// Only clear if this session is still the current one: a full teardown and
	// restart may have raced this exit.
	if state
		.running
		.as_ref()
		.is_some_and(|run| run.sender.same_channel(&sender))
	{
		state.running = None;
	}
}

/// Video GOPs decode independently in arrival order. Audio must feed packets
/// in presentation order even if QUIC delivered a newer group first.
enum Groups {
	Independent(Box<moq_net::track::Subscriber>),
	Continuous(Box<moq_net::track::Ordered>),
}

impl Groups {
	fn is_skipped(&self, range: std::ops::Range<u64>) -> bool {
		match self {
			Self::Independent(reader) => reader.is_skipped(range),
			Self::Continuous(reader) => reader.is_skipped(range),
		}
	}

	fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<moq_net::Result<Option<moq_net::group::Consumer>>> {
		match self {
			Self::Independent(reader) => reader.poll_recv_group(waiter),
			Self::Continuous(reader) => reader.poll_next_group(waiter),
		}
	}

	fn timescale(&self) -> Option<Timescale> {
		match self {
			Self::Independent(reader) => reader.info().timescale,
			Self::Continuous(reader) => reader.info().timescale,
		}
	}

	fn update(&mut self, start: Start) -> moq_net::Result<()> {
		match self {
			Self::Independent(reader) => reader.update(asking(start)),
			Self::Continuous(reader) => reader.update(asking(start)),
		}
	}
}

/// Every group from `start` on, ascending, since [`decode`] finishes one group before it reads
/// the next.
fn asking(start: Start) -> Subscription {
	Subscription::default().with_ranges([Range::from(start).with_order(Order::Ascending)])
}

/// How the feed joins at the source's latest group and keeps each later one for [`SUPERSEDED`]:
/// every rung mirrors each source group as a whole, so a tail dropped because the next group
/// began costs viewers the entire output group.
enum Join {
	/// Asking for the latest group alone.
	Latest,
	/// Asking for every group from the one joined, since a budget already reaches back past it
	/// to groups that a cold start would have to decode before the live edge.
	Pinned(kio::clock::Instant),
	/// Asking for every group within [`SUPERSEDED`], which no longer reaches past the join.
	Budgeted,
}

/// The groups taken from the source and not decoded yet, which hands over whatever it holds.
#[derive(Default)]
struct Backlog(std::collections::VecDeque<moq_net::group::Consumer>);

impl Backlog {
	/// The next group to decode, after everything here already. With `budgeted`, a decoder that
	/// fell behind passes over each one superseded for [`SUPERSEDED`], by arrival or by media time.
	fn poll_next(
		&mut self,
		reader: &mut Groups,
		budgeted: bool,
		waiter: &kio::Waiter,
	) -> Poll<moq_net::Result<Option<moq_net::group::Consumer>>> {
		let ended = loop {
			match reader.poll_next(waiter) {
				Poll::Ready(Ok(Some(group))) => {
					let at = self.0.partition_point(|held| held.start < group.start);
					self.0.insert(at, group);
				}
				ended => break ended,
			}
		};
		while budgeted && self.superseded(reader.timescale()) {
			self.0.pop_front();
		}
		// An error is read again once what came before it is decoded.
		match self.0.pop_front() {
			Some(group) => Poll::Ready(Ok(Some(group))),
			None => ended,
		}
	}

	/// Whether the first group is too old to decode.
	fn superseded(&self, timescale: Option<Timescale>) -> bool {
		let (Some(first), Some(next), Some(last)) = (self.0.front(), self.0.get(1), self.0.back()) else {
			return false;
		};
		let time = |key| Timestamp::new(key, timescale?).ok()?.try_into().ok();
		let behind = (time(last.start).zip(time(first.end().unwrap_or(next.start))))
			.is_some_and(|(last, reach): (Duration, Duration)| last.saturating_sub(reach) >= SUPERSEDED);
		behind || next.created().elapsed() >= SUPERSEDED
	}
}

impl Join {
	/// Move the ranges along as `group` is read.
	fn read(&mut self, group: u64, reader: &mut Groups) -> moq_net::Result<()> {
		let now = kio::clock::now();
		match self {
			Self::Latest => {
				reader.update(Start::Time(group))?;
				*self = Self::Pinned(now);
			}
			// A group is stale once its successor has been here for the budget, and everything
			// below the join was superseded by the time it was read.
			Self::Pinned(joined) if now.saturating_duration_since(*joined) >= SUPERSEDED => {
				reader.update(Start::Live {
					min: None,
					max: Some(SUPERSEDED),
				})?;
				*self = Self::Budgeted;
			}
			Self::Pinned(_) | Self::Budgeted => {}
		}
		Ok(())
	}
}

/// Subscribe to the source and decode group for group into the channel.
async fn decode<S: Source>(inner: &Inner<S>, sender: &broadcast::Sender<Item<S::Frame>>) -> Result<(), Error> {
	let container = inner.config.wire()?;
	let mut session = Session::Open(inner.config.open(&inner.decoder).await?);

	let mut join = Join::Latest;
	let subscriber = inner
		.broadcast
		.track(&inner.name)?
		.subscribe(asking(Start::LATEST))
		.await?;
	let mut subscriber = if S::CONTINUOUS {
		Groups::Continuous(Box::new(subscriber.ordered()))
	} else {
		Groups::Independent(Box::new(subscriber))
	};

	let mut backlog = Backlog::default();
	let mut skips = Skips::default();
	let mut joined = None;
	// A skip recording wakes this read, so one landing while the source pauses is named then.
	// Asked after the read registers, so a skip recorded just before that is seen here instead.
	loop {
		let pending = match &session {
			Session::Open(decoder) => S::pending(decoder),
			_ => None,
		};
		let read = kio::wait(|waiter| {
			let read = backlog.poll_next(&mut subscriber, matches!(join, Join::Budgeted), waiter);
			skips.recheck(&subscriber, sender);
			if read.is_pending()
				&& pending
					.and_then(|held| held.end)
					.is_some_and(|end| subscriber.is_skipped(end..end.saturating_add(1)))
			{
				return Poll::Ready(None);
			}
			read.map(Some)
		});
		// Don't keep a paused stream's tail longer than the live backlog budget.
		let read = if matches!(&session, Session::Open(decoder) if S::waiting(decoder)) {
			kio::clock::timeout(SUPERSEDED, read).await.ok().flatten()
		} else {
			read.await
		};
		if let Some(held) = pending
			&& !matches!(&read, Some(Ok(Some(group))) if held.continues(group.start))
			&& let Session::Open(decoder) = &mut session
			&& let Err(err) = S::drain(decoder, sender).await
		{
			tracing::warn!(%err, "could not drain the decoder; reopening it");
			session = Session::Closed;
		}
		let Some(read) = read else { continue };
		let Some(mut group) = read? else { break };
		join.read(group.start, &mut subscriber)?;
		// Freeze the source's live edge once. A relay may still be sending the
		// cached prefix, even across groups, when our first group becomes readable.
		let edge = *joined.get_or_insert_with(|| {
			let local = Position::new(group.start, group.frame_count().saturating_sub(1) as u64);
			let waiter = &kio::Waiter::noop();
			let largest = match &mut subscriber {
				Groups::Independent(reader) => reader.poll_largest(waiter),
				Groups::Continuous(reader) => reader.poll_largest(waiter),
			};
			match largest {
				Poll::Ready(Some(reported)) => reported.max(local),
				_ => local,
			}
		});
		let (mut decoder, suspect) = match std::mem::replace(&mut session, Session::Closed) {
			Session::Closed => (inner.config.open(&inner.decoder).await?, false),
			Session::Open(decoder) => (decoder, false),
			Session::Suspect(decoder) => (decoder, true),
		};

		// Sends only fail with zero receivers, which is fine: teardown aborts
		// this task at the next await anyway.
		skips.arrived(group.start, &subscriber, sender);
		S::start(&mut decoder, group.start, sender);

		// A lost group is never finished short, and every rung hears of it now
		// rather than at a next group that may never come.
		let outcome = decode_group::<S>(
			&container,
			&mut decoder,
			&mut group,
			edge,
			&mut skips,
			&subscriber,
			sender,
		)
		.await;
		// Even a group lost before its first packet breaks a deferred decode chain.
		let pending = S::pending(&decoder).is_some();
		let outcome = match outcome {
			Decoded::Unfed if pending => Decoded::Cut,
			other => other,
		};
		let item = match outcome {
			Decoded::Whole => Item::End(group.end()),
			Decoded::Unfed | Decoded::Cut | Decoded::Failed => Item::Lost,
		};
		// A corrupt packet costs its own group, not a new hardware session: each video group
		// decodes from its own keyframe, so the next one starts clean on the reset decoder. A
		// decoder let go here closes before the next one opens, so replacing it never needs a
		// second hardware session.
		session = match outcome {
			Decoded::Whole => Session::Open(decoder),
			// The decoder never saw it, so holds nothing to discard.
			Decoded::Unfed if suspect => Session::Suspect(decoder),
			Decoded::Unfed => Session::Open(decoder),
			// Its reset did not help, such as when the driver lost the session.
			Decoded::Failed if suspect => Session::Closed,
			Decoded::Cut | Decoded::Failed => match S::lost(&mut decoder, sender).await {
				Ok(()) if suspect || matches!(outcome, Decoded::Failed) => Session::Suspect(decoder),
				Ok(()) => Session::Open(decoder),
				Err(err) => {
					tracing::warn!(%err, "could not reset the decoder; reopening it");
					Session::Closed
				}
			},
		};
		skips.ended(group.start, &item);
		if !pending || !matches!(outcome, Decoded::Whole) {
			let _ = sender.send(item);
		}
	}
	skips.recheck(&subscriber, sender);
	if let Session::Open(decoder) | Session::Suspect(decoder) = &mut session {
		S::finish(decoder, sender)?;
	}
	Ok(())
}

/// The runs between source groups the feed has named skipped, or has yet to.
#[derive(Default)]
struct Skips {
	/// One past the newest group read, and where the next pause may start: that group's End
	/// once it ended whole, since no group starts inside a whole group's span.
	after: Option<(u64, u64)>,
	/// The last run below a group not known skipped when that group arrived, as
	/// `(from, pause, group)`. A skip travels apart from the group above it, so it may land
	/// later: asked again as each frame arrives and whenever the read for the next group wakes.
	unproven: Option<(u64, u64, u64)>,
}

impl Skips {
	/// Name the run below group `start` if the source declared it skipped, or keep it to ask
	/// again.
	fn arrived<T: Clone>(&mut self, start: u64, subscriber: &Groups, sender: &broadcast::Sender<Item<T>>) {
		self.recheck(subscriber, sender);
		let (from, pause) = self.after.unwrap_or((0, 0));
		if pause < start {
			match subscriber.is_skipped(pause..start) {
				true => drop(sender.send(Item::Skip(from..start))),
				false => self.unproven = Some((from, pause, start)),
			}
		}
	}

	/// Name the run kept from an earlier group once the source declared it skipped.
	fn recheck<T: Clone>(&mut self, subscriber: &Groups, sender: &broadcast::Sender<Item<T>>) {
		if let Some((from, pause, start)) = self.unproven
			&& subscriber.is_skipped(pause..start)
		{
			self.unproven = None;
			let _ = sender.send(Item::Skip(from..start));
		}
	}

	/// Group `start` ended as `item` says.
	fn ended<T>(&mut self, start: u64, item: &Item<T>) {
		// A group arriving late below a newer one moves nothing back.
		let next = start.saturating_add(1);
		let pause = match item {
			Item::End(Some(end)) => (*end).max(next),
			_ => next,
		};
		if self.after.is_none_or(|(from, _)| next > from) {
			self.after = Some((next, pause));
		}
	}
}

/// The decoder between source groups.
enum Session<D> {
	/// None: the last one could not be reset, so the next group opens another.
	Closed,
	Open(D),
	/// Reset after failing a group, and yet to decode one whole since. Failing another means
	/// the reset did not help.
	Suspect(D),
}

/// How a source group left the decoder.
enum Decoded {
	/// It arrived and decoded whole.
	Whole,
	/// It was lost before the decoder took any of it.
	Unfed,
	/// It was lost part way, or the decoder dropped some of it without failing, so the decoder may
	/// hold some of it.
	Cut,
	/// The decoder failed on it, and may hold anything.
	Failed,
}

/// Decode one source group into the channel.
async fn decode_group<S: Source>(
	container: &moq_mux::catalog::hang::Wire,
	decoder: &mut S::Decoder,
	group: &mut moq_net::group::Consumer,
	edge: Position,
	skips: &mut Skips,
	subscriber: &Groups,
	sender: &broadcast::Sender<Item<S::Frame>>,
) -> Decoded {
	let dropped = S::dropped(decoder);
	let mut first = true;
	let mut interrupted = false;
	loop {
		let lost = if first { Decoded::Unfed } else { Decoded::Cut };
		let catching_up = Position::new(group.start, group.index()) <= edge;
		let read = if S::waiting(decoder) {
			match kio::clock::timeout(SUPERSEDED, group.read_frame()).await {
				Ok(read) => read,
				Err(_) => {
					if let Err(err) = S::drain(decoder, sender).await {
						tracing::warn!(%err, "could not drain a paused source group");
						return Decoded::Failed;
					}
					// A pause after the first access unit released the preceding tail but
					// cleared this group's references too. No more deltas can follow it.
					interrupted = !first;
					continue;
				}
			}
		} else {
			group.read_frame().await
		};
		skips.recheck(subscriber, sender);
		let wire = match read {
			Ok(Some(wire)) => wire,
			Ok(None) => break,
			// A failed group read loses that group alone, such as one its
			// publisher gave up; a failed track ends `recv_group` instead.
			Err(err) => {
				tracing::debug!(%err, group = group.start, "lost a source group");
				return lost;
			}
		};
		let frames = match container.decode(wire) {
			Ok(frames) => frames,
			Err(err) => {
				tracing::warn!(%err, group = group.start, "could not parse a source group");
				return lost;
			}
		};
		for mut frame in frames {
			if interrupted && !frame.payload.is_empty() {
				return Decoded::Cut;
			}
			// Legacy has no keyframe bit. The first picture of a group is always a keyframe.
			frame.keyframe |= first;
			first = false;
			if let Err(err) = S::decode(decoder, frame, catching_up, sender).await {
				tracing::warn!(%err, group = group.start, "could not decode a source group");
				return Decoded::Failed;
			}
		}
	}

	let end = group
		.end()
		.map(|end| {
			let time = group.timescale().map(|scale| moq_net::Timestamp::new(end, scale));
			time.transpose().map(|time| (end, time))
		})
		.transpose();
	let boundary = match end {
		Ok(end) => S::boundary(decoder, end, sender).await,
		Err(err) => Err(err.into()),
	};
	if let Err(err) = boundary {
		tracing::warn!(%err, group = group.start, "could not finish decoding a source group");
		return Decoded::Failed;
	}
	// Asked after the boundary, which a decoder may only report the last pictures at.
	let dropped = S::dropped(decoder) - dropped;
	if dropped > 0 {
		tracing::warn!(
			dropped,
			group = group.start,
			"the decoder dropped pictures of a source group"
		);
		return Decoded::Cut;
	}
	Decoded::Whole
}

#[cfg(test)]
mod test;
