use super::*;
use crate::coding::Encoder;
use bytes::Buf;

/// Lite-05/06 carry a name's stream track and datagram track on one subscription: a name
/// with a stream track carries its datagram track beside it (see [`LegacyDatagrams`]), and
/// one with none is served from its datagram track alone.
///
/// Once the stream track's lookup is pending, the request asks for the datagram track too,
/// since a handler may leave a name it doesn't serve unanswered: a local datagram track
/// answers the name without waiting for the stream track's lookup, which resolves later
/// through an origin, so the request keeps this until one of them answers. A datagram track
/// waits for the stream track's answer instead while a producer serves the stream track. A
/// relayed broadcast's is asked for only once its stream track is not found (see
/// [`crate::broadcast::Consumer::has_local_datagrams`]). Of a name whose two kinds are both
/// asked for on demand, the first answered serves it.
pub(super) struct Legacy {
	broadcast: crate::broadcast::Consumer,
	name: String,
	/// The name's datagram track, asked for beside the stream track: `None` until asked, as
	/// a relayed broadcast's stays, and `Some(None)` once a handler refused it. Held as a
	/// lookup, so it counts no subscription until a SUBSCRIBE sets its priority.
	datagrams: Option<Option<datagram::Consumer>>,
	/// A SUBSCRIBE's: the holds its datagram track is read from (see [`HeldDatagrams`]).
	held: Option<HeldDatagrams>,
}

impl Legacy {
	/// The fallback for a request on `version`, or `None` when the stream track's answer stands.
	pub(super) fn new(version: Version, broadcast: &crate::broadcast::Consumer, name: &str) -> Option<Box<Self>> {
		(version.has_datagrams() && !version.has_datagram_tracks()).then(|| {
			Box::new(Self {
				broadcast: broadcast.clone(),
				name: name.to_string(),
				datagrams: None,
				held: None,
			})
		})
	}

	/// Serve a SUBSCRIBE: the datagram track it picks is read from the position of a hold of
	/// that same track, if any. Checked as it picks, since a pipelined SUBSCRIBE can wait on
	/// its stream track while the TRACK beside it is answered.
	pub(super) fn adopting(mut self: Box<Self>, held: &HeldDatagrams) -> Box<Self> {
		self.held = Some(held.clone());
		self
	}

	/// `consumer`, or a hold's clone of the same track, read from that hold's answer on.
	fn adopt(&self, consumer: datagram::Consumer) -> datagram::Consumer {
		self.held
			.as_ref()
			.and_then(|held| held.find(&consumer))
			.unwrap_or(consumer)
	}

	/// The name's live datagram track, asking no handler: the request's own ask once
	/// answered, or one published or already asked for. An unanswered ask is dropped,
	/// which withdraws it.
	pub(super) fn live(mut self) -> Option<datagram::Consumer> {
		let answered = self
			.datagrams
			.take()
			.flatten()
			.filter(|asked| matches!(asked.poll_info(&kio::Waiter::noop()), Poll::Ready(Ok(_))));
		let consumer = answered.or_else(|| self.broadcast.datagrams_live(&self.name))?;
		Some(self.adopt(consumer))
	}

	/// The datagram track to serve before the stream track answers: one a local handler or
	/// producer answered while no producer serves the stream track. Pending otherwise,
	/// waking with the stream track's lookup, which the caller polls first.
	pub(super) fn poll_datagrams(legacy: &mut Option<Box<Self>>, waiter: &kio::Waiter) -> Poll<datagram::Consumer> {
		let Some(this) = legacy else {
			return Poll::Pending;
		};
		if this.datagrams.is_none() {
			// A relayed broadcast is left unasked, for the stream track's not-found to ask. So
			// is a name nothing can answer yet, until a handler exists: asking it anyway joins
			// and leaves an origin's front, waking whoever watches that.
			ready!(this.broadcast.poll_local_datagrams(&this.name, waiter));
			// One that stopped answering since is a refusal, as a handler leaving is.
			this.datagrams = Some(this.broadcast.datagrams_lookup(&this.name).ok());
		}
		let asked = this.datagrams.as_mut().expect("asked above");
		let Some(consumer) = asked else {
			return Poll::Pending;
		};
		match ready!(consumer.poll_info(waiter)) {
			Ok(_) if this.broadcast.publishes_track(&this.name) => Poll::Pending,
			Ok(_) => {
				let consumer = asked.take().expect("checked above");
				Poll::Ready(this.adopt(consumer))
			}
			Err(_) => {
				*asked = None;
				Poll::Pending
			}
		}
	}

	/// The datagram track to serve instead when the stream track's lookup was refused as
	/// `refusal` says: only a name with no stream track has one. The refusal's error otherwise.
	pub(super) fn datagrams(legacy: Option<Box<Self>>, refusal: track::Refusal) -> Result<datagram::Consumer, Error> {
		let Some(mut legacy) = legacy.filter(|_| refusal.is_absent()) else {
			return Err(refusal.error().clone());
		};
		let asked = match legacy.datagrams.take() {
			Some(asked) => asked,
			None => legacy.broadcast.datagrams_lookup(&legacy.name).ok(),
		};
		Ok(legacy.adopt(asked.ok_or_else(|| refusal.error().clone())?))
	}
}

/// Lite-05/06: the datagram tracks this session's answered TRACKs hold, read from each
/// answer on. The requester reads TRACK_INFO as the publisher accepting the name, but the
/// datagrams flow on the SUBSCRIBE it sends alongside, a separate stream that can arrive
/// later. That SUBSCRIBE reads from a clone of the hold, keeping its position, rather than
/// from its own arrival, which would lose what was written in between, up to the track's
/// 20 ms datagram age: a SUBSCRIBE arriving later skips what expired. The requester keeps
/// its TRACK open until the SUBSCRIBE has a response, so the hold outlasts its arrival.
///
/// A hold is matched by the track it reads, not by name, so one left on a track a route
/// change replaced never stands in for the current one. It is a passive observer: it keeps
/// a position without adding demand, which the SUBSCRIBE adds when it reads the track.
#[derive(Clone, Default)]
pub(super) struct HeldDatagrams(Arc<Mutex<HeldState>>);

#[derive(Default)]
pub(super) struct HeldState {
	next: u64,
	/// Oldest first, by key.
	holds: Vec<(u64, datagram::Consumer)>,
}

impl HeldDatagrams {
	/// Hold `consumer`'s track from its position until the returned hold drops.
	pub(super) fn hold(&self, consumer: &datagram::Consumer) -> DatagramHold {
		let consumer = consumer.observe();
		let mut state = self.0.lock().unwrap();
		let key = state.next;
		state.next += 1;
		state.holds.push((key, consumer));
		DatagramHold {
			held: self.clone(),
			key,
		}
	}

	/// A clone of the oldest hold reading the same track as `consumer`, if any. Several
	/// TRACKs of one track may be open, and the SUBSCRIBE could follow any of them, so it
	/// reads from the earliest answer: a replay only duplicates, a later one would lose.
	fn find(&self, consumer: &datagram::Consumer) -> Option<datagram::Consumer> {
		let state = self.0.lock().unwrap();
		let (_, held) = state.holds.iter().find(|(_, held)| held.is_clone(consumer))?;
		Some(held.clone())
	}
}

/// One answered TRACK's entry in [`HeldDatagrams`].
pub(super) struct DatagramHold {
	held: HeldDatagrams,
	key: u64,
}

impl Drop for DatagramHold {
	fn drop(&mut self) {
		let mut state = self.held.0.lock().unwrap();
		let index = state.holds.iter().position(|(key, _)| *key == self.key);
		let consumer = index.map(|index| state.holds.remove(index));
		// Dropped outside the lock.
		drop(state);
		drop(consumer);
	}
}

/// Lite-05/06: a name's datagram track carried on the subscription of its stream track, as
/// one subscription carries both kinds there. A subscriber keeps the kind it asked for.
pub(super) struct LegacyDatagrams {
	pub(super) demand: bool,
	pub(super) id: u64,
	pub(super) priority: i8,
	/// The stream track's timescale, which TRACK_INFO declared for the subscription and so
	/// stamps its datagrams too.
	pub(super) timescale: Option<crate::Timescale>,
	pub(super) phase: DatagramPhase,
}

pub(super) enum DatagramPhase {
	/// The track's info is not known yet.
	Waiting(datagram::Consumer),
	Sending {
		consumer: datagram::Consumer,
		send: DatagramSend,
	},
	/// None will come, such as a name whose track ended or a key the wire cannot carry. The
	/// track is released, so its demand goes, while the end of the keys sent stays for the
	/// subscription's own.
	Ended { end: u64 },
}

impl LegacyDatagrams {
	/// The datagram track of the name `legacy` serves, for subscription `id` at `priority`
	/// of a stream track with `timescale`, or `None` when the version has no fallback or
	/// no datagram track is live. A relay holds one for each old-version stream track it
	/// subscribes to, so this asks no handler: a request would subscribe to the name again.
	/// The request's own ask joins only once answered, the track then being live.
	pub(super) fn join(
		legacy: Option<Box<Legacy>>,
		id: u64,
		priority: i8,
		timescale: Option<crate::Timescale>,
	) -> Option<Self> {
		let legacy = legacy?;
		let demand = legacy.broadcast.has_local_datagrams();
		let mut consumer = legacy.live()?;
		if demand {
			consumer.set_priority(priority);
		}
		Some(Self {
			demand,
			id,
			priority,
			timescale,
			phase: DatagramPhase::Waiting(consumer),
		})
	}

	/// SUBSCRIBE_END's exclusive end given the stream track's own, and the span above the
	/// stream's end to drop first; see [`DatagramEnd::settle`].
	pub(super) fn settle(&self, stream_end: u64) -> (u64, Option<Range<u64>>) {
		let sent = match &self.phase {
			DatagramPhase::Waiting(_) => 0,
			DatagramPhase::Sending { send, .. } => send.end,
			DatagramPhase::Ended { end } => *end,
		};
		DatagramEnd(sent).settle(stream_end)
	}

	/// Move the datagrams to the subscriber's new `priority`.
	pub(super) fn steer(&mut self, priority: i8) {
		self.priority = priority;
		match &mut self.phase {
			DatagramPhase::Waiting(consumer) if self.demand => consumer.set_priority(priority),
			DatagramPhase::Sending { consumer, send } => {
				if self.demand {
					consumer.set_priority(priority);
				}
				send.steer(priority);
			}
			_ => {}
		}
	}

	/// Send the next datagram: `true` once one went, `false` once none will come. The
	/// subscription goes on either way.
	pub(super) fn poll_send(&mut self, shared: &Shared, waiter: &kio::Waiter) -> Poll<bool> {
		if let DatagramPhase::Waiting(consumer) = &mut self.phase {
			let info = ready!(consumer.poll_info(waiter));
			let DatagramPhase::Waiting(mut consumer) =
				std::mem::replace(&mut self.phase, DatagramPhase::Ended { end: 0 })
			else {
				return Poll::Ready(false);
			};
			let Ok(info) = info else {
				return Poll::Ready(false);
			};
			let info = info.with_timescale(self.timescale);
			let stats = consumer.delegate();
			self.phase = DatagramPhase::Sending {
				consumer,
				send: DatagramSend::new(shared, self.id, info, self.priority, stats),
			};
		}
		self.poll_next(waiter)
	}

	/// [`Self::poll_send`] once the sender is set.
	pub(super) fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<bool> {
		let DatagramPhase::Sending { consumer, send } = &mut self.phase else {
			return Poll::Ready(false);
		};
		let sent = match ready!(consumer.poll_recv_wire(waiter)) {
			Ok(Some((datagram, wire))) => send.send(datagram, wire).is_ok(),
			Ok(None) | Err(_) => false,
		};
		if !sent {
			let end = send.end;
			self.phase = DatagramPhase::Ended { end };
		}
		Poll::Ready(sent)
	}
}

/// Sends a datagram track's datagrams to one subscription, best-effort.
pub(super) struct DatagramSend {
	pub(super) session: Transport,
	pub(super) id: u64,
	pub(super) version: Version,
	/// How datagrams are stamped: every version with datagrams stamps them, a scale-less
	/// lite-07 track's with its producer's bare value.
	pub(super) stamp: Stamp,
	/// The publisher's priority for the track, which breaks subscriber priority ties.
	pub(super) publisher: i8,
	/// The subscription's send group, or `None` on a transport without groups.
	pub(super) group: Option<GroupOf<Transport>>,
	/// Counts each datagram the transport takes, under the session's current tier.
	pub(super) stats: crate::stats::Scope,
	/// Lite-05/06: one past the highest sequence the transport took, which SUBSCRIBE_END must
	/// cover.
	pub(super) end: u64,
}

/// One past the highest sequence a lite-05/06 subscription carried a datagram under, so its end
/// can declare it.
///
/// A datagram's sequence is its timestamp key, in the groups' space and sparse beside a stream
/// track's groups. A released client counts it as a group and rejects an end at or below it, so
/// the end rises above every datagram sent. It drops everything above the stream's own end too:
/// the stream owes nothing there, and a subscriber waits out its tail grace for every key below
/// SUBSCRIBE_END it was neither sent nor told was dropped. A drop over a key a datagram already
/// took is a no-op for the subscriber.
pub(super) struct DatagramEnd(pub(super) u64);

impl DatagramEnd {
	/// SUBSCRIBE_END's exclusive end given the stream track's own, `floor`, and the span
	/// `floor..end` to drop. Keys below `floor` are the stream track's, which may still be in
	/// flight, so none is dropped there.
	pub(super) fn settle(&self, floor: u64) -> (u64, Option<Range<u64>>) {
		let end = self.0.max(floor);
		(end, (end > floor).then_some(floor..end))
	}
}

impl DatagramSend {
	pub(super) fn new(
		shared: &Shared,
		id: u64,
		info: datagram::Info,
		priority: i8,
		stats: crate::stats::Scope,
	) -> Self {
		let session = shared.session.clone();
		let group = session.send_group(crate::priority::group(priority, info.priority));
		Self {
			session,
			id,
			version: shared.version,
			stamp: Stamp {
				timescale: shared.version.wire_timescale(info.timescale),
			},
			publisher: info.priority,
			group,
			stats,
			end: 0,
		}
	}

	/// Move the subscription to the subscriber's new `priority`.
	pub(super) fn steer(&mut self, priority: i8) {
		if let Some(group) = &mut self.group {
			group.set_priority(crate::priority::group(priority, self.publisher));
		}
	}

	/// Send one datagram over a QUIC datagram, newest first within the subscription. It is
	/// dropped, as a datagram may be anywhere, if its body doesn't fit the transport's
	/// datagram size or the transport has no room for it now.
	///
	/// Fails on a key the version's varints cannot carry (2^62 and up before lite-07):
	/// every datagram its source produces later is at least as far, so the subscription can
	/// deliver no more. One the network reordered below it is lost, as any datagram may be.
	pub(super) fn send(&mut self, datagram: crate::datagram::Datagram, wire: Option<u64>) -> Result<(), Error> {
		// The key before any rescaling, so datagrams a microsecond apart keep distinct
		// sequences on a version that carries one.
		let sequence = wire.unwrap_or(datagram.timestamp.value());
		let Ok(timestamp) = self.stamp.wire(datagram.timestamp) else {
			return Ok(());
		};
		let size = datagram.payload.len();
		let body = lite::Datagram {
			subscribe: self.id,
			sequence: Some(sequence),
			timestamp,
			payload: datagram.payload,
		};
		// Three varints, each at most nine bytes.
		let mut header = [0; 32];
		let mut out = &mut header[..];
		body.encode_header(&mut Encoder::new(&mut out, self.version.into()), self.version)?;
		let used = 32 - out.len();
		let mut body = header[..used].chain(body.payload);
		let max = self.session.max_datagram_size().min(lite::Datagram::MAX_SIZE);
		if body.remaining() > max {
			tracing::debug!(sequence, size = body.remaining(), max, "dropping oversized datagram");
			return Ok(());
		}
		let options = SendOptions {
			group: self.group.as_ref(),
			priority: crate::priority::in_group(sequence, 0, Order::Descending),
		};
		if self.session.send_datagram_buf(&mut body, options).is_ok() {
			self.stats.meter().datagram(size as u64);
			if !self.version.has_datagram_tracks() {
				self.end = self.end.max(sequence.saturating_add(1));
			}
		}
		Ok(())
	}
}

/// Answers a Datagrams stream (lite-07): DATAGRAMS_INFO, then the datagram track's
/// datagrams from now until it ends.
pub(super) struct DatagramServe {
	consumer: datagram::Consumer,
	id: u64,
	priority: i8,
	/// Set once DATAGRAMS_INFO is buffered.
	send: Option<DatagramSend>,
}

impl Request for DatagramServe {
	const KIND: &'static str = "datagrams";
	const GRACEFUL: bool = true;
	const DATA: bool = true;
	const HOLDS: bool = false;
	type Message = lite::Datagrams<'static>;

	fn subscribe_id(msg: &Self::Message) -> Option<u64> {
		Some(msg.id)
	}

	type Update = lite::DatagramsUpdate;

	fn decode(r: &mut Decoder<'_>, version: Version) -> Result<Self::Message, DecodeError> {
		lite::Datagrams::decode(r, version).map(lite::Datagrams::into_owned)
	}

	fn target(msg: &Self::Message) -> (&crate::Path, &str) {
		(&msg.broadcast, &msg.track)
	}

	fn take_track(msg: &mut Self::Message) -> Cow<'static, str> {
		std::mem::take(&mut msg.track)
	}

	fn identity(msg: &Self::Message) -> Option<&crate::Identity> {
		msg.identity.as_ref()
	}

	fn node(msg: &Self::Message) -> Option<crate::route::NodeName> {
		msg.node
	}

	fn start(
		_: &Shared,
		msg: Self::Message,
		track: &str,
		broadcast: crate::broadcast::Consumer,
	) -> Result<Self, Error> {
		let mut consumer = broadcast.datagrams(track)?;
		consumer.set_priority(msg.priority);
		Ok(Self {
			consumer,
			id: msg.id,
			priority: msg.priority,
			send: None,
		})
	}

	fn via(&self) -> Option<(Via, WritePath)> {
		Some((self.consumer.via(), |writer, path| {
			writer.buffer(&lite::DatagramsResponse::Path(path))
		}))
	}

	fn update(&mut self, update: lite::DatagramsUpdate) {
		self.priority = update.priority;
		self.consumer.set_priority(update.priority);
		if let Some(send) = &mut self.send {
			send.steer(update.priority);
		}
	}

	fn poll(
		&mut self,
		shared: &Shared,
		writer: &mut Writer<crate::transport::boxed::SendStream, Version>,
		waiter: &kio::Waiter,
	) -> Poll<Result<ControlFlow<()>, Error>> {
		if self.send.is_none() {
			let info = ready!(self.consumer.poll_info(waiter))?;
			// Ahead of the datagrams, which a subscriber drops until it lands.
			writer.set_priority(crate::coding::TRACK_INFO_SEND_ORDER);
			writer.buffer(&lite::DatagramsResponse::Info(info.into()))?;
			let stats = self.consumer.delegate();
			self.send = Some(DatagramSend::new(shared, self.id, info, self.priority, stats));
		}
		ready!(writer.poll_flush(waiter))?;
		let send = self.send.as_mut().expect("set above");
		match ready!(self.consumer.poll_recv_wire(waiter))? {
			Some((datagram, wire)) => {
				send.send(datagram, wire)?;
				Poll::Ready(Ok(ControlFlow::Continue(())))
			}
			None => Poll::Ready(Ok(ControlFlow::Break(()))),
		}
	}
}
