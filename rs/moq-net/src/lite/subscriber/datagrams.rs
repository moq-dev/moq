use super::*;

/// Serves one datagram track a consumer asked a source for: subscribes to it upstream, and
/// keeps the subscriber priority current until nobody reads it or it ends. The session
/// routes its datagrams by Subscribe ID (see [`Subscriber::route_datagram`]).
///
/// Lite-07 asks on a Datagrams Stream. Lite-05/06 carry a name's stream track and datagram
/// track on one SUBSCRIBE, so this subscribes to the name's stream track through the source,
/// sharing its one upstream subscription with any stream reader, and takes the datagrams it
/// carries. Older versions carry no datagrams.
pub(super) struct DatagramServe {
	/// Its place in line for the peer's stream credit while its stream opens.
	open: crate::transport::open::Open,
	subscriber: Subscriber,
	path: Path,
	identity: Option<crate::Identity>,
	node: Option<crate::route::NodeName>,
	validity: crate::model::broadcast::RequestValidity,
	// A dedicated close-watch handle.
	closed: Transport,
	id: u64,
	/// Lite-05/06: the source to subscribe to the stream track through, until it is asked.
	source: Option<crate::broadcast::Consumer>,
	/// Over a link: hears the relays the track comes through.
	hear: Option<super::super::Hear>,
	state: DatagramState,
	/// Cancels the track once the session stops allowing its broadcast.
	gate: crate::auth::Gate,
	/// Holds the session busy while the track is subscribed.
	_working: crate::session::Working,
}

pub(super) enum DatagramState {
	/// Asking the publisher: DATAGRAMS on lite-07, the stream track on lite-05/06.
	Open {
		request: datagram::Request,
	},
	/// Lite-07: waiting for DATAGRAMS_INFO.
	Info {
		request: datagram::Request,
		stream: Stream<Transport, Version>,
		/// The priority DATAGRAMS carried.
		priority: i8,
	},
	/// Lite-05/06: waiting for the stream track's subscription.
	Subscribe {
		request: datagram::Request,
		subscribing: track::Subscribing,
	},
	/// Lite-07: subscribed, forwarding priority changes until the track ends or nobody
	/// reads it.
	Live {
		producer: datagram::Producer,
		stream: Stream<Transport, Version>,
		priority: i8,
	},
	/// Lite-05/06: taking the stream track subscription's datagrams, with its priority,
	/// until the track ends or nobody reads them.
	Shared {
		producer: datagram::Producer,
		/// Boxed: far larger than the other states.
		subscriber: Box<track::Subscriber>,
		priority: i8,
	},
	/// The publisher ended the track: waiting for the end to apply, see
	/// [`Subscriber::end_datagrams`]. Lite-07 keeps its stream until then.
	Ending {
		applied: kio::Consumer<()>,
		writer: Option<crate::coding::Writer<crate::transport::boxed::SendStream, Version>>,
	},
	/// Our side finished: waiting for the publisher to read it.
	Finish {
		writer: crate::coding::Writer<crate::transport::boxed::SendStream, Version>,
	},
	Done,
}

impl DatagramServe {
	pub(super) fn new(
		gate: crate::auth::Gate,
		subscriber: Subscriber,
		path: Path,
		(identity, node): (Option<crate::Identity>, Option<crate::route::NodeName>),
		validity: crate::model::broadcast::RequestValidity,
		source: crate::broadcast::Consumer,
		request: datagram::Request,
	) -> Self {
		let id = subscriber.next_id.fetch_add(1, atomic::Ordering::Relaxed);
		let hear = subscriber.link.is_some().then(|| request.told());
		let hear = hear.and_then(|told| subscriber.hear(&told));
		Self {
			open: Default::default(),
			gate,
			_working: subscriber.session.work().start(),
			closed: subscriber.session.clone(),
			subscriber,
			path,
			identity,
			node,
			validity,
			id,
			source: Some(source),
			hear,
			state: DatagramState::Open { request },
		}
	}

	/// Route the track's datagrams to `producer` from now on.
	pub(super) fn register(&self, producer: &datagram::Producer, timescale: Option<Timescale>) {
		self.subscriber.datagrams.lock().insert(
			self.id,
			DatagramEntry {
				producer: producer.clone(),
				timescale,
			},
		);
	}

	/// Lite-05/06: route the datagrams of the name's stream track subscription to `producer`.
	fn register_shared(&self, producer: &datagram::Producer, timescale: Option<Timescale>) {
		self.subscriber.legacy_datagrams.lock().insert(
			producer.name().to_string(),
			DatagramEntry {
				producer: producer.clone(),
				timescale,
			},
		);
	}

	/// Yield to the driver once the route is registered, so it routes the datagrams it held
	/// for this answer before the next pass may read the track's end, which removes the route.
	/// The answer, the first datagram and the end can share a receive pass.
	fn poll_routed(waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		waiter.waker().wake_by_ref();
		Poll::Pending
	}

	fn name(&self) -> &str {
		match &self.state {
			DatagramState::Open { request }
			| DatagramState::Info { request, .. }
			| DatagramState::Subscribe { request, .. } => request.name(),
			DatagramState::Live { producer, .. } | DatagramState::Shared { producer, .. } => producer.name(),
			DatagramState::Ending { .. } | DatagramState::Finish { .. } | DatagramState::Done => "",
		}
	}

	pub(super) fn poll_serve(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let version = self.subscriber.version;
		loop {
			if let Poll::Ready(err) = self.closed.poll_closed(waiter) {
				return Poll::Ready(Err(Error::from_transport(err)));
			}
			if self.poll_unused(waiter).is_ready() {
				return Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)));
			}
			match &mut self.state {
				DatagramState::Open { request } => {
					self.validity.check(waiter)?;
					if !version.has_datagrams() || !version.has_track_stream() || self.closed.max_datagram_size() == 0 {
						return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)));
					}
					let priority = request.priority().unwrap_or_default();
					if !version.has_datagram_tracks() {
						let source = self.source.take().expect("asked once");
						let subscription = track::Subscription::default().prioritized(priority);
						let subscribing = source.track(request.name())?.subscribe(subscription).into_inner();
						let DatagramState::Open { request } = std::mem::replace(&mut self.state, DatagramState::Done)
						else {
							unreachable!()
						};
						self.state = DatagramState::Subscribe { request, subscribing };
						continue;
					}
					let mut stream = ready!(Stream::poll_open(
						&self.subscriber.session,
						&mut self.open,
						version,
						waiter
					))?
					.with_stats(self.subscriber.origin.stats());
					let DatagramState::Open { request } = std::mem::replace(&mut self.state, DatagramState::Done)
					else {
						unreachable!()
					};
					stream.writer.buffer(&lite::ControlType::Datagrams)?;
					stream.writer.buffer(&lite::Datagrams {
						id: self.id,
						broadcast: self.path.clone(),
						identity: self.identity.clone(),
						node: self.node,
						track: request.name().to_string().into(),
						priority,
					})?;
					self.state = DatagramState::Info {
						request,
						stream,
						priority,
					};
				}
				DatagramState::Info { stream, .. } => {
					self.validity.check_unanswered(waiter)?;
					ready!(stream.writer.poll_flush(waiter))?;
					let answer = ready!(poll_datagrams(&mut self.hear, &mut stream.reader, waiter))?;
					let info = answer.required(&self.subscriber.session)?;
					let DatagramState::Info {
						request,
						stream,
						priority,
					} = std::mem::replace(&mut self.state, DatagramState::Done)
					else {
						unreachable!()
					};
					// A change since DATAGRAMS went out reaches the publisher as an update.
					let producer = request.accept(info.into());
					self.register(&producer, info.timescale);
					self.state = DatagramState::Live {
						producer,
						stream,
						priority,
					};
					return Self::poll_routed(waiter);
				}
				DatagramState::Subscribe { subscribing, .. } => {
					let subscriber = ready!(subscribing.poll_ok(waiter))?;
					let DatagramState::Subscribe { request, .. } =
						std::mem::replace(&mut self.state, DatagramState::Done)
					else {
						unreachable!()
					};
					let info = subscriber.info();
					let timescale = info.timescale;
					let priority = subscriber.subscription().policy().priority;
					let producer = request.accept(
						datagram::Info::default()
							.with_priority(info.priority)
							.with_timescale(timescale),
					);
					self.register_shared(&producer, timescale);
					// A change since the subscription went out reaches it on the next pass.
					self.state = DatagramState::Shared {
						producer,
						subscriber: Box::new(subscriber),
						priority,
					};
					return Self::poll_routed(waiter);
				}
				DatagramState::Live {
					producer,
					stream,
					priority,
				} => {
					// Nothing follows DATAGRAMS_INFO but the publisher's end, and over a link its paths.
					let end = match self.hear.is_some() {
						true => {
							poll_datagrams(&mut self.hear, &mut stream.reader, waiter).map(|answer| match answer? {
								Recv::Message(_) => {
									Err(protocol_violation(&self.subscriber.session, "duplicate DATAGRAMS_INFO"))
								}
								end => end.optional(&self.subscriber.session).map(|_| ()),
							})
						}
						false => (stream.reader.poll_recv::<NoUpdate>(waiter))
							.map(|end| end.optional(&self.subscriber.session).map(|_| ())),
					};
					if let Poll::Ready(end) = end {
						let DatagramState::Live { producer, stream, .. } =
							std::mem::replace(&mut self.state, DatagramState::Done)
						else {
							unreachable!()
						};
						if let Err(err) = end {
							self.subscriber.datagrams.lock().remove(&self.id);
							producer.abort(err.clone());
							return Poll::Ready(Err(err));
						}
						let mut ends = self.subscriber.datagram_ends.lock();
						ends.tracks.push((self.id, producer));
						self.state = DatagramState::Ending {
							applied: ends.applied.consume(),
							writer: Some(stream.writer),
						};
						continue;
					}
					if let Poll::Ready(next) = Self::poll_demand(producer, waiter, *priority) {
						*priority = next?;
						stream.writer.buffer(&lite::DatagramsUpdate { priority: *priority })?;
						continue;
					}
					ready!(stream.writer.poll_flush(waiter))?;
					return Poll::Pending;
				}
				DatagramState::Shared {
					producer,
					subscriber,
					priority,
				} => {
					// The stream track's end is the datagrams' end.
					if let Poll::Ready(end) = subscriber.poll_finished(waiter) {
						end?;
						let DatagramState::Shared { producer, .. } =
							std::mem::replace(&mut self.state, DatagramState::Done)
						else {
							unreachable!()
						};
						let key = self.subscriber.legacy_target(producer.name());
						let mut ends = self.subscriber.datagram_ends.lock();
						ends.shared.push((key, producer));
						self.state = DatagramState::Ending {
							applied: ends.applied.consume(),
							writer: None,
						};
						continue;
					}
					*priority = ready!(Self::poll_demand(producer, waiter, *priority))?;
					let subscription = subscriber.subscription().prioritized(*priority);
					subscriber.update(subscription)?;
				}
				DatagramState::Ending { applied, writer } => {
					ready!(applied.poll_closed(waiter));
					let Some(mut writer) = writer.take() else {
						return Poll::Ready(Ok(()));
					};
					if !version.waits_for_subscriber_fin() {
						let _ = writer.finish_and_release();
						return Poll::Ready(Ok(()));
					}
					if writer.finish().is_err() {
						return Poll::Ready(Ok(()));
					}
					self.state = DatagramState::Finish { writer };
				}
				DatagramState::Finish { writer } => {
					let _ = ready!(writer.poll_close(waiter));
					return Poll::Ready(Ok(()));
				}
				DatagramState::Done => return Poll::Ready(Ok(())),
			}
		}
	}

	/// The subscriber priority once it differs from `sent`, or `Error::Stream(StreamError::Cancel)` once nobody
	/// reads the track. While only passive readers remain, the priority reads `None` but the
	/// track stays: park until demand returns or they leave.
	fn poll_demand(producer: &datagram::Producer, waiter: &kio::Waiter, sent: i8) -> Poll<Result<i8, Error>> {
		loop {
			match ready!(producer.poll_priority(waiter, Some(sent))) {
				Some(next) => return Poll::Ready(Ok(next)),
				// Atomic with a reader joining, whose priority the next pass reads.
				None if producer.close_unused() => return Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel))),
				None => {
					if producer.poll_priority(waiter, None).is_pending() && producer.poll_unused(waiter).is_pending() {
						return Poll::Pending;
					}
				}
			}
		}
	}

	/// Ready once nobody waits for the track during setup, which then ended it. Atomic with a
	/// joining reader: one that arrived meanwhile parks the poll on it leaving. Once
	/// subscribed, the serve watches its priority instead.
	fn poll_unused(&self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			let closed = match &self.state {
				DatagramState::Open { request }
				| DatagramState::Info { request, .. }
				| DatagramState::Subscribe { request, .. } => {
					ready!(request.poll_unused(waiter));
					request.close_unused()
				}
				_ => return Poll::Pending,
			};
			if closed {
				return Poll::Ready(());
			}
		}
	}

	/// End the track and the request with `err`, unless it already ended. An ended track's
	/// route goes with its end instead, once the datagrams received with it routed: see
	/// [`Subscriber::end_datagrams`].
	pub(super) fn abort(&mut self, err: Error) {
		match std::mem::replace(&mut self.state, DatagramState::Done) {
			DatagramState::Open { request } | DatagramState::Subscribe { request, .. } => request.reject(err),
			DatagramState::Info { request, stream, .. } => {
				stream.writer.abort(&err);
				request.reject(err);
			}
			DatagramState::Live { producer, stream, .. } => {
				self.subscriber.datagrams.lock().remove(&self.id);
				stream.writer.abort(&err);
				producer.abort(err);
			}
			DatagramState::Shared { producer, .. } => {
				self.subscriber.legacy_target(producer.name()).remove(&producer);
				producer.abort(err);
			}
			DatagramState::Ending { .. } | DatagramState::Finish { .. } | DatagramState::Done => {}
		}
	}
}

/// The next answer on a Datagrams Stream that is no path.
pub(super) fn poll_datagrams(
	hear: &mut Option<super::super::Hear>,
	reader: &mut Reader<crate::transport::boxed::RecvStream, Version>,
	waiter: &kio::Waiter,
) -> Poll<Result<Recv<lite::DatagramsInfo>, Error>> {
	let answer = ready!(super::super::poll_past(hear, reader, waiter, |answer| match answer {
		lite::DatagramsResponse::Info(info) => Ok(info),
		lite::DatagramsResponse::Path(path) => Err(path),
	}));
	Poll::Ready(answer.map_err(Error::from))
}

impl kio::Task for DatagramServe {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		// Checked before the auth wait too, so an abandoned request never parks on a token.
		if self.poll_unused(waiter).is_ready() {
			self.abort(Error::Stream(crate::StreamError::Cancel));
			return Poll::Ready(());
		}
		ready!(self.gate.poll_ready(waiter));
		// Nothing is left to revoke once the track ended, nor on a closed session, whose end
		// decides how the track ends.
		if !matches!(
			self.state,
			DatagramState::Ending { .. } | DatagramState::Finish { .. } | DatagramState::Done
		) && self.gate.poll_denied(waiter).is_ready()
			&& self.closed.poll_ending(waiter).is_pending()
		{
			tracing::info!(broadcast = %self.subscriber.log_path(&self.path), track = %self.name(), "datagrams no longer authorized");
			self.abort(Error::Stream(crate::StreamError::Unauthorized));
			return Poll::Ready(());
		}
		let err = match ready!(self.poll_serve(waiter)) {
			Ok(()) => return Poll::Ready(()),
			Err(err) => err,
		};
		tracing::debug!(id = self.id, broadcast = %self.subscriber.log_path(&self.path), track = %self.name(), %err, "datagrams ended");
		self.abort(err);
		Poll::Ready(())
	}
}
impl Drop for DatagramServe {
	fn drop(&mut self) {
		// Dropped with its source when the session dies.
		let err = self.subscriber.end_reason();
		self.abort(err);
	}
}

/// Lite-05/06: the datagram track of a stream track's name, which the session adds to the
/// source once the track's TRACK_INFO arrives and routes the datagrams of the track's
/// subscription to. It adds no demand of its own, so a reader of either kind shares the
/// one upstream SUBSCRIBE. It ends as the track's serve does: finished with a finished
/// track, and otherwise with the error, or `Cancel` once nobody reads the stream track, so a
/// datagram reader left behind asks for the track again.
pub(super) struct SharedDatagrams {
	subscriber: Subscriber,
	key: LegacyTarget,
	producer: Option<datagram::Producer>,
}

impl SharedDatagrams {
	/// The datagram track of `serve`'s name, unless its version carries none beside a
	/// stream track or the source already has one, such as a reader's request.
	pub(super) fn new(serve: &TrackServe, info: &track::Info) -> Option<Self> {
		let version = serve.subscriber.version;
		if !version.has_datagrams() || version.has_datagram_tracks() {
			return None;
		}
		let info = datagram::Info::default()
			.with_timescale(info.timescale)
			.with_priority(info.priority);
		let producer = serve
			.source
			.as_ref()?
			.create_unlisted_datagrams(serve.name.as_str(), info)?;
		let key = serve.subscriber.legacy_target(&serve.name);
		key.tracks.lock().insert(
			key.name.clone(),
			DatagramEntry {
				producer: producer.clone(),
				timescale: info.timescale,
			},
		);
		Some(Self {
			subscriber: serve.subscriber.clone(),
			key,
			producer: Some(producer),
		})
	}
}

impl SharedDatagrams {
	/// Stop routing to the track and end it with `end`. A clean end waits for the datagrams
	/// received with it, see [`Subscriber::end_datagrams`].
	pub(super) fn end(&mut self, end: Result<(), Error>) {
		let Some(producer) = self.producer.take() else {
			return;
		};
		let Err(err) = end else {
			self.subscriber
				.datagram_ends
				.lock()
				.shared
				.push((self.key.clone(), producer));
			return;
		};
		self.key.remove(&producer);
		producer.abort(err);
	}
}

impl Drop for SharedDatagrams {
	fn drop(&mut self) {
		// Dropped with its serve when the session dies.
		let err = self.subscriber.end_reason();
		self.end(Err(err));
	}
}
