use super::*;

/// Mark where the track ends, as an END_OF_TRACK object said.
///
/// PUBLISH_DONE carries no end location, so this is what lets a subscriber
/// learn the end before the live edge reaches it. A boundary at or below a group already
/// received is the publisher breaking its own end, which no later group can repair. A
/// marker that lands after the subscription already ended (its grace expired) changes
/// nothing. A marker carrying properties has nowhere to keep them, since the end is
/// track-level, so the track is refused rather than lose them.
pub(super) fn end_track(track: &mut track::Producer, end: track::Position, properties: bool) -> Result<(), Error> {
	if properties {
		tracing::warn!(?end, "END_OF_TRACK properties are unsupported");
		let _ = track.clone().abort(Error::Stream(crate::StreamError::NotSupported));
		return Err(Error::Stream(crate::StreamError::NotSupported));
	}
	// Lower groups may still be on the wire, behind the one that carried the end: the
	// received copy holds readers at a hole for the grace.
	if let Err(err) = track.finish_at(end) {
		tracing::warn!(%err, ?end, "invalid END_OF_TRACK");
		let _ = track.clone().abort(Error::ProtocolViolation);
		return Err(Error::ProtocolViolation);
	}
	Ok(())
}

/// How [`Subscriber::open_group`] resolved a subgroup stream.
pub(super) enum Opened {
	/// The group producer the stream writes into, the Object ID the stream starts at, and the
	/// one below which the group already holds its objects.
	Group {
		producer: group::Producer,
		start: u64,
		repeated: u64,
	},
	/// A standalone terminal marker, which creates no payload group, and whether it
	/// carried properties.
	EndOfTrack { object: u64, properties: bool },
}

impl Opened {
	/// A stream starting at `start` that repeats nothing `producer` holds.
	pub(in crate::ietf::subscriber) fn group(producer: group::Producer, start: u64) -> Self {
		Self::Group {
			producer,
			start,
			repeated: 0,
		}
	}
}

/// How a subgroup stream ended cleanly.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Ended {
	/// The stream finished, or carried an explicit end of group.
	Group,
	/// It carried an END_OF_TRACK after the group's last object, and whether that
	/// marker carried properties.
	Track { object: u64, properties: bool },
}

use super::object::{END_OF_GROUP, END_OF_TRACK};

/// The start of a subgroup stream's first object, peeked before its group is created.
#[derive(Debug, Clone, Copy)]
pub(super) struct FirstObject {
	/// The Object ID, which the first object's delta is.
	pub(in crate::ietf::subscriber) id: u64,
	pub(in crate::ietf::subscriber) end_of_track: bool,
	pub(in crate::ietf::subscriber) has_properties: bool,
}

/// [`FirstObject`] for a stream whose objects carry extensions, or don't.
#[derive(Debug)]
pub(super) struct PeekFirst<const EXTENSIONS: bool>(FirstObject);

/// The first Object ID alone, which names a compact stream's subgroup.
#[derive(Debug)]
pub(super) struct PeekId(u64);

impl<'a> Decode<'a, Version> for PeekId {
	fn decode(buf: &mut Decoder<'a>, _: Version) -> Result<Self, DecodeError> {
		Ok(Self(buf.varint()?))
	}
}

impl<'a, const EXTENSIONS: bool> Decode<'a, Version> for PeekFirst<EXTENSIONS> {
	fn decode(buf: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		let id = buf.varint()?;
		let has_properties = if EXTENSIONS {
			let ObjectExtensionsLength(size) = ObjectExtensionsLength::decode(buf, version)?;
			buf.slice(size)?;
			size != 0
		} else {
			false
		};
		let size = buf.varint()?;
		let end_of_track = size == 0 && buf.varint()? == END_OF_TRACK;
		Ok(Self(FirstObject {
			id,
			end_of_track,
			has_properties,
		}))
	}
}

/// Receives one subgroup stream into its subscription's track.
pub(in crate::ietf) struct RecvGroup {
	state: RecvGroupState,
}

#[kio::machine(self.state: RecvGroupState)]
impl RecvGroup {
	pub(in crate::ietf) fn new() -> Self {
		Self {
			state: RecvGroupState::Start,
		}
	}

	pub(in crate::ietf) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
	) -> Poll<Result<(), Error>> {
		let group: ietf::GroupHeader = wait!(Header => stream.poll_decode(waiter))?;
		// Parked below every other stream until its alias resolves, so a full window stops it
		// before the SUBSCRIBE_OK or PUBLISH it waits on.
		stream.set_priority(crate::priority::RECV_PARKED);

		if group.sub_group_id != 0 {
			tracing::warn!(sub_group_id = %group.sub_group_id, "subgroup ID is not supported, dropping stream");
			return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
		}

		// SUBSCRIBE_OK or PUBLISH can be reordered behind this stream. Hold only the
		// subgroup header while waiting so the data stream cannot consume flow control.
		let aliases = this.state.lock().aliases.consume();
		let mut resolving: ResolveAlias = ResolveAlias::new(&this.runtime, aliases, group.track_alias);
		// Unread meanwhile, so a reset or an eviction would otherwise go unseen, and an evicted
		// stream holds further eviction off until it is stopped.
		let resolved = wait!(Resolve => match resolving.poll(waiter) {
			Poll::Ready(resolved) => Poll::Ready(Ok(resolved)),
			Poll::Pending => {
				stream.park();
				stream.poll_reset(waiter).map(Err)
			}
		})?;
		let request_id = match resolved {
			Ok(request_id) => request_id,
			// Ours: we cancelled the subscription and the publisher has not stopped yet.
			Err(err @ Error::Stream(crate::StreamError::Cancel)) => {
				tracing::debug!(track_alias = %group.track_alias, "dropping group for a cancelled subscription");
				return Poll::Ready(Err(err));
			}
			// Theirs: nothing ever bound this alias. Either the publisher sent data for a
			// track it never acknowledged, or SUBSCRIBE_OK is more than a timeout behind.
			Err(err) => {
				tracing::warn!(
					track_alias = %group.track_alias,
					timeout = ?TRACK_ALIAS_TIMEOUT,
					"unknown track alias: no SUBSCRIBE_OK bound it"
				);
				return Poll::Ready(Err(err));
			}
		};

		let state = this.state.lock();
		let held = state
			.subscribes
			.get(&request_id)
			.ok_or(Error::Stream(crate::StreamError::NotFound))?;
		let mut track: track::Producer = held
			.producer
			.clone()
			.ok_or(Error::Stream(crate::StreamError::NotFound))?;
		let timing: Option<Timescale> = held.timing;
		let fill: kio::Producer<Fill> = held.fill.clone();
		let headless: bool = held.headless_through.is_some_and(|through| group.group_id <= through);
		// Every data stream counts toward PUBLISH_DONE's Stream Count, even one dropped
		// below, and the subscription's end waits until it is read.
		let mut reading: Reading = Reading::open(&held.tail, Some(group.group_id), this.runtime.now());
		drop(state);
		let (priority, order) = track.subscription().map_or((0, Default::default()), |sub| {
			(sub.policy().priority, sub.policy().order)
		});
		stream.set_priority(crate::priority::recv_group(priority, group.group_id, order));

		// Peek before creating a group: a standalone END_OF_TRACK has no payload
		// group, and a fill may already own the prefix.
		//
		// The peek inside blocks until the publisher produces the group's first object, so
		// race it against the subscription going away the same way the group read below is.
		// Otherwise dropping the local subscriber cannot end this handler.
		let passthrough: bool = !fill.read().outstanding();
		let mut opening: track::Producer = track.clone();
		let mut open: OpenGroup = OpenGroup::new(headless, timing.is_some());
		let opened = wait!(Open => match poll_gone(track, fill, waiter) {
			Poll::Ready(err) => Poll::Ready(Err(err)),
			Poll::Pending => open.poll(waiter, stream, opening, fill, group, reading),
		});
		let opened = match opened {
			// The group is at or past the end the publisher declared, which no later stream
			// can repair.
			Err(Error::Closed) => {
				tracing::warn!(group = group.group_id, "group past the declared end of track");
				let _ = track.abort(Error::ProtocolViolation);
				return Poll::Ready(Err(Error::ProtocolViolation));
			}
			Err(Error::MalformedTrack) => {
				tracing::warn!(group = group.group_id, "malformed track");
				let _ = track.abort(Error::MalformedTrack);
				return Poll::Ready(Err(Error::MalformedTrack));
			}
			Err(err) => return Poll::Ready(Err(err)),
			Ok(opened) => opened,
		};
		let (producer, start, repeated) = match opened {
			Opened::Group {
				producer,
				start,
				repeated,
			} => (producer, start, repeated),
			// A standalone terminal carries a Location, not a payload group.
			Opened::EndOfTrack { object, properties } => {
				let end = if timing.is_some() && object > 0 {
					let frame = track
						.consume()
						.peek_group(group.group_id)
						.filter(|existing| existing.is_finished())
						.map(|existing| existing.timed_frame(object).unwrap_or(existing.frame_count() as u64));
					timed_track_end(group.group_id, frame)?
				} else {
					track::Position::new(group.group_id, object)
				};
				return Poll::Ready(end_track(&mut track, end, properties));
			}
		};

		if passthrough || producer.wire().is_none() {
			let first_id = start.max(producer.frame_count() as u64);
			producer.set_wire(group::Wire {
				sparse: false,
				first_object: group.flags.first_object && first_id == start,
				first_id,
				extensions: group.flags.has_extensions,
				has_end: group.flags.has_end,
				hole: None,
				last: None,
			})?;
		}

		// Guarded: this handler can be dropped at any wait below, and a group producer
		// that dies without a terminal leaves its consumer waiting on nothing.
		let mut producer: crate::recv::Group = crate::recv::Group::new(producer);
		let observing: group::Handle = producer.handle().clone();

		let mut ingest: GroupIngest = GroupIngest::new(this.version, &group, timing);
		ingest.expected_first = Some(start);
		ingest.repeated = repeated;
		ingest.track = Some(track.clone());
		let res = wait!(Ingest => {
			if let Poll::Ready(err) = track.poll_aborted(waiter) {
				Poll::Ready(Err(err))
			} else if let Poll::Ready(err) = observing.poll_aborted(waiter) {
				Poll::Ready(Err(err))
			} else {
				ingest.poll(stream, producer, waiter)
			}
		});

		let res = match res {
			Err(err @ Error::Stream(crate::StreamError::Cancel)) => {
				let _ = producer.abort(err);
				Ok(())
			}
			// The peer's fault: a group we cannot carry, or one it sent malformed.
			Err(
				err @ (Error::Stream(crate::StreamError::NotSupported)
				| Error::Session(SessionError::ProtocolViolation)
				| Error::Decode(_)
				| Error::WrongSize
				| Error::Stream(crate::StreamError::FrameTooLarge)
				| Error::Stream(crate::StreamError::GroupTooLarge)),
			) => {
				tracing::warn!(%err, group = %producer.key, "refusing group");
				let _ = producer.abort(err.clone());
				// Return the refusal to the dispatcher so it sends STOP_SENDING.
				Err(err)
			}
			// The track is malformed, not just this group, so no later group is trusted.
			Err(Error::MalformedTrack) => {
				tracing::warn!(group = %producer.key, "malformed track");
				let _ = producer.abort(Error::MalformedTrack);
				let _ = track.abort(Error::MalformedTrack);
				Err(Error::MalformedTrack)
			}
			// The peer reset the stream, the transport failed, or the track went away.
			Err(err) => {
				tracing::debug!(%err, group = %producer.key, "group error");
				match stream.evicted() {
					true => producer.evict(),
					false => {
						let _ = producer.abort(err);
					}
				}
				Ok(())
			}
			Ok(ended) => {
				// A standalone tail has no frame ordinal for its first object. Consume GROUP_FIN
				// but never advertise this copy as whole. A stitched group retains its head's wire state.
				let tail = producer
					.wire()
					.is_some_and(|wire| !wire.first_object && wire.first_id > 0);
				let frames = (timing.is_some() && !tail && matches!(ended, Ended::Track { .. }))
					.then(|| producer.frame_count() as u64);
				if tail {
					producer.finish()?;
				} else {
					finish_group(producer)?;
				}
				if let Ended::Track { object, properties } = ended {
					let end = if timing.is_some() {
						timed_track_end(group.group_id, frames)?
					} else {
						track::Position::new(group.group_id, object)
					};
					end_track(&mut track, end, properties)?;
				}
				Ok(())
			}
		};
		// Held until the group settles above, so a frame the track or group cut short drops
		// into an already-aborted group instead of reporting a loss, and the stream counts
		// toward the subscription's end for as long as it is read.
		drop((ingest, reading));
		Poll::Ready(res)
	}
}

/// Resolves a subgroup stream to the group producer it writes into, and the Object ID it
/// starts at.
///
/// The first object is peeked before any producer exists, since a standalone
/// END_OF_TRACK carries no payload group. Normally the stream then starts the
/// group. While a fill is outstanding it may instead be the tail of the group the fill
/// fetch stream began, which the first Object ID decides.
pub(super) struct OpenGroup {
	/// Whether a fill an update replaced failed to head this group, or a later one.
	pub(in crate::ietf::subscriber) headless: bool,
	/// Whether `ID_TIMESCALE` was declared, allowing sparse Object IDs.
	pub(in crate::ietf::subscriber) timed: bool,
	pub(in crate::ietf::subscriber) step: OpenStep,
}

pub(super) enum OpenStep {
	/// Peeking the compact form's first Object ID, which names its subgroup.
	PeekId,
	/// Handing a promised head to its live tail on the subgroup header alone.
	ClaimEarly,
	/// Peeking the first object.
	PeekFirst,
	/// Claiming the head a mid-group stream continues, from its first Object ID if it has one.
	ClaimTail(Option<u64>),
	/// A standalone END_OF_TRACK: consuming its marker, then refusing any byte past it.
	EndOfTrack { object: u64, properties: bool },
}

impl OpenGroup {
	pub(in crate::ietf) fn new(headless: bool, timed: bool) -> Self {
		Self {
			headless,
			timed,
			step: OpenStep::PeekId,
		}
	}

	/// Whether a stream with no objects ends a group it never claimed to start, while no fill
	/// failed to head that group. It proves nothing about what the group holds, which another
	/// stream or fill delivers, so it opens no group and gives none up.
	pub(in crate::ietf::subscriber) fn cut(
		&self,
		start: Option<u64>,
		header: &ietf::GroupHeader,
		fill: &kio::Producer<Fill>,
	) -> bool {
		let key = header.group_id;
		let cut = start.is_none() && !header.flags.first_object && !self.headless && !fill.read().headless(key);
		if cut {
			tracing::debug!(key, "ignoring an empty stream for a group it does not start");
		}
		cut
	}

	pub(in crate::ietf) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		track: &mut track::Producer,
		fill: &kio::Producer<Fill>,
		header: &ietf::GroupHeader,
		reading: &mut Reading,
	) -> Poll<Result<Opened, Error>> {
		let key = header.group_id;
		let headless = || self.headless || fill.read().headless(key);
		// Stats (groups/frames/bytes) are counted in the model as the group is written,
		// through the tagged `track::Producer`. A group the copy already holds arrived twice,
		// and the model has one producer per group, so the second stream is refused.
		let create = |track: &mut track::Producer| {
			track
				.claim_unopened(group::Info { start: key })?
				.ok_or(Error::Duplicate)
		};

		loop {
			match self.step {
				OpenStep::PeekId => {
					// The compact form names the subgroup by its first Object ID, so check it
					// before the rest of the object can fail and open the group as subgroup 0. A
					// stream with no objects names none, and a failed read fails again in the
					// full peek below.
					if header.flags.has_subgroup_object
						&& let Ok(Some(PeekId(id))) = ready!(stream.poll_decode_peek_maybe::<PeekId>(waiter))
						&& id != 0
					{
						tracing::warn!(sub_group_id = id, "subgroup ID is not supported, dropping stream");
						return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
					}

					// The subgroup header is enough to hand a promised head to its live tail.
					// Waiting for the next object would hold every later range update on a quiet
					// group.
					let outstanding = fill.read().outstanding();
					self.step = match !header.flags.first_object && !header.flags.has_subgroup_object && outstanding {
						true => OpenStep::ClaimEarly,
						false => OpenStep::PeekFirst,
					};
				}
				OpenStep::ClaimEarly => {
					let claimed = poll_claim_fill(fill, track, key, None, self.timed, reading, waiter);
					if claimed.is_pending() {
						// The fill may need the credit of whatever this stream leaves unread.
						stream.park();
					}
					if let Some((producer, next)) = ready!(claimed)? {
						return Poll::Ready(Ok(Opened::group(producer, next)));
					}
					self.step = OpenStep::PeekFirst;
				}
				OpenStep::PeekFirst => {
					let peeked = match header.flags.has_extensions {
						true => ready!(stream.poll_decode_peek_maybe::<PeekFirst<true>>(waiter))
							.map(|peek| peek.map(|peek| peek.0)),
						false => ready!(stream.poll_decode_peek_maybe::<PeekFirst<false>>(waiter))
							.map(|peek| peek.map(|peek| peek.0)),
					};
					let first = match peeked {
						Ok(first) => first,
						// The header arrived, so the stream counts toward the track's end. Abort
						// the group it named rather than let the track end clean without it. A
						// fill that already holds the group reports it through its own producer.
						Err(err) => {
							if let Ok(group) = create(track) {
								let _ = group.handle().abort_received(err.clone());
							}
							return Poll::Ready(Err(err));
						}
					};
					if let Some(first) = first.filter(|first| first.end_of_track) {
						// Only the stream's end may follow the track's end: an object past it
						// makes the track malformed.
						match header.flags.has_extensions {
							true => ready!(stream.poll_decode::<PeekFirst<true>>(waiter)).map(drop)?,
							false => ready!(stream.poll_decode::<PeekFirst<false>>(waiter)).map(drop)?,
						}
						self.step = OpenStep::EndOfTrack {
							object: first.id,
							properties: first.has_properties,
						};
						continue;
					}

					// Without a fill, a relay preserves the subgroup's first Object ID and
					// FIRST_OBJECT claim independently. Plain readers see only frame ordinals. A
					// head that was owed and never came is the exception: the stream is the same
					// unstitchable tail it is when it arrives before the fill settles, below,
					// unless an actual object starts the group at zero or claims FIRST_OBJECT.
					// An empty stream proves neither, even with FIRST_OBJECT set.
					if !fill.read().outstanding() {
						let start = first.map(|first| first.id);
						if self.cut(start, header, fill) {
							return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
						}
						if start.is_none_or(|id| id != 0 && !header.flags.first_object) && headless() {
							tracing::warn!(key, start, "no fill to stitch a mid-group stream onto");
							// Never arriving whole, the group is dropped so readers stop owing it.
							track.give_up(key..key + 1, crate::track::Hole::Drop);
							return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
						}
						return Poll::Ready(Ok(Opened::group(create(track)?, start.unwrap_or(0))));
					}

					// The first object's ID delta is its absolute Object ID (see `next_object_id`).
					match first.map(|first| first.id) {
						// A group delivered from its start stands alone, unless the fill already
						// headed this very key: a REQUEST_UPDATE after the one that asked for the
						// fill serves its range again. The model has one producer per group, so
						// this stream continues the head past the objects it holds, and the tail
						// the head waited for is the duplicate. A stream claiming
						// FIRST_OBJECT past Object ID 0 opens it too: the ingest refuses one whose
						// first object misses a timed group's Group ID.
						Some(id) if id == 0 || (header.flags.first_object && self.timed) => {
							let head = fill
								.write()
								.map_err(|_| Error::Stream(crate::StreamError::Cancel))?
								.claim(key, None, self.timed)?;
							return Poll::Ready(Ok(match head {
								Some((producer, repeated)) => Opened::Group {
									producer,
									start: id,
									repeated,
								},
								None => Opened::group(create(track)?, id),
							}));
						}
						// A group starting partway through is the tail of one the fill began, and
						// without that head it has a hole at the front. A stream that ends without
						// an object: the group is over and had nothing outside the fill's range,
						// so the head it delivered is the whole group.
						start => self.step = OpenStep::ClaimTail(start),
					}
				}
				OpenStep::EndOfTrack { object, properties } => {
					if ready!(stream.poll_has_more(waiter))? {
						return Poll::Ready(Err(Error::MalformedTrack));
					}
					return Poll::Ready(Ok(Opened::EndOfTrack { object, properties }));
				}
				OpenStep::ClaimTail(start) => {
					let claimed = poll_claim_fill(fill, track, key, start, self.timed, reading, waiter);
					if claimed.is_pending() {
						stream.park();
					}
					let claimed = ready!(claimed)?;
					return Poll::Ready(match (start, claimed) {
						(Some(start), Some((producer, _))) => Ok(Opened::group(producer, start)),
						(None, Some((producer, next))) => Ok(Opened::group(producer, next)),
						(None, None) if self.cut(start, header, fill) => {
							Err(Error::Stream(crate::StreamError::NotSupported))
						}
						(None, None) if !headless() => Ok(Opened::group(create(track)?, 0)),
						(start, None) => {
							tracing::warn!(key, start, "no fill to stitch a mid-group stream onto");
							track.give_up(key..key + 1, crate::track::Hole::Drop);
							Err(Error::Stream(crate::StreamError::NotSupported))
						}
					});
				}
			}
		}
	}
}

/// Take the head the fill fetch stream delivered for `key`, once it has finished
/// writing it.
///
/// The model has one producer per group, so this is the handoff: the fill owns the
/// producer while it writes objects `0..next`, and the subgroup stream carrying the rest
/// picks it up here. `start` is the Object ID that stream begins at, or `None` when it
/// carries no objects at all and simply ends the group.
///
/// Waiting is what keeps the two streams from interleaving into one producer. It ends
/// with the subscription, so a publisher that promises a fill and never delivers one
/// costs this stream and nothing else. Meanwhile this stream stops holding the
/// subscription's end open: the fill's own stream holds it if its header arrived, and
/// the grace gives up on it if not.
pub(in crate::ietf::subscriber) fn poll_claim_fill(
	fill: &kio::Producer<Fill>,
	track: &track::Producer,
	key: u64,
	start: Option<u64>,
	timed: bool,
	reading: &mut Reading,
	waiter: &kio::Waiter,
) -> Poll<Result<Option<(group::Producer, u64)>, Error>> {
	reading.park();
	let settled = ready!(match track.poll_aborted(waiter) {
		Poll::Ready(err) => Poll::Ready(Err(err)),
		Poll::Pending => fill
			.poll(waiter, |fill| match **fill {
				Fill::Requested | Fill::Serving(_) | Fill::Active => Poll::Pending,
				Fill::Ready { .. } | Fill::Done | Fill::Cancelled | Fill::Failed { .. } | Fill::Ended =>
					Poll::Ready(()),
			})
			.map(|settled| match settled {
				Ok(_) => Ok(()),
				// Fill is never explicitly closed, and this task holds a producer.
				Err(_) => {
					debug_assert!(false, "fill closed while a receive task owns it");
					Err(Error::Stream(crate::StreamError::Cancel))
				}
			}),
	});
	// Hold the end open again before taking the head: once the fill is claimed, this
	// stream is the only thing saying the group is still being read.
	reading.resume();
	settled?;
	Poll::Ready(
		fill.write()
			.map_err(|_| {
				debug_assert!(false, "fill closed while claiming its head");
				Error::Stream(crate::StreamError::Cancel)
			})?
			.claim(key, start, timed),
	)
}

/// Pumps moq-transport subgroup objects from a reader into a group producer:
/// the id delta, the extension headers, the size, the status for empty objects, and the
/// streamed payload.
pub(crate) struct GroupIngest {
	/// The track a Prior Group ID Gap skips keys on, none to ignore it.
	pub(crate) track: Option<track::Producer>,
	pub(in crate::ietf::subscriber) has_extensions: bool,
	/// The stream claims the group's first object (FIRST_OBJECT).
	pub(in crate::ietf::subscriber) first_object: bool,
	pub(in crate::ietf::subscriber) timing: Option<Timescale>,
	pub(in crate::ietf::subscriber) version: Version,
	pub(in crate::ietf::subscriber) prior_object: Option<u64>,
	/// The live tail must begin exactly after the filled head, even if it is quiet.
	pub(crate) expected_first: Option<u64>,
	/// The group already holds every object below this ID, so this stream's copies of them are
	/// read past.
	pub(in crate::ietf::subscriber) repeated: u64,
	pub(in crate::ietf::subscriber) properties: crate::model::object::Properties,
	/// The property list `properties` was read from, for a status object, which has no frame.
	pub(in crate::ietf::subscriber) raw: bytes::Bytes,
	pub(in crate::ietf::subscriber) gap: Option<u64>,
	/// The object's Prior Group ID Gap, applied only once the object proves to be a frame.
	pub(in crate::ietf::subscriber) group_gap: Option<u64>,
	/// The object's Timestamp Tie (`0x40B72`), subtracted from `Group ID + Object ID`.
	pub(in crate::ietf::subscriber) tie: Option<u64>,
	pub(in crate::ietf::subscriber) group_fin: bool,
	pub(in crate::ietf::subscriber) inflated: Option<u64>,
	pub(in crate::ietf::subscriber) phase: IngestPhase,
}

pub(super) enum IngestPhase {
	/// Reading the object id delta. Stream end here ends the group.
	Delta,
	/// Reading the extension block's size.
	ExtSize,
	/// Reading (and decoding or discarding) the extension block.
	ExtBytes { size: usize },
	/// Reading the object size.
	Size,
	/// Reading the status of an empty object.
	Status,
	/// Waiting to admit the object, or an empty one's properties, until the group's
	/// fastest reader leaves room for it.
	Admit { header: frame::Header },
	/// Streaming the object payload.
	Payload { frame: frame::Producer },
	/// Reading past the payload of an object the group already holds.
	Skip(SkipPayload),
	/// An explicit end-of-group or end-of-track status arrived, so only the stream end may
	/// follow.
	Finished(Ended),
}

impl GroupIngest {
	pub(crate) fn new(version: Version, group: &ietf::GroupHeader, timescale: Option<Timescale>) -> Self {
		Self {
			track: None,
			has_extensions: group.flags.has_extensions,
			first_object: group.flags.first_object,
			timing: timescale,
			version,
			prior_object: None,
			expected_first: None,
			repeated: 0,
			properties: Default::default(),
			raw: bytes::Bytes::new(),
			gap: None,
			group_gap: None,
			tie: None,
			group_fin: false,
			inflated: None,
			phase: IngestPhase::Delta,
		}
	}
}

impl Subscriber {
	/// Read a fill fetch stream, or a group FETCH's; see [`RecvFill`].
	#[cfg(test)]
	pub async fn recv_fill(
		&mut self,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
	) -> Result<(), Error> {
		let mut recv = RecvFill::new();
		kio::wait(|waiter| recv.poll(waiter, self, stream)).await
	}

	/// Read the fill's objects into a group producer of its own; see [`RunFill`].
	#[cfg(test)]
	pub(in crate::ietf::subscriber) async fn run_fill(
		&mut self,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		track: &mut track::Producer,
		timescale: Option<Timescale>,
		multiple: bool,
	) -> Result<Fill, Error> {
		let timing = timescale;
		let mut fill = RunFill::new(self.version, timing, multiple, 0..0);
		kio::wait(|waiter| fill.poll(waiter, stream, track)).await
	}
}

/// Reads a fill fetch stream: the head of the group a subscription joins part way through.
///
/// A draft-22 fill answers the FILL_PARAMETERS we sent and is named by the SUBSCRIBE's
/// Request ID. A draft-18 joining FETCH has its own request id, mapped back to that
/// subscription. Unlike a subgroup stream it needs no track alias. It writes the objects
/// into a group producer of its own and hands that to the subgroup stream carrying the
/// rest of the group; see [`Fill`]. A reset stream is the publisher's fill-failure
/// signal, and arrives here as a read error, which drops the head and the join with it.
/// A group FETCH's stream is handed to [`RecvGroupFetch`] instead.
pub(in crate::ietf) struct RecvFill {
	state: RecvFillState,
}

#[kio::machine(self.state: RecvFillState)]
impl RecvFill {
	pub(in crate::ietf) fn new() -> Self {
		Self {
			state: RecvFillState::Start,
		}
	}

	pub(in crate::ietf) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		this: &Subscriber,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
	) -> Poll<Result<(), Error>> {
		// The dispatcher peeked the stream type to get here.
		wait!(Kind => stream.poll_varint(waiter))?;
		let request_id: RequestId =
			wait!(Header => stream.poll_decode::<ietf::FetchHeader>(waiter).map_ok(|header| header.request_id))?;

		let group_fetch: Option<RecvGroupFetch> = this
			.state
			.lock()
			.group_fetches
			.get(&request_id)
			.cloned()
			.map(|slot| RecvGroupFetch::new(this.version, slot));
		wait!(GroupFetch => match group_fetch {
			Some(fetch) => return fetch.poll(waiter, stream),
			None => Poll::Ready(()),
		});

		let lookup = this.state.lock();
		// A draft-22 fill is named by the SUBSCRIBE's request id. A draft-18 joining
		// FETCH has its own id, which `fetches` maps back to that subscription.
		let joined = lookup.fetches.get(&request_id).copied();
		let subscribe_id: RequestId = joined.map(FillRequest::subscription).unwrap_or(request_id);
		let entry = lookup
			.subscribes
			.get(&subscribe_id)
			.ok_or(Error::Stream(crate::StreamError::NotFound))?;
		// Once an update owns the fill, a delayed initial fill cannot claim its slot.
		if joined.is_none() && entry.fetch_id.is_some() {
			return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
		}
		// A fill is one of the subscription's own data streams, so PUBLISH_DONE counts
		// it. A joining FETCH is a request of its own.
		let multiple: bool = !matches!(joined, Some(FillRequest::Joining(_)));
		let counted: Option<Reading> = multiple.then(|| Reading::open(&entry.tail, None, this.runtime.now()));
		let fill: kio::Producer<Fill> = entry.fill.clone();
		drop(lookup);

		// SUBSCRIBE_OK declares the units these object timestamps are in, and this stream can
		// be reordered ahead of it. Taking the fill in the same step is what refuses a second
		// stream for a request that asked for one fill.
		let timing: Option<Timescale> = wait!(Accept => {
			let accepted = fill.poll(waiter, |fill| match **fill {
				Fill::Requested => Poll::Pending,
				_ => Poll::Ready(()),
			});

			match accepted {
				Poll::Ready(Ok(mut fill)) => Poll::Ready(match *fill {
					Fill::Serving(timing) => {
						*fill = Fill::Active;
						Ok(timing)
					}
					// We requested no fill, or this is a second stream answering the one we
					// did. Either way its objects would duplicate a group already in flight.
					_ => Err(Error::Stream(crate::StreamError::NotSupported)),
				}),
				// Fill is never explicitly closed, and this task holds a producer.
				Poll::Ready(Err(_)) => {
					debug_assert!(false, "fill closed while a receive task owns it");
					Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)))
				}
				Poll::Pending => {
					// The SUBSCRIBE_OK may need the credit of whatever this stream leaves unread.
					stream.park();
					Poll::Pending
				}
			}
		})?;
		let filling: Filling = Filling(fill.clone());
		// A fill stream can overtake SUBSCRIBE_OK. The fill gate above is released only
		// after that response commits track Info and installs the producer.
		let installed = this.state.lock().subscribes.get(&subscribe_id).map(|subscription| {
			(
				subscription.producer.clone(),
				subscription.fill_largest,
				subscription.fill_groups(),
			)
		});
		let Some((Some(producer), fill_largest, fill_groups)) = installed else {
			// The guard cancels an unfinished head before the count lets the end go.
			drop(filling);
			drop(counted);
			return Poll::Ready(Err(Error::Stream(crate::StreamError::NotFound)));
		};
		let track: track::Producer = producer;
		let largest: Option<u64> = fill_largest;

		// Race the peer's stream against the subscription going away, the same way a
		// subgroup stream is served. Otherwise a peer that stalls partway through a payload
		// keeps this handler and its stream alive for as long as it cares to: aborting the
		// track does not close a group producer, since those lifecycles are independent.
		let serving: track::Producer = track.clone();
		let run: RunFill = RunFill::new(this.version, timing, multiple, fill_groups);
		let res = wait!(Serve => match poll_gone(track, fill, waiter) {
			Poll::Ready(err) => Poll::Ready(Err(err)),
			Poll::Pending => run.poll(waiter, stream, serving),
		});

		let head = match res.and_then(|head| head.settle(largest)) {
			Ok(head) => head,
			Err(err) => {
				if let Ok(mut state) = fill.write()
					&& !matches!(*state, Fill::Cancelled)
				{
					*state = Fill::failed(largest);
				}
				// As for a subgroup object: the track is malformed, not just this fill.
				if matches!(err, Error::MalformedTrack) {
					let _ = track.abort(Error::MalformedTrack);
				}
				drop(filling);
				drop(counted);
				return Poll::Ready(Err(err));
			}
		};

		// The subscription can end while the head is being written, and its teardown cannot
		// reach a producer this task still owns. So the handoff is where that is settled.
		let res = match fill.write() {
			Ok(mut state) => {
				state.install(head);
				Ok(())
			}
			// Fill is never explicitly closed, and this task holds a producer.
			Err(_) => {
				debug_assert!(false, "fill closed while installing its head");
				let mut head = head;
				head.cancel();
				Err(Error::Stream(crate::StreamError::Cancel))
			}
		};
		// Held to the end, the guard dropping first: it cancels an unfinished head before the
		// count, which holds the subscription's end open while this stream is read, lets go.
		drop(filling);
		drop(counted);
		Poll::Ready(res)
	}
}

/// Reads a fill's objects into a group producer of its own.
///
/// Ready with the head for the live tail to claim, or [`Fill::Done`] when the stream
/// carried no objects at all. Aborts the producer on the way out of an error, since a
/// half-written head is a group with no end.
///
/// Earlier groups finish at the next group's first object; the final group's head
/// waits for its live tail. A Prior Object ID Gap accounts for every missing ID.
///
/// A widening's fill settles every group it was asked for: one it never brings, as an End of
/// Range or the stream's end says, is reported to the track, so a reader owed it asks for it
/// on its own rather than waiting on a subscription that already passed it.
pub(super) struct RunFill {
	pub(in crate::ietf::subscriber) version: Version,
	pub(in crate::ietf::subscriber) timing: Option<Timescale>,
	/// Whether the stream may carry several groups, as a widening's fill does.
	pub(in crate::ietf::subscriber) multiple: bool,
	/// The groups the fill was asked for and has not brought or reported yet.
	pub(in crate::ietf::subscriber) owed: std::ops::Range<u64>,
	/// The group being written, the next Object ID it expects, and its producer.
	pub(in crate::ietf::subscriber) head: Option<(u64, u64, crate::recv::Group)>,
	pub(in crate::ietf::subscriber) prior_group: Option<u64>,
	/// A group the copy already owns, read past, and the next Object ID it expects.
	pub(in crate::ietf::subscriber) skipped: Option<(u64, u64)>,
	pub(in crate::ietf::subscriber) budget: kio::coop::Budget,
	pub(in crate::ietf::subscriber) first: bool,
	/// The prior entry was an End of Group, so the current group takes no more objects.
	pub(in crate::ietf::subscriber) ended: bool,
	/// The Object ID after the prior entry, when that was an End of Range.
	pub(in crate::ietf::subscriber) marked: Option<u64>,
	pub(in crate::ietf::subscriber) step: FillStep,
}
#[expect(
	clippy::large_enum_variant,
	reason = "state machine storage keeps its working state inline"
)]
pub(super) enum FillStep {
	/// Reading the next object's header.
	Header,
	/// Yielding before taking in the object just read.
	Yield(FetchedObject),
	/// Yielding after an End of Group or End of Range, so a run of them is paced like objects.
	Pace,
	/// Reading past an object of a group the copy already owns.
	Skip(SkipPayload, u64),
	/// Writing an object's payload into the head.
	Payload(FetchPayloadRecv, u64),
}

impl RunFill {
	pub(in crate::ietf) fn new(
		version: Version,
		timing: Option<Timescale>,
		multiple: bool,
		owed: std::ops::Range<u64>,
	) -> Self {
		Self {
			version,
			timing,
			multiple,
			owed,
			head: None,
			prior_group: None,
			skipped: None,
			budget: kio::coop::Budget::new(32),
			first: true,
			ended: false,
			marked: None,
			step: FillStep::Header,
		}
	}

	pub(in crate::ietf) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		track: &mut track::Producer,
	) -> Poll<Result<Fill, Error>> {
		let res = ready!(self.poll_objects(waiter, stream, track));
		self.account(track, self.owed.end, false);
		Poll::Ready(match res {
			Ok(()) => Ok(match self.head.take() {
				Some((key, next, producer)) => Fill::Ready {
					key,
					next,
					producer: producer.into_inner(),
				},
				None => Fill::Done,
			}),
			Err(err) => {
				if let Some((_, _, producer)) = self.head.take() {
					// The transport evicting the stream here is this side's cache policy, not the
					// peer's reset.
					match stream.evicted() {
						true => producer.evict(),
						false => {
							let _ = producer.abort(err.clone());
						}
					}
				}
				Err(err)
			}
		})
	}

	/// Decode fetch objects into `head`, creating its group from the first object's
	/// absolute IDs.
	pub(in crate::ietf) fn poll_objects(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		track: &mut track::Producer,
	) -> Poll<Result<(), Error>> {
		loop {
			match &mut self.step {
				FillStep::Header => {
					let object = match ready!(poll_fetch_object(stream, self.first, waiter))? {
						None => return Poll::Ready(Ok(())),
						// A fill ends where its subscription starts, which then says where
						// the group ends.
						Some(Fetched::End { .. }) => {
							self.ended = true;
							self.step = FillStep::Pace;
							continue;
						}
						Some(Fetched::Range {
							nonexistent,
							group,
							object,
						}) => {
							self.end_range(track, nonexistent, group, object)?;
							self.step = FillStep::Pace;
							continue;
						}
						Some(Fetched::Object(object)) => object,
					};
					// Past an End of Group only an object that names another group can follow.
					if std::mem::take(&mut self.ended) && object.group.is_none() {
						tracing::warn!("a fill object continues a group past its End of Group");
						return Poll::Ready(Err(Error::ProtocolViolation));
					}
					self.first = false;
					self.step = FillStep::Yield(object);
				}
				FillStep::Yield(_) => {
					ready!(self.budget.poll_yield(waiter));
					let FillStep::Yield(object) = std::mem::replace(&mut self.step, FillStep::Header) else {
						unreachable!()
					};
					self.step = self.take(object, track)?;
				}
				FillStep::Pace => {
					ready!(self.budget.poll_yield(waiter));
					self.step = FillStep::Header;
				}
				FillStep::Skip(skip, id) => {
					ready!(skip.poll(waiter, stream))?;
					let (_, next) = self.skipped.as_mut().expect("skipping a group");
					*next = id.checked_add(1).ok_or(Error::ProtocolViolation)?;
					self.step = FillStep::Header;
				}
				FillStep::Payload(recv, id) => {
					let (_, next, producer) = self.head.as_mut().expect("the head was created above");
					ready!(recv.poll(waiter, stream, producer))?;
					*next = id.checked_add(1).ok_or(Error::ProtocolViolation)?;
					self.step = FillStep::Header;
				}
			}
		}
	}

	/// Report the groups still owed below `end`, which the fill will not bring: never
	/// produced when `nonexistent`, else unknown.
	pub(in crate::ietf::subscriber) fn account(&mut self, track: &track::Producer, end: u64, nonexistent: bool) {
		let groups = self.owed.start..end.min(self.owed.end);
		if groups.is_empty() {
			return;
		}
		self.owed.start = groups.end;
		match nonexistent {
			// A group that arrived was produced after all, so it stays.
			true => drop(track.skip_received(groups)),
			false => track.drop_received(groups, Vec::new()),
		}
	}

	/// Take an End of Range, its IDs as the wire spells them. One reaching into a later group
	/// ends the current one and says what became of every group after it through its own. One
	/// within the current group leaves nothing to follow there, so a suffix never produced
	/// keeps the head and any other loses it.
	pub(in crate::ietf::subscriber) fn end_range(
		&mut self,
		track: &track::Producer,
		nonexistent: bool,
		group: u64,
		object: u64,
	) -> Result<(), Error> {
		let next = self
			.marked
			.or(self.head.as_ref().map(|(_, next, _)| *next))
			.or(self.skipped.map(|(_, next)| next))
			.unwrap_or(0);
		let (group, at) = resolve_range(self.version, self.prior_group, next, group, object)?;
		let current = self.prior_group == Some(group);
		if self.prior_group.is_some_and(|prior| group < prior)
			|| (current && (at < next || std::mem::take(&mut self.ended)))
		{
			tracing::warn!(group, "a fill's End of Range is out of order");
			return Err(Error::ProtocolViolation);
		}
		if !current {
			// A joining FETCH answers one group, whose tail is still to come.
			if !self.multiple {
				return Err(Error::Stream(crate::StreamError::NotSupported));
			}
			if let Some((_, _, producer)) = self.head.take() {
				finish_group(producer)?;
			}
			self.skipped = None;
			self.account(track, group.saturating_add(1), nonexistent);
		} else if !nonexistent && let Some((_, _, producer)) = self.head.take() {
			let _ = producer.abort(Error::Stream(crate::StreamError::NotFound));
		}
		self.ended = false;
		self.prior_group = Some(group);
		self.marked = Some(at.checked_add(1).ok_or(Error::ProtocolViolation)?);
		// Nothing carries over from the range, so the next object names its group.
		self.first = true;
		Ok(())
	}

	/// Take in one object's header, opening its group when it starts one, and say how its
	/// payload is read.
	pub(in crate::ietf::subscriber) fn take(
		&mut self,
		object: FetchedObject,
		track: &mut track::Producer,
	) -> Result<FillStep, Error> {
		if !object.datagram && !object.subgroup_ok {
			tracing::warn!("subgroup ID is not supported, dropping fill");
			return Err(Error::Stream(crate::StreamError::NotSupported));
		}

		// Object ID still keys off whether the wire Group ID field was present.
		let group = resolve_fetch_group(self.prior_group, object.group)?;
		if let (Some(prior), Some(group)) = (self.prior_group, group)
			&& group < prior
		{
			return Err(Error::ProtocolViolation);
		}
		if let Some(key) = group {
			self.prior_group = Some(key);
		}
		self.marked = None;

		// A datagram is never a stream track's, so a FETCH stream has no group to rebuild.
		if object.datagram {
			tracing::debug!(?group, "a datagram group is not fetchable");
			return Err(Error::Stream(crate::StreamError::NotFound));
		}

		let raw = bytes::Bytes::from(object.properties.unwrap_or_default());
		let decoded = super::object::read(&raw, self.version)?;
		let expected = self
			.head
			.as_ref()
			.filter(|(key, _, _)| group.is_none_or(|group| group == *key))
			.map(|(_, next, _)| *next)
			.or_else(|| {
				self.skipped
					.filter(|(key, _)| group.is_none_or(|group| group == *key))
					.map(|(_, next)| next)
			})
			.unwrap_or(0);
		let id = match (object.group.is_some(), object.object) {
			(true, Some(id)) => id,
			(false, Some(delta)) => expected
				.checked_sub(1)
				.and_then(|prior| prior.checked_add(delta))
				.and_then(|id| id.checked_add(ietf::FetchObject::object_delta_bias(self.version)))
				.ok_or(Error::ProtocolViolation)?,
			(false, None) => expected,
			_ => return Err(Error::ProtocolViolation),
		};
		if id < expected {
			return Err(Error::ProtocolViolation);
		}
		if !self.timing.is_some() && id > expected && decoded.gap.is_none_or(|gap| gap < id - expected) {
			return Err(Error::Stream(crate::StreamError::NotSupported));
		}
		let current = self
			.head
			.as_ref()
			.map(|(key, _, _)| *key)
			.or_else(|| self.skipped.map(|(key, _)| key));
		if current.is_some() && group.is_some_and(|group| Some(group) != current) && !self.multiple {
			return Err(Error::Stream(crate::StreamError::NotSupported));
		}
		if current.is_none() || group.is_some_and(|group| Some(group) != current) {
			if let Some((_, _, producer)) = self.head.take() {
				finish_group(producer)?;
			}
			self.skipped = None;
			let key = group.ok_or(Error::ProtocolViolation)?;
			self.account(track, key, false);
			self.owed.start = self.owed.start.max(key.saturating_add(1));
			if !open_fill_group(track, &mut self.head, key)? {
				// Widening a range can fill groups the copy already owns. Drain their
				// objects without replacing their producer or cutting the rest of the fill.
				if !self.multiple {
					return Err(Error::Duplicate);
				}
				self.skipped = Some((key, 0));
			}
		}
		if self.skipped.is_some() {
			return Ok(FillStep::Skip(SkipPayload::new(), id));
		}

		let (_, next, producer) = self.head.as_mut().expect("the head was created above");
		if *next == 0
			&& let Some(mut wire) = producer.wire()
		{
			wire.first_id = id;
			producer.set_wire(wire)?;
		}
		let timing = self.timing;
		let first = *next == 0;
		Ok(FillStep::Payload(
			FetchPayloadRecv::new(FetchPayload {
				decoded,
				timing,
				id,
				first,
			}),
			id,
		))
	}
}

impl Subscriber {
	/// Serve a whole fill with one FETCH, as [`ServeFill`] serves each run.
	#[cfg(test)]
	pub(in crate::ietf::subscriber) async fn run_group_fetch(
		self,
		broadcast: Path,
		name: String,
		fill: track::FillGroups,
		timescale: Option<Timescale>,
	) {
		let run = fill.start().group..fill.end();
		let timing = timescale;
		let mut fetch = FetchRun::new(
			self,
			broadcast,
			name,
			std::sync::Arc::new(fill),
			run,
			Later::Known(timing),
			None,
		);
		kio::wait(|waiter| fetch.poll(waiter)).await
	}
}

/// Serves a fill a run at a time, newest run first for a descending reader, until it is
/// answered or nobody waits on it. Each run is one FETCH, except that the source's live
/// group always goes alone: a run including the group its source is still writing would
/// hold the earlier groups until it finishes, or be cut short at the Largest Object by a
/// publisher following draft-22 section 9.11. So does a group a reader asked for alone,
/// which a publisher that refuses wider runs still serves, and each piece of a run that
/// declared skips part, since ours refuses a run it lost any group of.
///
/// `heading` is the subscription's own fill, when it may be bringing a joined group's
/// head. That group waits for it instead: a FETCH racing it can cache the group first,
/// and then the tail stream, which is what ends the group for live readers, is refused
/// as a duplicate. The cache answers the group once the head lands, and a fill that
/// settles without one leaves it to a FETCH. Only that group waits, and only while a
/// reader still wants it.
pub(super) struct ServeFill {
	pub(in crate::ietf::subscriber) this: Subscriber,
	/// Counts the fill from when it is queued, before its first poll.
	pub(in crate::ietf::subscriber) _working: crate::session::Working,
	pub(in crate::ietf::subscriber) broadcast: Path,
	pub(in crate::ietf::subscriber) name: String,
	pub(in crate::ietf::subscriber) fill: std::sync::Arc<track::FillGroups>,
	pub(in crate::ietf::subscriber) timing: Later<Option<Timescale>>,
	pub(in crate::ietf::subscriber) heading: Option<Heading>,
	/// Told what each FETCH_OK says of the track while the track is still being learned.
	pub(in crate::ietf::subscriber) fetched: Option<crate::util::Learning<ietf::TrackStatusOk>>,
	/// The run fetched last, which coming back means it went unanswered.
	pub(in crate::ietf::subscriber) last: Option<std::ops::Range<u64>>,
	pub(in crate::ietf::subscriber) step: ServeStep,
}
#[expect(
	clippy::large_enum_variant,
	reason = "state machine storage keeps its working state inline"
)]
pub(super) enum ServeStep {
	/// Picking the next run.
	Next,
	/// Waiting for the subscription's own fill to bring the head of a group in `run`.
	Head { run: std::ops::Range<u64>, head: Head },
	/// Fetching a run.
	Fetch(FetchRun),
}

impl ServeFill {
	pub(in crate::ietf) fn new(
		this: Subscriber,
		broadcast: Path,
		name: String,
		fill: track::FillGroups,
		timing: Later<Option<Timescale>>,
		heading: Option<Heading>,
		fetched: Option<crate::util::Learning<ietf::TrackStatusOk>>,
	) -> Self {
		Self {
			_working: this.session.work().start(),
			this,
			broadcast,
			name,
			fill: std::sync::Arc::new(fill),
			timing,
			heading,
			fetched,
			last: None,
			step: ServeStep::Next,
		}
	}
}

impl kio::Task for ServeFill {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			match &mut self.step {
				ServeStep::Next => {
					let fill = &self.fill;
					let state = &self.this.state;
					// The groups around a pending head go first, so it holds back only its own group.
					let pending = match self.heading.as_ref().and_then(|heading| heading.pending(state)) {
						Some(Head::Group(group)) => fill.next_run_except(group),
						_ => None,
					};
					let Some(run) = pending.or_else(|| fill.next_run()) else {
						return Poll::Ready(());
					};
					let mut run = match fill.live_group() {
						Some(live) => first_piece(run, live, fill.order()),
						None => run,
					};
					// A group a reader asked for alone goes alone too: a publisher may refuse a run
					// spanning groups whole, as ours do, which would fail a request it serves.
					if run.end - run.start > 1
						&& let Some(key) = fill.first_alone(run.clone())
					{
						run = first_piece(run, key, fill.order());
					}
					// So does each piece a skip parts: a publisher that lost any group refuses the rest with it.
					let skips = fill.skipped(run.clone());
					let mut pieces = skips.gaps(&run);
					if let Some(piece) = match fill.order() {
						track::Order::Ascending => pieces.next(),
						track::Order::Descending => pieces.last(),
					} {
						run = piece;
					}
					if let Some(heading) = &self.heading
						&& let Some(head) = heading.pending(state)
					{
						if let Head::Group(group) = head {
							run = first_piece(run, group, fill.order());
						}
						if head.overlaps(&run) {
							self.step = ServeStep::Head { run, head };
							continue;
						}
					}
					// Every fetch answers its run, so the same one coming back is a bug; ending the
					// fill names it dropped rather than fetching it forever.
					if self.last.as_ref() == Some(&run) {
						debug_assert!(false, "fill run {run:?} left unanswered");
						return Poll::Ready(());
					}
					self.last = Some(run.clone());
					self.step = ServeStep::Fetch(FetchRun::new(
						self.this.clone(),
						self.broadcast.clone(),
						self.name.clone(),
						fill.clone(),
						run,
						self.timing.clone(),
						self.fetched.clone(),
					));
				}
				ServeStep::Head { run, head } => {
					let heading = self.heading.as_ref().expect("only a heading fill waits on its head");
					let waited = ready!(match self.fill.poll_aborted(waiter) {
						Poll::Ready(err) => Poll::Ready(Err(err)),
						Poll::Pending if self.fill.poll_unwanted_groups(run.clone(), waiter).is_ready() => {
							Poll::Ready(Ok(()))
						}
						Poll::Pending => heading.poll_changed(&self.this.state, *head, waiter).map(Ok),
					});
					if let Err(err) = waited {
						self.fill.reject_groups(run.clone(), err);
					}
					self.step = ServeStep::Next;
				}
				ServeStep::Fetch(fetch) => {
					ready!(fetch.poll(waiter));
					if fetch.spared {
						self.last = None;
					}
					self.step = ServeStep::Next;
				}
			}
		}
	}
}

/// Why a FETCH_OK's end cannot be taken.
pub(super) enum AnswerEnd {
	/// The End Object cannot be made exclusive.
	Overflow,
	/// The end, made exclusive, lies outside what the FETCH asked for.
	Outside(ietf::Location),
}

/// Fetches a run of groups from the publisher to fill cache misses, with one standalone
/// (or draft-22 filtered) FETCH for this subscription's track. It asks from the frame the
/// reader wants in the first group through the end of the last, so a publisher that
/// evicted a prefix can still answer.
///
/// FETCH_OK settles what the answer covers before any group is accepted, so a refusal
/// reaches every waiting reader as the publisher's own error. The objects arrive on a
/// fetch stream, which [`RecvFill`] routes to [`RecvGroupFetch`].
pub(super) struct FetchRun {
	pub(in crate::ietf::subscriber) this: Subscriber,
	pub(in crate::ietf::subscriber) broadcast: Path,
	pub(in crate::ietf::subscriber) name: String,
	pub(in crate::ietf::subscriber) fill: std::sync::Arc<track::FillGroups>,
	pub(in crate::ietf::subscriber) run: std::ops::Range<u64>,
	pub(in crate::ietf::subscriber) timing: Later<Option<Timescale>>,
	/// Told what this run's FETCH_OK says of the track while the track is still being learned.
	pub(in crate::ietf::subscriber) fetched: Option<crate::util::Learning<ietf::TrackStatusOk>>,
	pub(in crate::ietf::subscriber) validity: crate::model::broadcast::RequestValidity,
	/// The run's last group.
	pub(in crate::ietf::subscriber) last: u64,
	/// The frame the reader wants in the run's first group.
	pub(in crate::ietf::subscriber) start: u64,
	pub(in crate::ietf::subscriber) draft20: bool,
	pub(in crate::ietf::subscriber) messages: super::request_stream::Messages,
	/// Where FETCH_OK hands the run to its fetch stream.
	pub(in crate::ietf::subscriber) slot: kio::Producer<GroupFetch>,
	pub(in crate::ietf::subscriber) step: FetchRunStep,
	/// A refusal of the run left a group a reader asked for alone owed, so the run may come
	/// back once that reader leaves, without being a run left unanswered.
	pub(in crate::ietf::subscriber) spared: bool,
}

/// The FETCH on its request stream, registered under its ID.
pub(super) struct FetchRequest {
	pub(in crate::ietf::subscriber) stream: Stream<Transport, Version>,
	/// Registered before the FETCH goes out, since its stream can overtake FETCH_OK.
	pub(in crate::ietf::subscriber) registered: GroupFetchEntry,
}

pub(super) enum FetchRunStep {
	/// Opening the request stream.
	Open(crate::transport::open::Open),
	/// Waiting for FETCH_OK, flushing the FETCH meanwhile.
	Answer(FetchRequest),
	/// Waiting for the timescale the objects are stamped in.
	Timescale(FetchRequest, ietf::FetchOk),
	/// Keeping the request open until its data stream finishes or every reader leaves.
	Receive {
		req: FetchRequest,
		covered: std::ops::Range<u64>,
		/// Whether the request stream may still carry a reset.
		listening: bool,
	},
	/// Finishing the request stream, still registered until it closes.
	Close {
		close: StreamClose,
		_registered: GroupFetchEntry,
	},
	/// Over: polled no more.
	Done,
}

impl FetchRun {
	pub(in crate::ietf) fn new(
		this: Subscriber,
		broadcast: Path,
		name: String,
		fill: std::sync::Arc<track::FillGroups>,
		run: std::ops::Range<u64>,
		timing: Later<Option<Timescale>>,
		fetched: Option<crate::util::Learning<ietf::TrackStatusOk>>,
	) -> Self {
		// On timed tracks with moq-timestamp Object IDs, `fill.frame_start` is a frame ordinal,
		// not a wire Object ID, so fetch from Object ID 0 and let the group position by ordinal.
		let start = match !matches!(timing.peek(), Some(Ok(None))) {
			true => 0,
			false => fill.frame_start(run.start),
		};
		Self {
			validity: this.validity.start(),
			last: run.end - 1,
			start,
			draft20: Filter::is_draft20(this.version),
			messages: super::request_stream::Messages::new(this.session.clone()),
			this,
			broadcast,
			name,
			fill,
			run,
			timing,
			fetched,
			slot: kio::Producer::new(GroupFetch::Pending),
			step: FetchRunStep::Open(Default::default()),
			spared: false,
		}
	}

	/// Refuse what the run still owes, and cancel the request.
	pub(in crate::ietf::subscriber) fn cancel(&self, req: FetchRequest, err: Error) -> FetchRunStep {
		self.fill.reject_groups(self.run.clone(), err);
		let FetchRequest { stream, registered } = req;
		drop(registered);
		Subscriber::cancel_group_fetch(stream);
		FetchRunStep::Done
	}

	/// The publisher refused the run as asked. That says nothing of a group a reader asked for
	/// alone, which a publisher refusing a wider run may still serve: it stays owed, and goes
	/// out alone next.
	pub(in crate::ietf::subscriber) fn refused(&mut self, req: FetchRequest, err: Error) -> FetchRunStep {
		self.spared = self.fill.reject_run(self.run.clone(), err);
		Self::close(req)
	}

	/// Refuse `groups`, then finish the request stream.
	pub(in crate::ietf::subscriber) fn refuse(
		&self,
		req: FetchRequest,
		groups: std::ops::Range<u64>,
		err: Error,
	) -> FetchRunStep {
		self.fill.reject_groups(groups, err);
		Self::close(req)
	}

	/// Finish the request stream.
	pub(in crate::ietf::subscriber) fn close(req: FetchRequest) -> FetchRunStep {
		FetchRunStep::Close {
			close: StreamClose::new(req.stream),
			_registered: req.registered,
		}
	}

	pub(in crate::ietf) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			self.step = match std::mem::replace(&mut self.step, FetchRunStep::Done) {
				FetchRunStep::Open(mut open) => match self.open(waiter, &mut open) {
					Poll::Ready(step) => step,
					Poll::Pending => {
						self.step = FetchRunStep::Open(open);
						return Poll::Pending;
					}
				},
				FetchRunStep::Answer(mut req) => match self.poll_answer(waiter, &mut req) {
					// An answer ending where it cannot fails at once: it needs no timing to judge,
					// and it describes no track.
					Poll::Ready(SetupResponse::Response(Ok(ok))) => match self.answer_end(&ok) {
						Err(bad) => self.bad_answer(req, bad),
						Ok(_) => {
							if let Some(fetched) = &self.fetched {
								fetched.resolve(Ok(ietf::TrackStatusOk {
									largest: ok.largest,
									properties: ok.properties.clone(),
								}));
							}
							FetchRunStep::Timescale(req, ok)
						}
					},
					Poll::Ready(SetupResponse::Cancelled(err)) => self.cancel(req, err),
					Poll::Ready(SetupResponse::Response(Err(err))) => {
						tracing::debug!(%err, groups = ?self.run, "group fetch refused");
						self.refused(req, err)
					}
					Poll::Pending => {
						self.step = FetchRunStep::Answer(req);
						return Poll::Pending;
					}
				},
				FetchRunStep::Timescale(req, ok) => match self.poll_timescale(waiter) {
					Poll::Ready(Ok(timescale)) => self.answered(req, ok, timescale),
					Poll::Ready(Err(err)) => self.cancel(req, err),
					Poll::Pending => {
						self.step = FetchRunStep::Timescale(req, ok);
						return Poll::Pending;
					}
				},
				FetchRunStep::Receive {
					mut req,
					covered,
					mut listening,
				} => match self.poll_receive(waiter, &mut req, &covered, &mut listening) {
					Poll::Ready(received) => self.received(req, covered, received),
					Poll::Pending => {
						self.step = FetchRunStep::Receive {
							req,
							covered,
							listening,
						};
						return Poll::Pending;
					}
				},
				FetchRunStep::Close { mut close, _registered } => match close.poll(waiter) {
					Poll::Ready(_) => FetchRunStep::Done,
					Poll::Pending => {
						self.step = FetchRunStep::Close { close, _registered };
						return Poll::Pending;
					}
				},
				FetchRunStep::Done => return Poll::Ready(()),
			};
		}
	}

	/// Open the request stream and write the FETCH, or refuse the run when it cannot go out.
	pub(in crate::ietf::subscriber) fn open(
		&mut self,
		waiter: &kio::Waiter,
		open: &mut crate::transport::open::Open,
	) -> Poll<FetchRunStep> {
		// The owning subscribe/linger loop enforces its admitted gate, including a
		// token-authorized announce outside the session scope. Its abort ends this job.
		// The fill is already owned by waiting readers; credit backpressures it until
		// their demand leaves instead of refusing accepted work.
		let opened = if let Err(err) = self.validity.check(waiter) {
			Err(err)
		} else if let Poll::Ready(err) = self.fill.poll_aborted(waiter) {
			Err(err)
		} else if self.fill.poll_unwanted_groups(self.run.clone(), waiter).is_ready() {
			Err(Error::Stream(crate::StreamError::Cancel))
		} else if let Poll::Ready(Err(err)) = self.timing.poll(waiter) {
			// A TRACK_STATUS sent alongside that failed fails the fetch.
			Err(err)
		} else {
			ready!(Stream::poll_open(&self.this.session, open, self.this.version, waiter))
		};
		let mut stream = match opened {
			Ok(stream) => stream.with_stats(self.this.origin.stats()),
			Err(err) => {
				self.fill.reject_groups(self.run.clone(), err);
				return Poll::Ready(FetchRunStep::Done);
			}
		};
		let fetch_id = self.this.control.next_request_id();
		let registered = GroupFetchEntry::new(&self.this.state, fetch_id, self.slot.clone());

		let namespace = self.broadcast.clone();
		let track = self.name.as_str().into();
		let from = ietf::Location {
			group: self.run.start,
			object: self.start,
		};
		let fetch_type = match self.draft20 {
			// No End Object includes the whole End Group.
			true => FetchType::Filtered {
				namespace,
				track,
				filter: Filter::Absolute {
					start: from,
					end: Some(ietf::EndLocation {
						group: self.last,
						object: None,
					}),
				},
			},
			// An End Object of 0 is the whole End Group.
			false => FetchType::Standalone {
				namespace,
				track,
				start: from,
				end: ietf::Location {
					group: self.last,
					object: 0,
				},
			},
		};
		// Flushed while waiting for the answer, so the terminals below still end a
		// request the peer's send window holds back.
		let written = stream.writer.buffer_message(
			ietf::Fetch::ID,
			&ietf::Fetch {
				authorization_token: self.this.credential().0,
				request_id: fetch_id,
				subscriber_priority: super::priority::to_wire(self.fill.priority()),
				group_order: GroupOrder::Ascending,
				fetch_type,
				range_filters: false,
				fill_timeout: false,
				// The copy learns the track from SUBSCRIBE_OK or TRACK_STATUS_OK, so a
				// FETCH_OK repeating it is waste, except that only its TIMESCALE opts the
				// answer into the timestamps a timed copy needs. A FETCH sent alongside
				// TRACK_STATUS cannot know yet, so it asks.
				properties_wanted: match self.timing.peek() {
					Some(Ok(timing)) => timing.is_some(),
					_ => true,
				},
			},
		);
		let req = FetchRequest { stream, registered };
		Poll::Ready(match written {
			Ok(()) => FetchRunStep::Answer(req),
			Err(err) => {
				tracing::debug!(%err, groups = ?self.run, "group fetch refused");
				self.refuse(req, self.run.clone(), err)
			}
		})
	}

	/// FETCH_OK or the refusal, or the local terminal that ended the wait for it.
	pub(in crate::ietf) fn poll_answer(
		&mut self,
		waiter: &kio::Waiter,
		req: &mut FetchRequest,
	) -> Poll<SetupResponse<ietf::FetchOk>> {
		let stream = &mut req.stream;
		let response = match stream.writer.poll_flush(waiter) {
			Poll::Ready(Ok(())) => self
				.this
				.poll_read_fetch_response(&mut stream.reader, &mut self.messages, waiter),
			Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
			Poll::Pending => Poll::Pending,
		};
		Poll::Ready(if let Poll::Ready(Err(err)) = response {
			SetupResponse::Response(Err(err))
		} else if let Err(err) = self.validity.check(waiter) {
			SetupResponse::Cancelled(err)
		} else if let Poll::Ready(err) = self.fill.poll_aborted(waiter) {
			SetupResponse::Cancelled(err)
		} else if let Poll::Ready(Err(err)) = self.timing.poll(waiter) {
			SetupResponse::Cancelled(err)
		} else if let Poll::Ready(res) = response {
			SetupResponse::Response(res)
		} else if self.fill.poll_unwanted_groups(self.run.clone(), waiter).is_ready() {
			SetupResponse::Cancelled(Error::Stream(crate::StreamError::Cancel))
		} else {
			return Poll::Pending;
		})
	}

	/// The timescale the objects are stamped in, or why the fetch ends without it.
	pub(in crate::ietf) fn poll_timescale(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Timescale>, Error>> {
		// The objects are stamped in the track's timescale, which the TRACK_STATUS sent
		// alongside may still owe: they wait unread in their stream until it lands, or a
		// refused one learns it from this or another FETCH_OK, and its failure fails the fetch.
		Poll::Ready(if let Err(err) = self.validity.check(waiter) {
			Err(err)
		} else if let Poll::Ready(err) = self.fill.poll_aborted(waiter) {
			Err(err)
		} else if let Poll::Ready(res) = self.timing.poll(waiter) {
			res
		} else if self.fill.poll_unwanted_groups(self.run.clone(), waiter).is_ready() {
			Err(Error::Stream(crate::StreamError::Cancel))
		} else {
			return Poll::Pending;
		})
	}

	/// Ready once the run is done with: its fetch stream finished, every reader left, or
	/// the request reset. Says why the request reset, if it did, and whether the run was
	/// abandoned.
	pub(in crate::ietf) fn poll_receive(
		&mut self,
		waiter: &kio::Waiter,
		req: &mut FetchRequest,
		covered: &std::ops::Range<u64>,
		listening: &mut bool,
	) -> Poll<Received> {
		let slot = &self.slot;
		// A publisher that fails after FETCH_OK resets the request instead and owes no
		// fetch stream, so the groups it left waiting are refused. A FIN is not that:
		// the fetch stream can trail it.
		if *listening {
			match self.messages.poll_end(&mut req.stream.reader, waiter) {
				Poll::Ready(Err(err)) => {
					return Poll::Ready(Received {
						reset: Some(err),
						abandoned: false,
					});
				}
				Poll::Ready(Ok(())) => *listening = false,
				Poll::Pending => {}
			}
		}
		if let Poll::Ready(err) = self.fill.poll_aborted(waiter) {
			// Completed history stays cached. Only this FETCH's unfinished group is
			// ours to abort; closing a track never cascades into cached siblings.
			let state = slot.read();
			if let GroupFetch::Receiving(Some(group)) = &*state {
				group.abort_open(err.clone());
			}
			return Poll::Ready(Received {
				reset: Some(err),
				abandoned: !matches!(*state, GroupFetch::Done),
			});
		}

		let unwanted = self.fill.poll_unwanted_groups(covered.clone(), waiter).is_ready();
		let mut abandoned = false;
		let _ = ready!(slot.poll(waiter, |state| match &**state {
			GroupFetch::Done => Poll::Ready(()),
			GroupFetch::Receiving(Some(group))
				if unwanted
					&& group.poll_unwanted(waiter).is_ready()
					&& group.abort_unwanted(Error::Stream(crate::StreamError::Cancel)) =>
			{
				abandoned = true;
				Poll::Ready(())
			}
			GroupFetch::Ready(_) | GroupFetch::Receiving(None) if unwanted => {
				abandoned = true;
				Poll::Ready(())
			}
			_ => Poll::Pending,
		}));
		Poll::Ready(Received { reset: None, abandoned })
	}

	/// End the request once the run is done with.
	pub(in crate::ietf::subscriber) fn received(
		&self,
		req: FetchRequest,
		covered: std::ops::Range<u64>,
		received: Received,
	) -> FetchRunStep {
		let Received { reset, abandoned } = received;
		if abandoned {
			if let Ok(mut state) = self.slot.write()
				&& !matches!(*state, GroupFetch::Done)
			{
				*state = GroupFetch::Cancelled;
			}
			// A closed track answers what the run still owes with its abort, so the fill
			// is not asked for the same run again; groups nobody reads are owed nothing.
			if let Some(err) = reset {
				self.fill.reject_groups(covered, err);
			}
			let FetchRequest { stream, registered } = req;
			drop(registered);
			Subscriber::cancel_group_fetch(stream);
			return FetchRunStep::Done;
		}
		// A run already being written is the fetch stream's to settle; one still waiting
		// for its stream is lost.
		if let Some(err) = reset
			&& let Ok(mut state) = self.slot.write()
			&& matches!(*state, GroupFetch::Ready(_))
		{
			*state = GroupFetch::Done;
			self.fill.reject_groups(covered, err);
		}
		Self::close(req)
	}

	/// Where FETCH_OK says the answer ends, and whether that is the end this FETCH asked for
	/// rather than one the peer named.
	pub(in crate::ietf::subscriber) fn answer_end(
		&self,
		ok: &ietf::FetchOk,
	) -> Result<(ietf::Location, bool), AnswerEnd> {
		// Draft-23 has no End Location: the answer ends at its LARGEST_OBJECT, inclusive like
		// draft-22's End Location, or without one at the end this FETCH asked for, the whole
		// of its last group (section 3.2).
		let requested = ietf::FetchOk::id(self.this.version) != ietf::FetchOk::ID && ok.largest.is_none();
		// Draft-22's End Location is inclusive; older drafts spell a bounded object one past it.
		let mut end = ok.end_location;
		if self.draft20 && !requested {
			end.object = end.object.checked_add(1).ok_or(AnswerEnd::Overflow)?;
		}
		// Draft-22's answer ends at or after its start and never past the requested end, which
		// a publisher following section 9.11 cuts at the Largest Object.
		if self.draft20
			&& !requested
			&& (end.group < self.run.start
				|| end.group > self.last
				|| (end.group == self.run.start && end.object <= self.start))
		{
			return Err(AnswerEnd::Outside(end));
		}
		Ok((end, requested))
	}

	/// End a request whose FETCH_OK ends where it cannot: the run's groups fail with a
	/// protocol violation, and an end outside the request closes the session.
	pub(in crate::ietf::subscriber) fn bad_answer(&self, req: FetchRequest, bad: AnswerEnd) -> FetchRunStep {
		let run = self.run.clone();
		match bad {
			AnswerEnd::Overflow => self.refuse(req, run, Error::ProtocolViolation),
			AnswerEnd::Outside(end) => {
				let err = Error::ProtocolViolation;
				tracing::warn!(groups = ?run, ?end, "FETCH_OK's End Location is outside the requested range");
				self.this.session.clone().close(
					super::error::to_session_code(&SessionError::from(&err)),
					err.to_string().as_ref(),
				);
				self.fill.reject_groups(run, err);
				FetchRunStep::Done
			}
		}
	}

	/// Settle what FETCH_OK covers and hand the run to its fetch stream, or end the request
	/// when the answer covers nothing it can take.
	pub(in crate::ietf::subscriber) fn answered(
		&self,
		req: FetchRequest,
		ok: ietf::FetchOk,
		timing: Option<Timescale>,
	) -> FetchRunStep {
		let (run, last, start) = (self.run.clone(), self.last, self.start);
		// Validated as it arrived, before accepting a group or letting End of Track mark where
		// the track ends.
		let (end, requested) = match self.answer_end(&ok) {
			Ok(end) => end,
			Err(bad) => return self.bad_answer(req, bad),
		};

		// Before draft-20, Object 0 covers the whole named group (draft-18 section 10.13), which
		// may fall short of the last one asked for. Legacy answers one group past the last still
		// pass the exclusive comparison below.
		let whole = requested || (!self.draft20 && end.object == 0 && (run.start..=last).contains(&end.group));

		// The publisher knows where the track ends, which a range FETCH downstream needs.
		if ok.end_of_track {
			let Some(final_key) = end.group.checked_add(u64::from(whole || end.object > 0)) else {
				return self.refuse(req, run, Error::ProtocolViolation);
			};
			self.fill.finish_track_at(final_key);
		}

		// Before draft-22, an empty answer opens no fetch stream at all.
		if !whole && (end.group, end.object) <= (run.start, start) {
			return self.refuse(req, run, Error::Stream(crate::StreamError::NotFound));
		}

		// The groups the answer covers: whole up to the End Location's group, and that one up
		// to its exclusive object bound. An end past the last group asked for covers it whole.
		let (covered, bound) = match end.object {
			_ if requested || end.group > last => (last, None),
			_ if whole => (end.group, None),
			object => (end.group, Some(object)),
		};
		// A publisher may stop at the Largest Object, so the groups past it are not answered.
		// They are refused for now rather than named dropped: they may still be written.
		if covered < last {
			self.fill
				.reject_groups(covered + 1..run.end, Error::Stream(crate::StreamError::NotFound));
		}

		if let Ok(mut state) = self.slot.write() {
			*state = GroupFetch::Ready(RangeFetch {
				fill: self.fill.clone(),
				timing,
				first: run.start,
				last: covered,
				start,
				end: bound,
				require_group_end: ok.largest.is_some_and(|largest| largest.group == covered),
			});
		}

		// Keep the request open until its data stream finishes or every reader leaves.
		FetchRunStep::Receive {
			req,
			covered: run.start..covered + 1,
			listening: true,
		}
	}
}

/// How a [`FetchRun`]'s run was done with.
pub(super) struct Received {
	/// Why the request reset, if it did.
	pub(in crate::ietf::subscriber) reset: Option<Error>,
	/// Nobody reads the run any more, so the request is cancelled.
	pub(in crate::ietf::subscriber) abandoned: bool,
}

/// A stream finishing: its writer waits for the peer to acknowledge the FIN, as
/// [`Writer::close`] does, while its reader is held until then.
pub(super) struct StreamClose {
	pub(in crate::ietf::subscriber) _reader: Reader<crate::transport::boxed::RecvStream, Version>,
	pub(in crate::ietf::subscriber) closing:
		Option<Result<crate::coding::Closing<crate::transport::boxed::SendStream, Version>, Error>>,
}

impl StreamClose {
	pub(in crate::ietf) fn new(stream: Stream<Transport, Version>) -> Self {
		let Stream { writer, reader } = stream;
		Self {
			_reader: reader,
			closing: Some(writer.closing()),
		}
	}

	/// Ready with how the close went.
	pub(in crate::ietf) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let res = match self.closing.as_mut().expect("polled after completion") {
			Ok(closing) => ready!(closing.poll(waiter)),
			Err(_) => self.closing.take().expect("checked above").map(drop),
		};
		self.closing = None;
		Poll::Ready(res)
	}
}

impl Subscriber {
	/// Cancel a FETCH using the negotiated draft's existing cancellation signal.
	pub(in crate::ietf::subscriber) fn cancel_group_fetch(stream: Stream<Transport, Version>) {
		let Stream { mut reader, writer } = stream;
		reader.abort(&Error::Stream(crate::StreamError::Cancel));
		writer.abort(&Error::Stream(crate::StreamError::Cancel))
	}

	/// The answer to a FETCH: FETCH_OK, or the publisher's refusal as an error.
	pub(in crate::ietf) fn poll_read_fetch_response(
		&self,
		reader: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		messages: &mut super::request_stream::Messages,
		waiter: &kio::Waiter,
	) -> Poll<Result<ietf::FetchOk, Error>> {
		let super::request_stream::Framed(type_id, body) = ready!(messages.poll_message(reader, waiter))?;
		let mut data = body.decoder(self.version);

		Poll::Ready(match type_id {
			// FETCH_OK through draft-22, REQUEST_OK from draft-23 on; each refuses the other's.
			id if id == ietf::FetchOk::id(self.version) => Ok(ietf::FetchOk::decode_msg(&mut data, self.version)?),
			ietf::RequestError::ID => {
				let msg = ietf::RequestError::decode_msg(&mut data, self.version)?;
				Err(request::from_code(msg.error_code, request::Kind::Fetch, self.version))
			}
			_ => Err(Error::UnexpectedMessage),
		})
	}

	/// Write a FETCH's objects into the groups of the run it answers.
	#[cfg(test)]
	pub(in crate::ietf::subscriber) async fn recv_group_fetch(
		&mut self,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		slot: kio::Producer<GroupFetch>,
	) -> Result<(), Error> {
		let mut recv = RecvGroupFetch::new(self.version, slot);
		kio::wait(|waiter| recv.poll(waiter, stream)).await
	}
}

/// Writes a FETCH's objects into the groups of the run it answers.
pub(in crate::ietf) struct RecvGroupFetch {
	pub(in crate::ietf::subscriber) slot: kio::Producer<GroupFetch>,
	pub(in crate::ietf::subscriber) version: Version,
	state: RecvGroupFetchState,
}

#[kio::machine(self.state: RecvGroupFetchState)]
impl RecvGroupFetch {
	pub(in crate::ietf) fn new(version: Version, slot: kio::Producer<GroupFetch>) -> Self {
		Self {
			slot,
			version,
			state: RecvGroupFetchState::Start,
		}
	}

	pub(in crate::ietf) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
	) -> Poll<Result<(), Error>> {
		// FETCH_OK can trail its own fetch stream. Taking the run in the same step is what
		// refuses a second stream for one request.
		let taken = wait!(Take => match self.slot.poll(waiter, |state| match &**state {
			GroupFetch::Pending => Poll::Pending,
			_ => Poll::Ready(()),
		}) {
			Poll::Ready(Ok(mut state)) => Poll::Ready(match std::mem::replace(&mut *state, GroupFetch::Receiving(None)) {
				GroupFetch::Ready(fetch) => Ok(fetch),
				GroupFetch::Cancelled => {
					*state = GroupFetch::Cancelled;
					Err(Error::Stream(crate::StreamError::Cancel))
				}
				other => {
					*state = other;
					Err(Error::Stream(crate::StreamError::NotSupported))
				}
			}),
			Poll::Ready(Err(_)) => Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel))),
			Poll::Pending => {
				// The FETCH_OK may need the credit of whatever this stream leaves unread.
				stream.park();
				Poll::Pending
			}
		});
		let mut writer: RangeWriter = RangeWriter::new(taken?, self.slot.clone());
		let objects: GroupFetchObjects = GroupFetchObjects::new(self.version);

		let res: Result<(), Error> = wait!(Receive => match objects.poll(waiter, stream, writer) {
			Poll::Ready(res) => Poll::Ready(res),
			// The request gave up on the run, or the group being written was aborted under
			// it, as by eviction while the stream stalls: the rest of the run is refused
			// rather than left waiting on a stream that may never resume.
			Poll::Pending => {
				let mut aborted = Error::Stream(crate::StreamError::Cancel);
				self.slot
					.poll(waiter, |state| match &**state {
						GroupFetch::Cancelled => Poll::Ready(()),
						GroupFetch::Receiving(Some(group)) => group.poll_aborted(waiter).map(|err| aborted = err),
						_ => Poll::Pending,
					})
					.map(|_| Err(aborted))
			}
		});

		// Completion and abandonment share the slot lock, so a complete group is never
		// aborted between finishing it and publishing Done to the request handler.
		let mut state = self.slot.write().ok();
		let res = writer.settle(res, stream.evicted());
		if let Some(state) = state.as_mut() {
			**state = GroupFetch::Done;
		}
		// The writer's own handle on the slot goes only once the lock does.
		drop(state);
		drop(writer);
		Poll::Ready(res)
	}
}

/// Decodes a FETCH's objects into the groups of its run, preserving marked gaps and their
/// properties, never past FETCH_OK's End Location. A group's objects end where the next
/// group's begin, since a FETCH carries every object of its range in order.
pub(super) struct GroupFetchObjects {
	pub(in crate::ietf::subscriber) version: Version,
	/// The next Object ID expected in the current group.
	pub(in crate::ietf::subscriber) next: u64,
	pub(in crate::ietf::subscriber) prior_group: Option<u64>,
	pub(in crate::ietf::subscriber) first: bool,
	/// GROUP_FIN or draft-23's End of Group or End of Track forbids further objects
	/// in this group, even when another copy won the cache race.
	pub(in crate::ietf::subscriber) ended: bool,
	/// The object whose payload is being read: its group, its Object ID, and where it goes.
	pub(in crate::ietf::subscriber) payload: Option<(u64, u64, FetchPayloadRead)>,
	/// Charged an entry at a time, so a stream of ready entries still yields.
	pub(in crate::ietf::subscriber) budget: kio::coop::Budget,
}

/// Where a fetch object's payload goes.
#[expect(
	clippy::large_enum_variant,
	reason = "state machine storage keeps its working state inline"
)]
pub(super) enum FetchPayloadRead {
	Write(FetchPayloadRecv),
	/// Cached already, or a datagram: read past it.
	Skip(SkipPayload),
	/// A duplicate group's marker still proves the wire group ended.
	CachedFin,
}

impl GroupFetchObjects {
	pub(in crate::ietf) fn new(version: Version) -> Self {
		Self {
			version,
			next: 0,
			prior_group: None,
			first: true,
			ended: false,
			payload: None,
			budget: kio::coop::Budget::new(32),
		}
	}

	/// Take an End of Range, its IDs as the wire spells them: the Locations from the prior
	/// entry through it are missing.
	pub(in crate::ietf::subscriber) fn end_range(
		&mut self,
		writer: &mut RangeWriter,
		nonexistent: bool,
		group: u64,
		object: u64,
	) -> Result<(), Error> {
		let (group, at) = resolve_range(self.version, self.prior_group, self.next, group, object)?;
		if std::mem::take(&mut self.ended) && writer.key() == Some(group) {
			tracing::warn!("an End of Range continues a group past its End of Group");
			return Err(Error::ProtocolViolation);
		}
		writer.end_range(group, at, nonexistent)?;
		self.prior_group = Some(group);
		self.next = at.checked_add(1).ok_or(Error::ProtocolViolation)?;
		// Nothing of the range's last Location carries over, so the next object names its
		// group, which is a later one: the range's own group took its last entry.
		self.first = true;
		Ok(())
	}

	pub(in crate::ietf) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		writer: &mut RangeWriter,
	) -> Poll<Result<(), Error>> {
		let timing = writer.fetch.timing;
		loop {
			if let Some((key, id, payload)) = &mut self.payload {
				match payload {
					FetchPayloadRead::Write(recv) => {
						let producer = writer.producer().expect("the object's group is being written");
						ready!(recv.poll(waiter, stream, producer))?;
					}
					FetchPayloadRead::Skip(skip) => ready!(skip.poll(waiter, stream))?,
					FetchPayloadRead::CachedFin => {
						if ready!(stream.poll_varint(waiter))? != 0 {
							return Poll::Ready(Err(Error::MalformedTrack));
						}
					}
				}
				let (key, id) = (*key, *id);
				self.payload = None;
				self.next = id.checked_add(1).ok_or(Error::ProtocolViolation)?;
				if writer.bound(key).is_some_and(|end| self.next > end) {
					tracing::warn!(key, "a group fetch continued past FETCH_OK's End Location");
					return Poll::Ready(Err(Error::ProtocolViolation));
				}
			}

			ready!(self.budget.poll_yield(waiter));
			let object = match ready!(poll_fetch_object(stream, self.first, waiter))? {
				None => break,
				Some(Fetched::End { track }) => {
					// The publisher knows where the track ends, which a range FETCH downstream
					// needs. Draft-23 says so here rather than in FETCH_OK.
					if track && let Some(key) = self.prior_group {
						let final_key = key.checked_add(1).ok_or(Error::ProtocolViolation)?;
						writer.fetch.fill.finish_track_at(final_key);
					}
					// The group is whole now, so a stream that stalls or resets after this keeps it.
					writer.finish()?;
					self.ended = true;
					continue;
				}
				Some(Fetched::Range {
					nonexistent,
					group,
					object,
				}) => {
					self.end_range(writer, nonexistent, group, object)?;
					continue;
				}
				Some(Fetched::Object(object)) => object,
			};
			self.first = false;
			// Past an End of Group the prior Object ID is 2^64-1, so only an object that names
			// another group can follow (draft-23 section 11.4.2.2).
			if std::mem::take(&mut self.ended) && object.group.is_none() {
				tracing::warn!("a fetch object continues a group past its End of Group");
				return Poll::Ready(Err(Error::ProtocolViolation));
			}
			if !object.subgroup_ok && !object.datagram {
				tracing::warn!("subgroup ID is not supported, dropping group fetch");
				return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
			}

			let group = resolve_fetch_group(self.prior_group, object.group)?;
			if let Some(group) = group {
				self.prior_group = Some(group);
			}
			// The first object always names its group, so a later one leaving it out stays in it.
			let key = group.or(writer.key()).ok_or(Error::ProtocolViolation)?;
			if writer.key() != Some(key) {
				self.next = writer.open(key, object.datagram)?;
			} else if object.datagram {
				// A datagram group has one object, so it never shares one with a stream.
				return Poll::Ready(Err(Error::ProtocolViolation));
			}

			let next = self.next;
			let id = match (object.group.is_some(), object.object) {
				(true, Some(id)) => id,
				(false, Some(delta)) => next
					.checked_sub(1)
					.and_then(|prior| prior.checked_add(delta))
					.and_then(|id| id.checked_add(ietf::FetchObject::object_delta_bias(self.version)))
					.ok_or(Error::ProtocolViolation)?,
				(false, None) => next,
				_ => return Poll::Ready(Err(Error::ProtocolViolation)),
			};
			if id < next {
				return Poll::Ready(Err(Error::ProtocolViolation));
			}
			let raw = bytes::Bytes::from(object.properties.unwrap_or_default());
			let decoded = super::object::read(&raw, self.version)?;
			if !timing.is_some() && id > next && decoded.gap.is_none_or(|gap| gap < id - next) {
				return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
			}
			if decoded.group_fin && writer.skip_frames > 0 {
				return Poll::Ready(Err(Error::Stream(crate::StreamError::NotFound)));
			}
			// The payload must validate before the next header or EOF can be read.
			self.ended = decoded.group_fin;
			let payload = if writer.skip_frames > 0 {
				writer.skip_frames -= 1;
				FetchPayloadRead::Skip(SkipPayload::new())
			} else {
				writer.retain(id)?;
				match writer.producer() {
					Some(_) => FetchPayloadRead::Write(FetchPayloadRecv::new(FetchPayload {
						decoded,
						timing,
						id,
						first: next == 0,
					})),
					None if decoded.group_fin => {
						if timing.is_none() || object.datagram || decoded.inflated.unwrap_or(0) != 0 {
							return Poll::Ready(Err(Error::MalformedTrack));
						}
						object_time(timing, key, id, decoded.tie.unwrap_or(0))?;
						FetchPayloadRead::CachedFin
					}
					None => FetchPayloadRead::Skip(SkipPayload::new()),
				}
			};
			self.payload = Some((key, id, payload));
		}

		// Largest Object may be in an open group. End of Group closes it immediately,
		// while GROUP_FIN waits for this stream boundary.
		if writer.fetch.require_group_end && writer.key() == Some(writer.fetch.last) && !self.ended {
			return Poll::Ready(Err(Error::Stream(crate::StreamError::NotFound)));
		}

		// End Location is the range covered, not the last object sent, on every draft
		// (draft-18 section 10.13, draft-22 section 9.11): objects missing before it do not
		// exist, as timestamp Object IDs skip ticks.
		Poll::Ready(Ok(()))
	}
}

/// Reads past one fetch object's payload, for a group this fetch does not write.
pub(super) struct SkipPayload {
	/// The payload bytes left to read, once its length arrived.
	pub(in crate::ietf::subscriber) left: Option<u64>,
	pub(in crate::ietf::subscriber) budget: kio::coop::Budget,
	/// This pass's budget is spent, so a read still waiting does not spend another.
	pub(in crate::ietf::subscriber) passing: bool,
}

impl SkipPayload {
	pub(in crate::ietf) fn new() -> Self {
		Self {
			left: None,
			budget: kio::coop::Budget::new(32),
			passing: false,
		}
	}

	/// A payload whose length was already read.
	pub(in crate::ietf::subscriber) fn sized(size: u64) -> Self {
		Self {
			left: Some(size),
			..Self::new()
		}
	}

	pub(in crate::ietf) fn poll<R: crate::transport::poll::RecvStream + crate::coding::Pause>(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Reader<R, Version>,
	) -> Poll<Result<(), Error>> {
		let mut left = match self.left {
			Some(left) => left,
			None => *self.left.insert(ready!(stream.poll_varint(waiter))?),
		};
		while left > 0 {
			if !self.passing {
				ready!(self.budget.poll_yield(waiter));
				self.passing = true;
			}
			let max = usize::try_from(left).unwrap_or(usize::MAX);
			let chunk = ready!(stream.poll_read_chunk(waiter, max))?.ok_or(Error::ProtocolViolation)?;
			self.passing = false;
			left -= chunk.len() as u64;
			self.left = Some(left);
		}
		Poll::Ready(Ok(()))
	}
}

pub(super) struct FetchPayload {
	pub(in crate::ietf::subscriber) decoded: super::object::Decoded,
	pub(in crate::ietf::subscriber) timing: Option<Timescale>,
	pub(in crate::ietf::subscriber) id: u64,
	/// Whether this is the group's first object, which a draft-23 group starts at.
	pub(in crate::ietf::subscriber) first: bool,
}

/// Read one fetch object's length and payload into a group, after its header.
pub(super) struct FetchPayloadRecv {
	pub(in crate::ietf::subscriber) payload: Option<FetchPayload>,
	state: FetchPayloadState,
}

#[kio::machine(self.state: FetchPayloadState)]
impl FetchPayloadRecv {
	pub(in crate::ietf) fn new(payload: FetchPayload) -> Self {
		Self {
			payload: Some(payload),
			state: FetchPayloadState::Start,
		}
	}

	pub(in crate::ietf) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Reader<crate::transport::boxed::RecvStream, Version>,
		producer: &mut crate::recv::Group,
	) -> Poll<Result<(), Error>> {
		let payload: FetchPayload = self.payload.take().expect("a machine starts once");
		producer.mark_gap(payload.id, payload.decoded.gap)?;
		let size = wait!(Size => stream.poll_varint(waiter))?;
		let FetchPayload {
			decoded,
			timing,
			id,
			first,
		} = payload;
		let timestamp = object_time(timing, producer.key, id, decoded.tie.unwrap_or(0))?;
		if decoded.group_fin {
			if size != 0 || timing.is_none() || decoded.inflated != producer.compressed().then_some(0) {
				return Poll::Ready(Err(Error::MalformedTrack));
			}
			return Poll::Ready(producer.handle().set_group_fin(
				timestamp.value(),
				crate::model::object::Fields {
					id,
					properties: decoded.properties,
				},
			));
		}
		// A timed group starts at its first object's time, so that object sits at the Group ID.
		if timing.is_some() && first && timestamp.value() != producer.key {
			return Poll::Ready(Err(Error::Stream(crate::StreamError::TimestampMismatch)));
		}
		let plain = id == producer.frame_count() as u64 && decoded.properties.is_empty();
		let fields = (!plain).then(|| {
			std::sync::Arc::new(crate::model::object::Fields {
				id,
				properties: decoded.properties,
			})
		});
		let header: frame::Header = frame::Header {
			info: frame::Info { size, timestamp },
			fields,
			inflated: super::object::inflated(decoded.inflated, producer.compressed())?,
		};
		wait!(Admit => stream.poll_admit(waiter, producer, header))?;
		let mut frame: crate::frame::Producer = producer.create_object(header)?;
		let read: Result<(), Error> = wait!(Read => stream.poll_read_frame(waiter, frame));
		if let Err(err) = read {
			// The peer's reset unless the transport evicted the stream here.
			match stream.evicted() {
				true => frame.evict(),
				false => frame.abort_received(err.clone()),
			}
			return Poll::Ready(Err(err));
		}
		producer.restore(frame.finish()?);
		Poll::Ready(Ok(()))
	}
}

/// One Object header on a fetch stream, after version-specific decoding.
pub(super) struct FetchedObject {
	pub(in crate::ietf::subscriber) group: Option<u64>,
	pub(in crate::ietf::subscriber) object: Option<u64>,
	/// A fetch may carry an Object published as a datagram. A datagram group is
	/// never cached, so it is never filled from a fetch.
	pub(in crate::ietf::subscriber) datagram: bool,
	pub(in crate::ietf::subscriber) subgroup_ok: bool,
	pub(in crate::ietf::subscriber) properties: Option<Vec<u8>>,
}

/// One entry on a fetch stream, as its readers act on it.
pub(super) enum Fetched {
	Object(FetchedObject),
	/// An End of Range: every Location after the prior entry, through this one, is missing,
	/// proven never produced when `nonexistent`. The IDs are as the wire spells them, which
	/// from draft-23 is against the prior entry.
	Range {
		nonexistent: bool,
		group: u64,
		object: u64,
	},
	/// Draft-23's End of Group, or with `track` its End of Track: the prior Object is the
	/// last in its Group, or in the Track.
	End {
		track: bool,
	},
}

/// The next fetch object header, or `None` at stream end.
///
/// The `first` object on a stream has no prior to inherit from, so a field it leaves to
/// the prior object is a protocol violation, and so is an End of Group with no object
/// before it.
pub(in crate::ietf::subscriber) fn poll_fetch_object<R: crate::transport::poll::RecvStream>(
	stream: &mut Reader<R, Version>,
	first: bool,
	waiter: &kio::Waiter,
) -> Poll<Result<Option<Fetched>, Error>> {
	Poll::Ready(Ok(
		match ready!(stream.poll_decode_maybe::<ietf::FetchObject>(waiter))? {
			None => None,
			Some(ietf::FetchObject::EndOfRange { reason, group, object }) => Some(Fetched::Range {
				nonexistent: reason == ietf::FetchObject::END_OF_NON_EXISTENT_RANGE,
				group,
				object,
			}),
			Some(ietf::FetchObject::EndOfGroup { track }) => {
				if first {
					tracing::warn!("a fetch stream starts with an End of Group");
					return Poll::Ready(Err(Error::ProtocolViolation));
				}
				Some(Fetched::End { track })
			}
			Some(ietf::FetchObject::Object {
				subgroup,
				group,
				object,
				priority,
				properties,
			}) => {
				let inherits = group.is_none()
					|| object.is_none()
					|| priority.is_none()
					|| matches!(subgroup, ietf::FetchSubgroup::Prior | ietf::FetchSubgroup::PriorPlusOne);
				if first && inherits {
					tracing::warn!("the first fetch object refers to a prior object");
					return Poll::Ready(Err(Error::ProtocolViolation));
				}
				Some(Fetched::Object(FetchedObject {
					group,
					object,
					datagram: subgroup == ietf::FetchSubgroup::Datagram,
					subgroup_ok: matches!(
						subgroup,
						ietf::FetchSubgroup::Zero | ietf::FetchSubgroup::Prior | ietf::FetchSubgroup::Explicit(0)
					),
					properties,
				}))
			}
		},
	))
}

/// Absolute Group ID from a fetch object's Group ID field.
///
/// The first object is always absolute; later ones send a Group ID Delta, resolved here
/// in the ascending order this FETCH requested.
pub(super) fn resolve_fetch_group(prior: Option<u64>, wire: Option<u64>) -> Result<Option<u64>, Error> {
	let Some(wire) = wire else {
		return Ok(None);
	};
	let Some(prior) = prior else {
		return Ok(Some(wire));
	};
	let step = wire
		.checked_add(1)
		.ok_or(Error::Stream(crate::StreamError::NotSupported))?;
	let group = prior
		.checked_add(step)
		.ok_or(Error::Stream(crate::StreamError::NotSupported))?;
	Ok(Some(group))
}

/// The absolute Location of an End of Range. Draft-23 spells it against the prior entry
/// (section 11.4.2.1), in group `prior` with Object ID `next` to follow; earlier drafts
/// spell it whole, as does the first entry of any stream.
pub(super) fn resolve_range(
	version: Version,
	prior: Option<u64>,
	next: u64,
	group: u64,
	object: u64,
) -> Result<(u64, u64), Error> {
	match prior.filter(|_| ietf::FetchObject::has_group_end(version)) {
		Some(prior) => {
			let key = prior.checked_add(group).ok_or(Error::ProtocolViolation)?;
			let at = match group {
				0 => next.checked_add(object).ok_or(Error::ProtocolViolation)?,
				_ => object,
			};
			Ok((key, at))
		}
		None => Ok((group, object)),
	}
}

/// Open the fill's group at `key` as the head, or return false when the copy already holds it.
pub(super) fn open_fill_group(
	track: &mut track::Producer,
	head: &mut Option<(u64, u64, crate::recv::Group)>,
	key: u64,
) -> Result<bool, Error> {
	let Some(producer) = track.claim_unopened(group::Info { start: key })? else {
		return Ok(false);
	};
	producer.set_wire(group::Wire {
		sparse: false,
		first_object: true,
		first_id: 0,
		extensions: true,
		has_end: true,
		hole: None,
		last: None,
	})?;
	*head = Some((key, 0, crate::recv::Group::new(producer)));
	Ok(true)
}

/// Ready once a finished subscription's data streams are accounted for: Stream Count of
/// their headers, and no fill outstanding. A tail parked on its head holds nothing open
/// itself, so the fill does until the head is claimed.
pub(in crate::ietf::subscriber) fn poll_settled(
	settle: &mut Settle,
	waiter: &kio::Waiter,
	fill: &kio::Producer<Fill>,
	count: u64,
) -> Poll<()> {
	// Read before the tail: Done is terminal, so the answer cannot go stale.
	let filled = !fill.read().outstanding();
	settle.poll(waiter, |tail, _| filled && count > 0 && tail.streams() >= count)
}

/// Ready once a data stream's subscription is gone: its copy aborted, or we stopped reading it
/// and left the copy to a rejoin.
pub(in crate::ietf::subscriber) fn poll_gone(
	track: &track::Producer,
	fill: &kio::Producer<Fill>,
	waiter: &kio::Waiter,
) -> Poll<Error> {
	if let Poll::Ready(err) = track.poll_aborted(waiter) {
		return Poll::Ready(err);
	}
	fill.poll(waiter, |fill| match **fill {
		Fill::Cancelled => Poll::Ready(()),
		_ => Poll::Pending,
	})
	.map(|_| Error::Stream(crate::StreamError::Cancel))
}

/// Ready once a join's head is in the copy, or none is coming.
pub(in crate::ietf::subscriber) fn poll_headed(fill: &kio::Producer<Fill>, waiter: &kio::Waiter) -> Poll<()> {
	let headed = fill.poll(waiter, |fill| match **fill {
		Fill::Requested | Fill::Serving(_) | Fill::Active => Poll::Pending,
		Fill::Ready { .. } | Fill::Done | Fill::Cancelled | Fill::Failed { .. } | Fill::Ended => Poll::Ready(()),
	});
	match headed {
		Poll::Pending => Poll::Pending,
		Poll::Ready(_) => Poll::Ready(()),
	}
}

/// A subscription's own fill, which may still be bringing the head of the group it joined.
/// It is looked up on each read, since a widening replaces the fill with its own.
pub(super) struct Heading {
	pub(in crate::ietf::subscriber) request_id: RequestId,
}

/// The group a subscription's fill may still bring a head for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Head {
	/// A widening's fill awaits the answer that names its group, so it could be any.
	Unnamed,
	/// The group the subscription joined, whose head is on its way.
	Group(u64),
}

impl Head {
	pub(in crate::ietf::subscriber) fn overlaps(self, run: &std::ops::Range<u64>) -> bool {
		match self {
			Head::Unnamed => true,
			Head::Group(group) => run.contains(&group),
		}
	}
}

impl Heading {
	/// The group whose head the fill may still bring, or `None` once the head landed or
	/// none is coming.
	pub(in crate::ietf::subscriber) fn pending(&self, state: &Lock<crate::util::SendCell<State>>) -> Option<Head> {
		self.read(state, None)
	}

	/// Ready once [`Self::pending`] no longer answers `head`.
	pub(in crate::ietf) fn poll_changed(
		&self,
		state: &Lock<crate::util::SendCell<State>>,
		head: Head,
		waiter: &kio::Waiter,
	) -> Poll<()> {
		match self.read(state, Some(waiter)) == Some(head) {
			true => Poll::Pending,
			false => Poll::Ready(()),
		}
	}

	/// [`Self::pending`], registering `waiter` on the fill read before reading it, so a change
	/// after the read still wakes it. The group only changes with the fill's state, and a
	/// widening cancels the fill it replaces, which wakes a waiter on that one.
	pub(in crate::ietf::subscriber) fn read(
		&self,
		state: &Lock<crate::util::SendCell<State>>,
		waiter: Option<&kio::Waiter>,
	) -> Option<Head> {
		// The state lock first, as SUBSCRIBE_OK takes it to name the group and serve the fill.
		// Holding it across the read keeps a widening from swapping the fill in between.
		let state = state.lock();
		let held = state.subscribes.get(&self.request_id)?;
		if let Some(waiter) = waiter {
			let _ = held.fill.poll_ref(waiter, |_| Poll::<()>::Pending);
		}
		match *held.fill.read() {
			Fill::Requested => Some(Head::Unnamed),
			Fill::Serving(_) | Fill::Active => held.fill_largest.map(Head::Group),
			Fill::Ready { .. } | Fill::Done | Fill::Cancelled | Fill::Failed { .. } | Fill::Ended => None,
		}
	}
}

/// The first piece of `run` in `order` once `group` is split off into a run of its own.
pub(super) fn first_piece(run: std::ops::Range<u64>, group: u64, order: track::Order) -> std::ops::Range<u64> {
	if !run.contains(&group) {
		return run;
	}
	let mut pieces = [run.start..group, group..group + 1, group + 1..run.end]
		.into_iter()
		.filter(|piece| !piece.is_empty());
	let piece = match order {
		track::Order::Ascending => pieces.next(),
		track::Order::Descending => pieces.next_back(),
	};
	piece.expect("the run holds the group")
}

/// A received object's timestamp: `Group ID + Object ID - tie` in the track's `ID_TIMESCALE`
/// (per draft-lcurley-moq-timestamp), else unscaled `Group ID`.
pub(super) fn object_time(
	timing: Option<Timescale>,
	key: u64,
	object_id: u64,
	tie: u64,
) -> Result<crate::Timestamp, Error> {
	match timing {
		Some(timescale) => {
			let dts = key
				.checked_add(object_id)
				.and_then(|sum| sum.checked_sub(tie))
				.ok_or(Error::MalformedTrack)?;
			crate::Timestamp::new(dts, timescale).map_err(|_| Error::Stream(crate::StreamError::NotSupported))
		}
		None => Ok(crate::Timestamp::unscaled(key)),
	}
}

/// A positive terminal Object ID places the track end after this group. If the
/// ordinal is unknown or only GROUP_FIN arrived, frame zero would exclude the group.
pub(super) fn timed_track_end(group: u64, frame: Option<u64>) -> Result<track::Position, Error> {
	match frame {
		Some(frame) if frame > 0 => Ok(track::Position::new(group, frame)),
		_ => Ok(track::Position::group(
			group.checked_add(1).ok_or(Error::ProtocolViolation)?,
		)),
	}
}

/// Only commit a declared end after the final object and the stream boundary were validated.
pub(super) fn finish_group(group: crate::recv::Group) -> Result<(), Error> {
	match group.handle().group_fin() {
		Some(end) => group.finish_at(end),
		None => group.finish(),
	}
}

impl GroupIngest {
	/// A timed group starts at its frame 0's time, so the Group ID is where its first
	/// object sits: one this stream carries, by FIRST_OBJECT or at Object ID 0, must sit there.
	pub(in crate::ietf::subscriber) fn check_first(
		&self,
		group: &crate::recv::Group,
		id: u64,
		timestamp: crate::Timestamp,
	) -> Result<(), Error> {
		let first = group.frame_count() == 0 && (self.first_object || id == 0);
		match self.timing.is_some() && first && timestamp.value() != group.start {
			true => Err(Error::Stream(crate::StreamError::TimestampMismatch)),
			false => Ok(()),
		}
	}

	/// Skip the `gap` keys just below the group at `key`, as an object's Prior Group ID Gap
	/// says none of them will ever exist. Best effort: a publisher that sends none leaves
	/// the keys to arrive or be given up. Once per group, since every object naming it must
	/// agree.
	pub(in crate::ietf::subscriber) fn skip_prior(&mut self, key: u64, gap: Option<u64>) -> Result<(), Error> {
		let Some(gap) = gap.filter(|gap| *gap > 0) else {
			return Ok(());
		};
		let start = key.checked_sub(gap).ok_or(Error::MalformedTrack)?;
		let Some(track) = self.track.take() else {
			return Ok(());
		};
		// A group that arrived was produced after all: it keeps the group, and the session
		// goes on, as for a lite SUBSCRIBE_SKIP.
		if let Some(cached) = track.skip_received(start..key).iter().next() {
			tracing::warn!(
				track = %track.name(),
				group = key,
				gap,
				cached = cached.start,
				"protocol error: a Prior Group ID Gap covers a group that arrived; keeping the group"
			);
		}
		Ok(())
	}

	pub(in crate::ietf::subscriber) fn header(
		&mut self,
		group: &group::Producer,
		info: frame::Info,
	) -> Result<frame::Header, Error> {
		let id = self.prior_object.expect("payload follows object ID");
		// A status object refused for its properties must not have skipped keys already.
		let gap = self.group_gap.take();
		self.skip_prior(group.start, gap)?;
		group.mark_gap(self.prior_object.expect("properties follow Object ID"), self.gap)?;
		let plain = id == group.frame_count() as u64 && self.properties.is_empty();
		let fields = (!plain).then(|| {
			std::sync::Arc::new(crate::model::object::Fields {
				id,
				properties: std::mem::take(&mut self.properties),
			})
		});
		Ok(frame::Header {
			info,
			fields,
			inflated: super::object::inflated(self.inflated, group.compressed())?,
		})
	}

	/// `Ready(Ok(_))` once the stream ends, whether on an object boundary or after an
	/// explicit end-of-group or end-of-track status; a byte past that status is refused as
	/// `MalformedTrack`. The caller finishes or aborts the group; an object cut short
	/// mid-payload was already aborted here with the reason.
	pub(crate) fn poll<R: crate::transport::poll::RecvStream + crate::coding::Pause>(
		&mut self,
		reader: &mut Reader<R, Version>,
		group: &mut crate::recv::Group,
		waiter: &kio::Waiter,
	) -> Poll<Result<Ended, Error>> {
		// An empty object is a few bytes, so a peer keeping them ready must not hold the
		// session's other tasks.
		let mut budget = kio::coop::Budget::new(32);
		loop {
			match &mut self.phase {
				IngestPhase::Delta => {
					ready!(budget.poll_yield(waiter));
					let Some(id_delta) = ready!(reader.poll_varint_maybe(waiter))? else {
						return Poll::Ready(Ok(Ended::Group));
					};
					let id = next_object_id(self.prior_object, id_delta)?;
					let bad_first = match self.timing.is_some() {
						true => self.expected_first.is_some_and(|expected| id < expected),
						false => self.expected_first.is_some_and(|expected| expected != id),
					};
					if self.prior_object.is_none() && bad_first {
						return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
					}
					self.prior_object = Some(id);
					self.properties = Default::default();
					self.raw = bytes::Bytes::new();
					self.gap = None;
					self.group_gap = None;
					self.tie = None;
					self.group_fin = false;
					self.inflated = None;
					self.phase = match self.has_extensions {
						true => IngestPhase::ExtSize,
						false => IngestPhase::Size,
					};
				}
				IngestPhase::ExtSize => {
					let ObjectExtensionsLength(size) = ready!(reader.poll_decode(waiter))?;
					self.phase = IngestPhase::ExtBytes { size };
				}
				IngestPhase::ExtBytes { size } => {
					let ext = ready!(reader.poll_read_exact(waiter, *size))?;
					let decoded = super::object::read(&ext, self.version)?;
					self.group_gap = decoded.group_gap;
					self.tie = decoded.tie;
					self.group_fin = decoded.group_fin;
					self.properties = decoded.properties;
					self.raw = ext;
					self.gap = decoded.gap;
					self.inflated = decoded.inflated;
					self.phase = IngestPhase::Size;
				}
				IngestPhase::Size => {
					let size = ready!(reader.poll_varint(waiter))?;
					if size == 0 {
						self.phase = IngestPhase::Status;
						continue;
					}
					if self.group_fin {
						return Poll::Ready(Err(Error::MalformedTrack));
					}
					let id = self.prior_object.expect("payload follows object ID");
					if id < self.repeated {
						self.phase = IngestPhase::Skip(SkipPayload::sized(size));
						continue;
					}
					let timestamp = object_time(self.timing, group.start, id, self.tie.unwrap_or(0))?;
					self.check_first(group, id, timestamp)?;
					let header = self.header(group, frame::Info { size, timestamp })?;
					self.phase = IngestPhase::Admit { header };
				}
				IngestPhase::Admit { header } => {
					ready!(reader.poll_admit(waiter, group, header))?;
					let IngestPhase::Admit { header } = std::mem::replace(&mut self.phase, IngestPhase::Delta) else {
						unreachable!()
					};
					// `create_object` is the allocation chokepoint: it rejects an oversized
					// `size` and allocates up front only within the origin's budget, so no
					// pre-check is needed.
					let empty = header.info.size == 0;
					let frame = group.create_object(header)?;
					match empty {
						// An empty object has no payload to read, only properties to admit.
						true => group.restore(frame.finish()?),
						false => self.phase = IngestPhase::Payload { frame },
					}
				}
				IngestPhase::Status => {
					let status = ready!(reader.poll_varint(waiter))?;
					if status == 0 {
						let id = self.prior_object.expect("status follows object ID");
						let timestamp = object_time(self.timing, group.start, id, self.tie.unwrap_or(0))?;
						if self.group_fin {
							if self.timing.is_none() || self.inflated != group.compressed().then_some(0) {
								return Poll::Ready(Err(Error::MalformedTrack));
							}
							self.skip_prior(group.start, self.group_gap)?;
							group.mark_gap(id, self.gap)?;
							group.handle().set_group_fin(
								timestamp.value(),
								crate::model::object::Fields {
									id,
									properties: std::mem::take(&mut self.properties),
								},
							)?;
							self.phase = IngestPhase::Delta;
							continue;
						}
						if id < self.repeated {
							self.phase = IngestPhase::Delta;
							continue;
						}
						self.check_first(group, id, timestamp)?;
						let header = self.header(group, frame::Info { size: 0, timestamp })?;
						self.phase = IngestPhase::Admit { header };
						continue;
					}
					self.properties = super::object::unframed(&self.raw, self.version)?;
					super::object::check_status(&self.properties)?;
					if status == END_OF_GROUP {
						group.mark_gap(self.prior_object.expect("properties follow Object ID"), self.gap)?;
						group.set_end_object(crate::model::object::Fields {
							id: self.prior_object.expect("status follows object ID"),
							properties: std::mem::take(&mut self.properties),
						})?;
						// Allowed even when the header marks the group's end: that bit only
						// lets a FIN imply it, and imquic sends both.
						self.phase = IngestPhase::Finished(Ended::Group);
					} else if status == END_OF_TRACK {
						// Defined on every implemented draft, whether or not the header marks
						// the group's end.
						self.phase = IngestPhase::Finished(Ended::Track {
							object: self.prior_object.expect("status follows object ID"),
							properties: !self.properties.is_empty(),
						});
					} else {
						return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
					}
				}
				IngestPhase::Skip(skip) => {
					ready!(skip.poll(waiter, reader))?;
					self.phase = IngestPhase::Delta;
				}
				IngestPhase::Payload { frame } => {
					let failed = ready!(reader.poll_read_frame(waiter, frame)).err();

					let IngestPhase::Payload { frame } = std::mem::replace(&mut self.phase, IngestPhase::Delta) else {
						unreachable!()
					};
					match failed {
						None => group.restore(frame.finish()?),
						Some(err) => {
							// Fail the group with the reason, not the Drop fallback's
							// generic `Dropped`; the peer's reset unless the transport
							// evicted the stream here.
							match reader.evicted() {
								true => frame.evict(),
								false => frame.abort_received(err.clone()),
							}
							return Poll::Ready(Err(err));
						}
					}
				}
				IngestPhase::Finished(ended) => {
					// An object past the group's final one makes the track malformed.
					if ready!(reader.poll_has_more(waiter))? {
						return Poll::Ready(Err(Error::MalformedTrack));
					}
					let ended = std::mem::replace(ended, Ended::Group);
					return Poll::Ready(Ok(ended));
				}
			}
		}
	}
}
