use super::*;

/// Answer a FETCH: a standalone or filtered range of the named track, or a joining FETCH's
/// groups up to where its subscription starts.
///
/// Its highest group is read before replying: FETCH_OK names where the response ends, which
/// a range running past the track only learns by reading it, and a refusal can still replace
/// it until then.
#[expect(
	clippy::large_enum_variant,
	reason = "a state machine's enum is its storage: one transient instance per stream, so the big variant is the working state, not padding held in bulk; an allow, since the size gap varies by target"
)]
pub(super) enum FetchServe {
	/// Answering on the request stream.
	Open(FetchOpen),
	/// FETCH_OK is the last thing this stream has to say, and [`Writer`] resets on drop:
	/// without the finish the answer is discarded before the peer ever reads it, exactly as
	/// it would be for a refusal.
	Close {
		_track: track::Consumer,
		answered: Answered,
	},
	/// Refused, once the peer has the refusal.
	Reject(super::super::request_stream::Reject),
	Done,
}

/// A FETCH being answered on its request stream.
pub(super) struct FetchOpen {
	pub(in crate::ietf::publisher) publisher: Publisher,
	pub(in crate::ietf::publisher) stream: Stream<Transport, Version>,
	pub(in crate::ietf::publisher) request_id: RequestId,
	pub(in crate::ietf::publisher) priority: i8,
	pub(in crate::ietf::publisher) properties_wanted: bool,
	/// Whether the requester asked for groups newest first, which a range is not served in.
	pub(in crate::ietf::publisher) descending: bool,
	/// Whether the requester finished its side, kept across every phase that watches it for a
	/// cancel.
	pub(in crate::ietf::publisher) finished: bool,
	pub(in crate::ietf::publisher) messages: super::request_stream::Messages,
	pub(in crate::ietf::publisher) state: FetchState,
}

/// How a [`FetchOpen`] leaves its request stream.
pub(super) enum FetchEnd {
	/// Deliver the buffered refusal.
	Reject,
	/// Nothing more to say on it.
	Done,
	/// Reset it with the error: no REQUEST_ERROR can follow FETCH_OK.
	Abort(Error),
	/// Finish it, the response written from the track it read.
	Answered(track::Consumer),
}

#[cfg_attr(
	not(target_arch = "wasm32"),
	expect(
		clippy::large_enum_variant,
		reason = "a state machine's enum is its storage: one transient instance per stream, so the big variant is the working state, not padding held in bulk; an allow, since the size gap varies by target"
	)
)]
pub(super) enum FetchState {
	Start {
		msg: ietf::Fetch<'static>,
		admission: FetchGate,
	},
	/// Verifying a standalone FETCH's own token.
	Admit {
		admit: Admit,
		gate: origin::Admission,
		request: FetchRequest,
	},
	/// Resolving a standalone FETCH's broadcast under its gate.
	Resolve {
		resolve: Resolve,
		gate: origin::Admission,
		request: FetchRequest,
	},
	/// Waiting on the subscription a joining FETCH names.
	Join {
		joining: Joining,
		fetch_type: FetchType<'static>,
		auth: crate::auth::Link,
		id: RequestId,
	},
	/// Waiting on the peer's SETUP, which says whether it reads compressed objects.
	Setup {
		admitted: Admitted,
		track: track::Consumer,
		range: FetchRange,
		largest_filter: Option<Filter>,
		joined: bool,
	},
	/// Reading the group before FETCH_OK promises it, while a refusal is still possible.
	Prepare {
		admitted: Admitted,
		prepare: FetchPreparing,
		compression: bool,
		joined: bool,
	},
	/// FETCH_OK, raced against the grant: a standalone FETCH whose grant narrows while it
	/// waits on stream credit stops there instead of sending what it no longer may.
	Answer {
		admitted: Admitted,
		/// The track the answer reads, held until the request ends.
		track: track::Consumer,
		/// Taken once buffered.
		ok: Option<ietf::FetchOk>,
		/// Where the response starts, which ranks its stream.
		start: Location,
		write: FetchRangeWrite,
	},
	/// The response on its own stream. Cancellation releases the buffered answer even while
	/// its stream is flow controlled, and a joining one no longer ends with its subscription.
	Respond {
		admitted: Admitted,
		track: track::Consumer,
		respond: FetchRespond,
	},
	/// The refusal is buffered.
	Reject,
	/// Between two steps.
	Done,
}

impl FetchServe {
	pub(in crate::ietf::publisher) fn new(
		publisher: Publisher,
		stream: Stream<Transport, Version>,
		msg: ietf::Fetch<'static>,
		admission: FetchGate,
	) -> Self {
		let messages = super::request_stream::Messages::new(publisher.session.clone());
		Self::Open(FetchOpen {
			request_id: msg.request_id,
			priority: super::priority::from_wire(msg.subscriber_priority),
			properties_wanted: msg.properties_wanted,
			descending: msg.group_order == ietf::GroupOrder::Descending,
			publisher,
			stream,
			finished: false,
			messages,
			state: FetchState::Start { msg, admission },
		})
	}

	pub(in crate::ietf::publisher) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			*self = match std::mem::replace(self, FetchServe::Done) {
				FetchServe::Open(mut open) => match open.poll(waiter) {
					Poll::Ready(Ok(FetchEnd::Reject)) => {
						FetchServe::Reject(super::request_stream::Reject::buffered(open.stream, Ok(())))
					}
					Poll::Ready(Ok(FetchEnd::Done)) => return Poll::Ready(Ok(())),
					Poll::Ready(Ok(FetchEnd::Abort(err))) => {
						open.stream.writer.abort(&err);
						return Poll::Ready(Err(err));
					}
					Poll::Ready(Ok(FetchEnd::Answered(track))) => match Answered::new(open.stream) {
						Some(answered) => FetchServe::Close {
							_track: track,
							answered,
						},
						None => return Poll::Ready(Ok(())),
					},
					Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					Poll::Pending => {
						*self = FetchServe::Open(open);
						return Poll::Pending;
					}
				},
				FetchServe::Reject(mut reject) => {
					let res = reject.poll(waiter);
					if res.is_pending() {
						*self = FetchServe::Reject(reject);
					}
					return res;
				}
				FetchServe::Close { _track, mut answered } => {
					// The peer dropping the stream first is a normal end.
					if answered.closing.poll(waiter).is_pending() {
						*self = FetchServe::Close { _track, answered };
						return Poll::Pending;
					}
					return Poll::Ready(Ok(()));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				FetchServe::Done => panic!("polled after it finished"),
			};
		}
	}
}

impl FetchOpen {
	/// Refuse the request with `error`, delivered on the following polls.
	pub(in crate::ietf::publisher) fn refuse(&mut self, error: ietf::RequestError<'_>) -> Result<(), Error> {
		self.stream.writer.buffer_message(ietf::RequestError::ID, &error)?;
		self.state = FetchState::Reject;
		Ok(())
	}

	/// Refuse the FETCH with `err`. See [`super::request_stream::Deliver`] for why the close is
	/// not optional.
	pub(in crate::ietf::publisher) fn reject(&mut self, err: &Error, reason: &str) -> Result<(), Error> {
		let kind = request::Kind::Fetch;
		super::request_stream::buffer_error(&mut self.stream.writer, kind, err, reason, self.publisher.version)?;
		self.state = FetchState::Reject;
		Ok(())
	}

	/// Everything up to the first wait: refusals the request alone decides, then admission.
	pub(in crate::ietf::publisher) fn start(
		&mut self,
		msg: ietf::Fetch<'static>,
		admission: FetchGate,
	) -> Result<(), Error> {
		let version = self.publisher.version;
		let namespace = match &msg.fetch_type {
			FetchType::Standalone { namespace, .. } | FetchType::Filtered { namespace, .. } => Some(namespace),
			_ => None,
		};
		if let Some(error) = namespace.and_then(|namespace| super::namespace::refusal(namespace, version)) {
			return self.refuse(error);
		}

		// Serving a Range Filter unfiltered would deliver objects the subscriber excluded.
		if msg.range_filters {
			return self.refuse(ietf::RequestError {
				error_code: request::INVALID_FILTER,
				reason_phrase: "Range Filters exceed MAX_FILTER_RANGES=0".into(),
				retry_interval: 0,
			});
		}

		// FILL_TIMEOUT is accepted and ignored: a one-group read ends with the group.

		// Draft-22's LOCATION_FILTER is answered as the standalone range it spells. Every other
		// filter ends at the Largest Object, which resolves once the track does.
		let mut largest_filter = None;
		let fetch_type = match msg.fetch_type {
			FetchType::Filtered {
				namespace,
				track,
				filter: Filter::Absolute { start, end: Some(end) },
			} => {
				// The filter's End Object is inclusive, where a standalone one is the last
				// object plus one. Without one, both include the whole End Group.
				let Some(object) = end.object.map_or(Some(0), |object| object.checked_add(1)) else {
					return self.reject(&Error::InvalidRange, "End Object overflows");
				};
				FetchType::Standalone {
					namespace,
					track,
					start,
					end: Location {
						group: end.group,
						object,
					},
				}
			}
			FetchType::Filtered {
				namespace,
				track,
				filter,
			} => {
				largest_filter = Some(filter);
				// Placeholders until the filter resolves against the Largest Object.
				let whole = Location { group: 0, object: 0 };
				FetchType::Standalone {
					namespace,
					track,
					start: whole,
					end: whole,
				}
			}
			other => other,
		};

		// Every FETCH is held to the grant while its groups load and its response is written.
		// A standalone one is also checked here, before it reaches the origin; a joining one
		// was checked when its subscription was.
		self.state = match fetch_type {
			FetchType::Standalone {
				namespace,
				track,
				start,
				end,
			} => {
				let FetchGate::Standalone(gate) = admission else {
					return Err(Error::Stream(StreamError::Unauthorized));
				};
				// A FIN does not cancel a FETCH (see `poll`).
				let admit = Admit::new(&self.publisher, &gate, msg.authorization_token, false);
				FetchState::Admit {
					admit,
					gate,
					request: FetchRequest {
						namespace,
						track,
						start,
						end,
						largest_filter,
					},
				}
			}
			FetchType::RelativeJoining {
				subscriber_request_id, ..
			}
			| FetchType::AbsoluteJoining {
				subscriber_request_id, ..
			} => {
				let FetchGate::Joining { id, auth } = admission else {
					return Err(Error::Stream(StreamError::Unauthorized));
				};
				debug_assert_eq!(id, subscriber_request_id);
				FetchState::Join {
					joining: Joining::new(&self.publisher.runtime),
					fetch_type,
					auth,
					id: subscriber_request_id,
				}
			}
			// Rewritten as standalone above.
			FetchType::Filtered { .. } => {
				return self.reject(&Error::Stream(StreamError::NotSupported), "not supported");
			}
		};
		Ok(())
	}

	/// A standalone FETCH its token admitted: checked against the grant and its range, then
	/// resolved like a SUBSCRIBE, since the peer must have seen the announcement to name it.
	pub(in crate::ietf::publisher) fn admitted(
		&mut self,
		gate: origin::Admission,
		request: FetchRequest,
	) -> Result<(), Error> {
		if !gate.auth.allows() {
			return self.reject(&Error::Stream(StreamError::Unauthorized), "not granted");
		}
		let FetchRequest {
			start,
			end,
			largest_filter,
			..
		} = request;

		// End Object 0 includes the entire End Group, even at the largest Group ID.
		if largest_filter.is_none()
			&& (start.group > end.group || (start.group == end.group && end.object != 0 && start.object >= end.object))
		{
			return self.reject(&Error::InvalidRange, "empty range");
		}

		let resolve = Resolve::new(
			self.publisher.session.clone(),
			request.namespace.clone(),
			false, // A FIN does not cancel a FETCH (see `poll`).
		);
		self.state = FetchState::Resolve { resolve, gate, request };
		Ok(())
	}

	/// Judge the group found for the FETCH, then promise it in FETCH_OK or refuse it. Its
	/// objects stream after FETCH_OK, so a failure from here on resets the response.
	pub(in crate::ietf::publisher) fn answer(
		&mut self,
		admitted: Admitted,
		track: track::Consumer,
		prepared: PreparedFetch,
		compression: bool,
		joined: bool,
	) -> Result<(), Error> {
		let version = self.publisher.version;
		let PreparedFetch {
			range,
			requested,
			info,
			last: group,
			feed,
			below,
			settled,
		} = prepared;
		let key = range.end.group;
		if self.descending && range.start.group != key {
			return self.reject(&Error::Stream(StreamError::NotSupported), "descending range");
		}
		let (skip, until) = (range.skip(key), range.until(key));
		let properties = match track_properties(&info, self.properties_wanted, version, compression) {
			Ok(properties) => properties,
			Err(err) => return self.reject(&err, &err.to_string()),
		};
		let draft20 = Filter::is_draft20(version);
		// One past the last object the answer carries, with the bound from settlement.
		let (end, until, stop) = match settled {
			FetchSettle::Finished(end) => (Some(end), until, until.map_or(end, |until| until.min(end))),
			FetchSettle::Bounded(until) | FetchSettle::Capped(until) => (None, Some(until), until),
		};
		let stop = stop.max(skip);
		// Only a finished track's final object ends it, never a live track's Largest Object.
		let complete = end.is_some_and(|end| until.is_none_or(|until| until >= end));
		let end_of_track = !joined && complete && track.final_key() == key.checked_add(1);

		let end_location = if joined {
			// The subscription starts at the saved Largest Object, so the prefix of that
			// group has to be here in full or the two leave a gap. A Largest Object that is the
			// group's End of Group status sits one past the last object a FETCH carries, and
			// that status proves nothing follows it.
			let ends_at_status = end == Some(stop)
				&& group.end_object().is_some_and(|status| status.id == stop)
				&& stop.checked_add(1) == Some(range.end.object);
			if stop != range.end.object && !ends_at_status {
				return self.reject(&Error::Stream(StreamError::NotFound), "joining prefix unavailable");
			}
			range.end
		} else if draft20 {
			// Draft-22's End Location is inclusive. An empty answer still covers its start.
			let object = match until {
				// The track's last object as this draft writes it, without a status object.
				Some(until) if end_of_track => (until - 1).min(stop.saturating_sub(1)),
				Some(until) => until - 1,
				None => stop.saturating_sub(1).max(skip),
			};
			Location { group: key, object }
		} else if end_of_track && range.end.object > 0 {
			// A bounded response cannot promise objects past the track's end.
			Location {
				group: key,
				object: stop,
			}
		} else if end_of_track {
			range.end
		} else {
			// Draft-18 section 10.13: the end asked for, unless it is past published data. Keys
			// never produced short of it are covered too, rather than left unanswered.
			requested
		};

		// Draft-23 (section 3.2) names the Largest Object when the requested range reaches it,
		// and the answer then ends there. A one-group range reaches it only in the group that
		// holds it, read past it.
		let largest = match settled {
			_ if ietf::FetchOk::id(version) == ietf::FetchOk::ID => None,
			FetchSettle::Capped(edge) => Some(Location {
				group: key,
				object: edge - 1,
			}),
			_ => fetch_largest(&track, joined)
				.filter(|largest| largest.group == key && until.is_none_or(|until| largest.object < until)),
		};

		// Capped only where the range ends inside the group: a finished group read to its end
		// has nothing missing.
		let priority = super::priority::to_wire(info.priority);
		// Draft-23 has no End Of Track in the answer: the fetch stream says where the Track
		// or the Group ends, after the last object (section 3.2.2).
		let tail = (ietf::FetchObject::has_group_end(version) && complete)
			.then_some(ietf::FetchObject::EndOfGroup { track: end_of_track });
		let slice = GroupSlice {
			skip,
			until: until.filter(|until| end.is_none_or(|end| *until < end)),
		};
		let last = match FetchGroupWrite::new(group, key, slice, version, priority) {
			Ok(write) => write.ending(tail),
			Err(err) => return self.reject(&err, &err.to_string()),
		};
		// Only draft-18 and draft-23 answer through the requested end. Keep the inclusive
		// draft-20/22 answer at the actual group until released readers accept WHOLE_GROUP.
		let mut served = range;
		// In descending order the skipped higher keys would have to precede the group.
		if !joined
			&& !self.descending
			&& !end_of_track
			&& largest.is_none()
			&& key < requested.group
			&& (!draft20 || ietf::FetchObject::has_group_end(version))
		{
			served.end = requested;
		}
		let write = FetchRangeWrite::new(&track, served, below, Some(last), Some(feed), version, priority);

		// FETCH_OK through draft-22, never REQUEST_OK: section 5.2 allows exactly one FETCH_OK
		// or REQUEST_ERROR in answer to a FETCH, and REQUEST_OK's own definition lists the
		// other requests it answers without naming this one. Draft-23 reserves FETCH_OK's type
		// and answers with REQUEST_OK (section 9.3), which `FetchOk` encodes as.
		self.state = FetchState::Answer {
			admitted,
			track,
			ok: Some(ietf::FetchOk {
				end_of_track,
				end_location,
				largest,
				properties,
			}),
			start: range.start,
			write,
		};
		Ok(())
	}

	pub(in crate::ietf::publisher) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<FetchEnd, Error>> {
		// A FIN only ends the requester's input: a FETCH is cancelled by a reset or STOP_SENDING
		// (draft-18 section 5.2), and a relay proxying one may FIN as soon as it is out.
		let fin_cancels = false;
		loop {
			let stream = &mut self.stream;
			match &mut self.state {
				FetchState::Start { .. } => {
					let FetchState::Start { msg, admission } = std::mem::replace(&mut self.state, FetchState::Done)
					else {
						unreachable!("starting");
					};
					self.start(msg, admission)?;
				}
				FetchState::Admit { admit, gate, .. } => {
					let admitted = ready!(admit.poll(waiter, &self.publisher, stream, gate));
					let FetchState::Admit { gate, request, .. } = std::mem::replace(&mut self.state, FetchState::Done)
					else {
						unreachable!("admitting");
					};
					match admitted {
						Ok(true) => self.admitted(gate, request)?,
						Ok(false) => return Poll::Ready(Ok(FetchEnd::Done)),
						Err(refusal) => self.reject(&refusal.error, &refusal.reason)?,
					}
				}
				FetchState::Resolve { resolve, gate, .. } => {
					if let Some(err) = ready!(poll_gate_refusal(&mut gate.auth, waiter)) {
						self.reject(&err, &err.to_string())?;
						continue;
					}
					let resolved = ready!(resolve.poll(waiter, &self.publisher, stream, gate.selected()));

					let FetchState::Resolve { gate, request, .. } =
						std::mem::replace(&mut self.state, FetchState::Done)
					else {
						unreachable!("resolving");
					};
					let broadcast = match resolved {
						Ok(Some(broadcast)) => broadcast,
						Ok(None) => return Poll::Ready(Ok(FetchEnd::Done)),
						Err(err) => {
							self.reject(track_failure(&err), &err.to_string())?;
							continue;
						}
					};
					let track = match broadcast.track(&request.track) {
						Ok(track) => track,
						Err(err) => {
							self.reject(track_failure(&err), &err.to_string())?;
							continue;
						}
					};

					// Its own entry in the queue, or its own send group, so it competes with group
					// streams by its priority alone, its request id breaking ties in the queue.
					// Nothing updates a FETCH's priority, and it ranks before the track's info
					// resolves, so the publisher's priority is the unset default.
					let ranking = Ranking {
						queue: self.publisher.priority.clone(),
						group: self
							.publisher
							.session
							.clone()
							.send_group(crate::priority::group(self.priority, 0)),
						request_id: self.request_id,
						priority: kio::Producer::new(self.priority).consume(),
						publisher: 0,
						order: Order::Descending,
					};
					let range = FetchRange {
						start: request.start,
						end: request.end,
					};
					self.state = FetchState::Setup {
						admitted: Admitted::new(gate.auth, None, ranking),
						track,
						range,
						largest_filter: request.largest_filter,
						joined: false,
					};
				}
				FetchState::Join { joining, id, .. } => {
					let joined = ready!(joining.poll(
						waiter,
						&self.publisher,
						stream,
						&mut self.finished,
						&mut self.messages,
						*id
					))?;
					let FetchState::Join {
						fetch_type, auth, id, ..
					} = std::mem::replace(&mut self.state, FetchState::Done)
					else {
						unreachable!("joining");
					};
					let (end, cache, namespace, ranking) = match joined {
						Ok(joined) => joined,
						Err(JoinRefusal::Error(err, reason)) => {
							self.reject(track_failure(&err), reason)?;
							continue;
						}
						Err(JoinRefusal::InvalidJoiningRequestId) => {
							self.refuse(ietf::RequestError {
								error_code: request::INVALID_JOINING_REQUEST_ID,
								reason_phrase: "no such subscription".into(),
								retry_interval: 0,
							})?;
							continue;
						}
					};
					// The cache outlives the subscription, so the fetch holds its own gate rather than
					// trusting the cache.
					let gate = namespace.gate(auth);
					let start = match fetch_type {
						FetchType::RelativeJoining { group_offset: 0, .. } => end.group,
						FetchType::RelativeJoining { .. } => {
							self.reject(
								&Error::Stream(StreamError::NotSupported),
								"joining FETCH reaches before the joined group",
							)?;
							continue;
						}
						FetchType::AbsoluteJoining { group_id, .. } if group_id <= end.group => group_id,
						_ => {
							self.reject(&Error::InvalidRange, "joining group past the subscription")?;
							continue;
						}
					};
					let range = FetchRange {
						start: Location {
							group: start,
							object: 0,
						},
						end,
					};
					self.state = FetchState::Setup {
						admitted: Admitted::new(gate, Some(id), ranking),
						track: cache,
						range,
						largest_filter: None,
						joined: true,
					};
				}
				FetchState::Setup { .. } => {
					let compression = ready!(self.publisher.peer_setup.poll_get(waiter)).flate;
					let FetchState::Setup {
						admitted,
						track,
						range,
						largest_filter,
						joined,
					} = std::mem::replace(&mut self.state, FetchState::Done)
					else {
						unreachable!("waiting on SETUP");
					};
					let prepare = FetchPreparing::new(track, range, largest_filter, joined, self.priority, compression);
					self.state = FetchState::Prepare {
						admitted,
						prepare,
						compression,
						joined,
					};
				}
				FetchState::Prepare { admitted, prepare, .. } => {
					if super::request_stream::poll_cancel(
						stream,
						&mut self.finished,
						&mut self.messages,
						fin_cancels,
						waiter,
					)
					.is_ready()
					{
						return Poll::Ready(Ok(FetchEnd::Done));
					}
					let prepared = 'prepared: {
						if admitted.gate.poll_denied(waiter).is_ready()
							|| admitted.unsubscribed(&self.publisher, waiter)
						{
							let err = Error::Stream(StreamError::Unauthorized);
							let reason = err.to_string();
							break 'prepared Err((err, reason));
						}
						Ok(ready!(prepare.poll(waiter)))
					};
					let FetchState::Prepare {
						admitted,
						compression,
						joined,
						..
					} = std::mem::replace(&mut self.state, FetchState::Done)
					else {
						unreachable!("preparing");
					};
					match prepared {
						Ok((track, Ok(prepared))) => self.answer(admitted, track, prepared, compression, joined)?,
						Ok((_, Err((err, reason)))) | Err((err, reason)) => {
							self.reject(track_failure(&err), &reason)?
						}
					}
				}
				FetchState::Answer { admitted, ok, .. } => {
					let res = 'ok: {
						if admitted.gate.poll_denied(waiter).is_ready()
							|| admitted.unsubscribed(&self.publisher, waiter)
						{
							break 'ok Err(Error::Stream(StreamError::Unauthorized));
						}
						if let Some(ok) = ok.take()
							&& let Err(err) = stream
								.writer
								.buffer_message(ietf::FetchOk::id(self.publisher.version), &ok)
						{
							break 'ok Err(err);
						}
						ready!(stream.writer.poll_flush(waiter))
					};
					let FetchState::Answer {
						admitted,
						track,
						start,
						write,
						..
					} = std::mem::replace(&mut self.state, FetchState::Done)
					else {
						unreachable!("answering");
					};
					if let Err(err) = res {
						return Poll::Ready(Ok(FetchEnd::Abort(err)));
					}
					// FETCH_OK is out and the response owns its group. A resume may
					// already have saved a different head under this request ID.
					if let Some(id) = admitted.subscription
						&& let Some(Some(Joined::Group { end, head, .. })) = self.publisher.joins.lock().get_mut(&id)
						&& end.group == start.group
					{
						*head = None;
					}
					let respond = FetchRespond::new(&self.publisher, &admitted, start, self.request_id, write);
					self.state = FetchState::Respond {
						admitted,
						track,
						respond,
					};
				}
				FetchState::Respond { admitted, respond, .. } => {
					if super::request_stream::poll_cancel(
						stream,
						&mut self.finished,
						&mut self.messages,
						fin_cancels,
						waiter,
					)
					.is_ready()
					{
						// The fetch stream, if open, resets as it drops with the response.
						self.state = FetchState::Done;
						return Poll::Ready(Ok(FetchEnd::Done));
					}
					let res = 'respond: {
						if admitted.gate.poll_denied(waiter).is_ready() {
							break 'respond Err(Error::Stream(StreamError::Unauthorized));
						}
						ready!(respond.poll(waiter))
					};
					let FetchState::Respond { track, .. } = std::mem::replace(&mut self.state, FetchState::Done) else {
						unreachable!("responding");
					};
					return Poll::Ready(Ok(match res {
						// The fetch stream, if open, reset as it dropped with the response. Once
						// FETCH_OK is out, no REQUEST_ERROR can follow it, so the reset is the
						// whole refusal.
						Err(err) => FetchEnd::Abort(err),
						Ok(()) => FetchEnd::Answered(track),
					}));
				}
				FetchState::Reject => {
					self.state = FetchState::Done;
					return Poll::Ready(Ok(FetchEnd::Reject));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				FetchState::Done => panic!("polled after it finished"),
			}
		}
	}
}

/// A FETCH's response on its own stream, ranked as the group it carries, held until the
/// peer acknowledges it.
pub(super) struct FetchRespond {
	pub(in crate::ietf::publisher) session: Transport,
	pub(in crate::ietf::publisher) version: Version,
	pub(in crate::ietf::publisher) request_id: RequestId,
	/// Taken by the stream once it opens.
	pub(in crate::ietf::publisher) rank: Option<Rank<GroupOf<Transport>>>,
	pub(in crate::ietf::publisher) open: crate::transport::open::Open,
	pub(in crate::ietf::publisher) write: FetchRangeWrite,
	state: FetchRespondState,
}

/// Writes a range's groups in order on its one FETCH stream, reading each from its source
/// only once the one before it is written, and the settled last group after them. Keys
/// between two groups, and at the end of a fill that lost its last, are marked with an End
/// of Range: never produced when the track proves it, else unknown.
pub(super) struct FetchRangeWrite {
	pub(in crate::ietf::publisher) track: track::Consumer,
	pub(in crate::ietf::publisher) range: FetchRange,
	pub(in crate::ietf::publisher) version: Version,
	pub(in crate::ietf::publisher) priority: u8,
	pub(in crate::ietf::publisher) below: Option<RangeSource>,
	/// The first key the stream has not accounted for.
	pub(in crate::ietf::publisher) next: u64,
	/// The first key `below` does not serve.
	pub(in crate::ietf::publisher) below_end: u64,
	/// The range's last group, written once every group below it is. A fill that lost it has none.
	pub(in crate::ietf::publisher) last: Option<FetchGroupWrite>,
	/// What found the last group, held so a relay keeps the copy the range is read from.
	_feed: Option<FindLast>,
	/// The first key past the range.
	pub(in crate::ietf::publisher) end: u64,
	/// The group being written, or once the range is written, the last.
	pub(in crate::ietf::publisher) current: Option<FetchGroupWrite>,
	/// The group of the stream's prior entry, which the next one's Group ID counts from.
	pub(in crate::ietf::publisher) prior: Option<u64>,
	/// Whether the prefix already needed an End of Non-Existent Range.
	sparse: bool,
	/// What the last group written left of its budget, so many short groups yield as one long one does.
	budget: kio::coop::Budget,
}

impl FetchRangeWrite {
	pub(in crate::ietf::publisher) fn new(
		track: &track::Consumer,
		range: FetchRange,
		below: Option<RangeSource>,
		last: Option<FetchGroupWrite>,
		feed: Option<FindLast>,
		version: Version,
		priority: u8,
	) -> Self {
		Self {
			track: track.clone(),
			range,
			version,
			priority,
			below,
			next: range.start.group,
			below_end: Self::below_end(range, last.as_ref()),
			end: range.end.group.saturating_add(1),
			last,
			_feed: feed,
			current: None,
			prior: None,
			sparse: false,
			budget: kio::coop::Budget::new(32),
		}
	}

	/// The first key of `range` its source does not serve: the settled `last` group, or without
	/// one the end of the range, but never a group the range cuts short, which a source would
	/// serve whole.
	pub(in crate::ietf::publisher) fn below_end(range: FetchRange, last: Option<&FetchGroupWrite>) -> u64 {
		match last {
			Some(last) => last.key,
			None if range.end.object > 0 => range.end.group,
			None => range.end.group.saturating_add(1),
		}
	}

	/// Whether the group being written, or before the first, the last, expired.
	pub(in crate::ietf::publisher) fn poll_stale(&mut self, waiter: &kio::Waiter) -> bool {
		self.current
			.as_mut()
			.or(self.last.as_mut())
			.is_some_and(|write| write.poll_stale(waiter))
	}

	/// Mark the keys from `next` up to group `key` with an End of Range, if any lie between.
	pub(in crate::ietf::publisher) fn mark(
		&mut self,
		stream: &mut Writer<Ranked<crate::transport::boxed::SendStream>, Version>,
		key: u64,
	) -> Result<(), Error> {
		if key <= self.next {
			return Ok(());
		}
		let reason = match key - self.next <= self.track.skipped_below(key) {
			true => ietf::FetchObject::END_OF_NON_EXISTENT_RANGE,
			false => ietf::FetchObject::END_OF_UNKNOWN_RANGE,
		};
		self.sparse |= reason == ietf::FetchObject::END_OF_NON_EXISTENT_RANGE;
		let group = key - 1;
		// Draft-23 spells it against the prior entry (section 11.4.2.1).
		let wire = match self.prior.filter(|_| ietf::FetchObject::has_group_end(self.version)) {
			Some(prior) => group - prior,
			None => group,
		};
		stream.buffer(&ietf::FetchObject::EndOfRange {
			reason,
			group: wire,
			object: self
				.range
				.until(group)
				.map_or(ietf::FetchObject::WHOLE_GROUP, |until| until - 1),
		})?;
		self.prior = Some(group);
		self.next = key;
		Ok(())
	}

	pub(in crate::ietf::publisher) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		stream: &mut Writer<Ranked<crate::transport::boxed::SendStream>, Version>,
	) -> Poll<Result<(), Error>> {
		loop {
			if let Some(write) = &mut self.current {
				ready!(write.poll(waiter, stream, &self.track))?;
				// A group that wrote no object leaves the prior entry where it was.
				if write.prior.is_some() {
					self.prior = Some(write.key);
				}
				self.budget = write.budget.clone();
				if write.key == self.below_end {
					// A marker after a silent group would skip that group too. Released draft-18
					// readers reject markers, so keep dense prefixes free of them.
					if self.next < self.end
						&& write.prior.is_some()
						&& (self.sparse || ietf::FetchObject::has_group_end(self.version))
						&& self.end - self.next <= self.track.skipped_below(self.end)
					{
						self.mark(stream, self.end)?;
					}
					return stream.poll_flush(waiter);
				}
				self.current = None;
			}
			let found = match &mut self.below {
				Some(below) => {
					// Waiting on a group still arriving, a requester that cancels stops the read.
					if stream.poll_closed(waiter).is_ready() {
						return Poll::Ready(Err(Error::Stream(StreamError::Cancel)));
					}
					ready!(below.poll_next(waiter, self.next, self.below_end))?
				}
				None => None,
			};
			let mut write = match found {
				Some((key, group)) => {
					let slice = GroupSlice {
						skip: self.range.skip(key),
						until: None,
					};
					let tail = ietf::FetchObject::has_group_end(self.version)
						.then_some(ietf::FetchObject::EndOfGroup { track: false });
					self.mark(stream, key)?;
					self.next = key + 1;
					FetchGroupWrite::new(group, key, slice, self.version, self.priority)?.ending(tail)
				}
				None => {
					self.below = None;
					let Some(last) = self.last.take() else {
						self.mark(stream, self.end)?;
						ready!(stream.poll_flush(waiter))?;
						return Poll::Ready(Ok(()));
					};
					self.mark(stream, last.key)?;
					self.next = last.key + 1;
					last
				}
			};
			write.previous_group = self.prior;
			write.budget = self.budget.clone();
			self.current = Some(write);
		}
	}
}

#[kio::machine(self.state: FetchRespondState)]
impl FetchRespond {
	pub(in crate::ietf::publisher) fn new(
		publisher: &Publisher,
		admitted: &Admitted,
		start: Location,
		request_id: RequestId,
		write: FetchRangeWrite,
	) -> Self {
		Self {
			session: publisher.session.clone(),
			version: publisher.version,
			request_id,
			rank: Some(admitted.ranking.rank(start)),
			open: Default::default(),
			write,
			state: FetchRespondState::Start,
		}
	}

	pub(in crate::ietf::publisher) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let uni = wait!(Open => self.session.poll_open_uni(
			&mut self.open,
			waiter,
			self.rank.as_mut().expect("ranked until opened").options(),
		))
		.map_err(|err| self.version.transport_error(err))?;
		let mut writer: Writer<Ranked<crate::transport::boxed::SendStream>, Version> =
			Writer::new(Ranked::new(uni, self.rank.take()), self.version);
		writer.buffer_varint(FetchHeader::TYPE)?;
		writer.buffer(&FetchHeader {
			request_id: self.request_id,
		})?;
		// Parked on flow control, a group gone stale resets its stream rather than pin it.
		let header = wait!(Header => match writer.poll_flush(waiter) {
			Poll::Pending if self.write.poll_stale(waiter) => Poll::Ready(Err(Error::Stream(StreamError::Old))),
			flushed => flushed,
		});
		if let Err(err) = header {
			writer.abort(&err);
			return Poll::Ready(Err(err));
		}
		let body = wait!(Body => self.write.poll(waiter, writer));
		if let Err(err) = body {
			writer.abort(&err);
			return Poll::Ready(Err(err));
		}
		// Keeps the stream, and its rank, until the acknowledgement, or until the group expires
		// with bytes unacknowledged, which resets it, as cancelling does. Only the FIN
		// outstanding, it keeps waiting so the reader still sees clean EOF.
		let mut closing: CancelUnacked<Ranked<crate::transport::boxed::SendStream>, Version> =
			CancelUnacked::new(writer.closing()?);
		let settled = wait!(Settle => match closing.poll(waiter) {
			Poll::Pending if self.write.poll_stale(waiter) && !closing.acknowledged() => Poll::Ready(Err(Error::Stream(StreamError::Old))),
			closed => closed,
		});
		if let Err(err) = &settled {
			closing.abort(err);
		}
		Poll::Ready(settled)
	}
}

/// Answer a TRACK_STATUS: see [`Publisher::serve_track_status_stream`].
#[expect(
	clippy::large_enum_variant,
	reason = "a state machine's enum is its storage: one transient instance per stream, so the big variant is the working state, not padding held in bulk; an allow, since the size gap varies by target"
)]
pub(super) enum TrackStatusServe {
	/// Answering on the request stream.
	Open(TrackStatusOpen),
	Reject(super::request_stream::Reject),
	/// The answer is all this stream carries. See [`super::request_stream::Deliver`] for why the
	/// close is not optional.
	Close {
		answered: Answered,
		_track: track::Consumer,
	},
	Done,
}

/// A TRACK_STATUS being answered on its request stream.
pub(super) struct TrackStatusOpen {
	pub(in crate::ietf::publisher) publisher: Publisher,
	pub(in crate::ietf::publisher) stream: Stream<Transport, Version>,
	pub(in crate::ietf::publisher) namespace: crate::Path,
	pub(in crate::ietf::publisher) track_name: std::borrow::Cow<'static, str>,
	pub(in crate::ietf::publisher) properties_wanted: bool,
	pub(in crate::ietf::publisher) gate: origin::Admission,
	state: TrackStatusState,
}

/// How a [`TrackStatusOpen`] leaves its request stream.
pub(super) enum TrackStatusEnd {
	/// Deliver the buffered refusal.
	Reject,
	/// Nothing more to say on it.
	Done,
	/// Reset it with the error.
	Abort(Error),
	/// Finish it, the answer read from the track.
	Answered(track::Consumer),
}

pub(super) enum TrackStatusState {
	Start(Option<super::token::RequestToken>),
	Admit(Admit),
	Resolve(Resolve),
	/// The requester abandoning the request is owed nothing. The track is held until the
	/// request ends.
	Info {
		broadcast: crate::broadcast::Consumer,
		query: kio::Pending<track::Resolving>,
		finished: bool,
		messages: super::request_stream::Messages,
		track: track::Consumer,
	},
	/// The name has no stream track: waiting on its datagram track's info instead, refusing
	/// with the stream track's `missing` should that fail too.
	Datagrams {
		datagrams: crate::datagram::Consumer,
		missing: Error,
		finished: bool,
		messages: super::request_stream::Messages,
	},
	/// Waiting on the peer's SETUP, which says whether it reads compressed tracks.
	Setup {
		info: Result<track::Info, Error>,
		track: track::Consumer,
	},
	/// The answer stays gated until the transport takes it: one parked on stream credit when
	/// the grant narrows is reset rather than delivered.
	Respond {
		/// Taken once buffered.
		properties: Option<ietf::Properties>,
		track: track::Consumer,
	},
	/// Between two steps.
	Done,
}

impl TrackStatusServe {
	pub(in crate::ietf::publisher) fn new(
		publisher: Publisher,
		stream: Stream<Transport, Version>,
		msg: ietf::TrackStatus<'static>,
		gate: origin::Admission,
	) -> Self {
		Self::Open(TrackStatusOpen {
			publisher,
			stream,
			namespace: msg.track_namespace,
			track_name: msg.track_name,
			properties_wanted: msg.properties_wanted,
			gate,
			state: TrackStatusState::Start(msg.authorization_token),
		})
	}

	pub(in crate::ietf::publisher) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		loop {
			*self = match std::mem::replace(self, TrackStatusServe::Done) {
				TrackStatusServe::Open(mut open) => match open.poll(waiter) {
					Poll::Ready(Ok(TrackStatusEnd::Reject)) => {
						TrackStatusServe::Reject(super::request_stream::Reject::buffered(open.stream, Ok(())))
					}
					Poll::Ready(Ok(TrackStatusEnd::Done)) => return Poll::Ready(Ok(())),
					Poll::Ready(Ok(TrackStatusEnd::Abort(err))) => {
						open.stream.writer.abort(&err);
						return Poll::Ready(Err(err));
					}
					Poll::Ready(Ok(TrackStatusEnd::Answered(track))) => match Answered::new(open.stream) {
						Some(answered) => TrackStatusServe::Close {
							answered,
							_track: track,
						},
						None => return Poll::Ready(Ok(())),
					},
					Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					Poll::Pending => {
						*self = TrackStatusServe::Open(open);
						return Poll::Pending;
					}
				},
				TrackStatusServe::Reject(mut reject) => {
					let res = reject.poll(waiter);
					if res.is_pending() {
						*self = TrackStatusServe::Reject(reject);
					}
					return res;
				}
				TrackStatusServe::Close { mut answered, _track } => {
					if answered.closing.poll(waiter).is_pending() {
						*self = TrackStatusServe::Close { answered, _track };
						return Poll::Pending;
					}
					return Poll::Ready(Ok(()));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				TrackStatusServe::Done => panic!("polled after it finished"),
			};
		}
	}
}

impl TrackStatusOpen {
	/// Answer from the name's datagram track once a source that keeps the kinds apart has no
	/// stream track of it, as a SUBSCRIBE is served, or `None` to refuse as `refusal` says.
	pub(in crate::ietf::publisher) fn datagrams(
		&self,
		broadcast: &crate::broadcast::Consumer,
		refusal: &track::Refusal,
		finished: bool,
		messages: super::request_stream::Messages,
	) -> Option<TrackStatusState> {
		// Without datagrams on this session, a SUBSCRIBE could not be served from it either.
		if !refusal.is_absent() || !broadcast.distinguishes_kinds() || self.publisher.session.max_datagram_size() == 0 {
			return None;
		}
		let datagrams = broadcast.datagrams_lookup(&self.track_name).ok()?;
		Some(TrackStatusState::Datagrams {
			datagrams,
			missing: refusal.error().clone(),
			finished,
			messages,
		})
	}

	/// Refuse the TRACK_STATUS with `err`, delivered on the following polls.
	pub(in crate::ietf::publisher) fn reject(&mut self, err: &Error) -> Poll<Result<TrackStatusEnd, Error>> {
		let (kind, reason) = (request::Kind::TrackStatus, err.to_string());
		super::request_stream::buffer_error(&mut self.stream.writer, kind, err, &reason, self.publisher.version)?;
		Poll::Ready(Ok(TrackStatusEnd::Reject))
	}

	pub(in crate::ietf::publisher) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<TrackStatusEnd, Error>> {
		// Nothing can follow a TRACK_STATUS, so a FIN only ends the requester's input; a reset or
		// STOP_SENDING withdraws it.
		let fin_cancels = false;
		loop {
			let stream = &mut self.stream;
			match &mut self.state {
				TrackStatusState::Start(token) => {
					if let Some(error) = super::namespace::refusal(&self.namespace, self.publisher.version) {
						stream.writer.buffer_message(ietf::RequestError::ID, &error)?;
						return Poll::Ready(Ok(TrackStatusEnd::Reject));
					}
					let admit = Admit::new(&self.publisher, &self.gate, token.take(), fin_cancels);
					self.state = TrackStatusState::Admit(admit);
				}
				TrackStatusState::Admit(admit) => {
					match ready!(admit.poll(waiter, &self.publisher, stream, &mut self.gate)) {
						Ok(true) => {}
						Ok(false) => return Poll::Ready(Ok(TrackStatusEnd::Done)),
						Err(refusal) => {
							return self.reject(&refusal.error);
						}
					}
					if !self.gate.auth.allows() {
						return self.reject(&Error::Stream(StreamError::Unauthorized));
					}
					let resolve = Resolve::new(self.publisher.session.clone(), self.namespace.clone(), fin_cancels);
					self.state = TrackStatusState::Resolve(resolve);
				}
				TrackStatusState::Resolve(resolve) => {
					if let Some(err) = ready!(poll_gate_refusal(&mut self.gate.auth, waiter)) {
						return self.reject(&err);
					}
					let broadcast = match ready!(resolve.poll(waiter, &self.publisher, stream, self.gate.selected())) {
						Ok(Some(broadcast)) => broadcast,
						Ok(None) => return Poll::Ready(Ok(TrackStatusEnd::Done)),
						Err(err) => {
							return self.reject(track_failure(&err));
						}
					};
					let messages = super::request_stream::Messages::new(self.publisher.session.clone());
					self.state = match broadcast.lookup(&self.track_name, false) {
						Ok(track) => TrackStatusState::Info {
							broadcast,
							query: track.info(),
							finished: false,
							messages,
							track,
						},
						Err(unserved) => match self.datagrams(&broadcast, &unserved.into(), false, messages) {
							Some(state) => state,
							None => return self.reject(track_failure(&unserved.error())),
						},
					};
				}
				TrackStatusState::Info {
					query,
					finished,
					messages,
					..
				} => {
					if super::request_stream::poll_cancel(stream, finished, messages, fin_cancels, waiter).is_ready() {
						return Poll::Ready(Ok(TrackStatusEnd::Done));
					}
					if self.gate.auth.poll_denied(waiter).is_ready() {
						return self.reject(&Error::Stream(StreamError::Unauthorized));
					}
					let info = ready!(query.poll_ok(waiter));
					let refusal = query.refusal();
					let TrackStatusState::Info {
						broadcast,
						finished,
						messages,
						track,
						..
					} = std::mem::replace(&mut self.state, TrackStatusState::Done)
					else {
						unreachable!("querying");
					};
					self.state = match info {
						Err(err) => {
							let refusal = refusal.unwrap_or_else(|| err.clone().into());
							match self.datagrams(&broadcast, &refusal, finished, messages) {
								Some(state) => state,
								None => TrackStatusState::Setup { info: Err(err), track },
							}
						}
						info => TrackStatusState::Setup { info, track },
					};
				}
				TrackStatusState::Datagrams {
					datagrams,
					missing,
					finished,
					messages,
				} => {
					if super::request_stream::poll_cancel(stream, finished, messages, fin_cancels, waiter).is_ready() {
						return Poll::Ready(Ok(TrackStatusEnd::Done));
					}
					if self.gate.auth.poll_denied(waiter).is_ready() {
						return self.reject(&Error::Stream(StreamError::Unauthorized));
					}
					let info = match ready!(datagrams.poll_info(waiter)) {
						Ok(info) => info,
						Err(_) => {
							let missing = missing.clone();
							return self.reject(track_failure(&missing));
						}
					};
					let track = datagram_answer(&self.track_name, &info);
					self.state = TrackStatusState::Setup {
						info: Ok(track.info().clone()),
						track: track.consume(),
					};
				}
				TrackStatusState::Setup { .. } => {
					let negotiated = ready!(self.publisher.peer_setup.poll_get(waiter)).flate;
					let TrackStatusState::Setup { info, track } =
						std::mem::replace(&mut self.state, TrackStatusState::Done)
					else {
						unreachable!("waiting on SETUP");
					};
					let version = self.publisher.version;
					let properties =
						info.and_then(|info| track_properties(&info, self.properties_wanted, version, negotiated));
					match properties {
						Ok(properties) => {
							self.state = TrackStatusState::Respond {
								properties: Some(properties),
								track,
							}
						}
						Err(err) => return self.reject(track_failure(&err)),
					}
				}
				TrackStatusState::Respond { properties, track } => {
					let res = 'respond: {
						if self.gate.auth.poll_denied(waiter).is_ready() {
							break 'respond Err(Error::Stream(StreamError::Unauthorized));
						}
						if let Some(properties) = properties.take() {
							let ok = ietf::TrackStatusOk {
								largest: held_edge(track).largest,
								properties,
							};
							if let Err(err) = stream.writer.buffer_message(ietf::TrackStatusOk::ID, &ok) {
								break 'respond Err(err);
							}
						}
						ready!(stream.writer.poll_flush(waiter))
					};
					if let Err(err) = res {
						return Poll::Ready(Ok(TrackStatusEnd::Abort(err)));
					}
					let TrackStatusState::Respond { track, .. } =
						std::mem::replace(&mut self.state, TrackStatusState::Done)
					else {
						unreachable!("responding");
					};
					return Poll::Ready(Ok(TrackStatusEnd::Answered(track)));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				TrackStatusState::Done => panic!("polled after it finished"),
			}
		}
	}
}
