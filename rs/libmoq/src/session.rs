use std::sync::Arc;

use moq_tokio::connection::Phase;
use url::Url;

use crate::task::Task;
use crate::{
	Error, Id, NonZeroSlab, State, ffi, moq_connection_connected, moq_connection_migrating, moq_connection_offline,
	moq_connection_phase, moq_connection_phase_data, moq_connection_state, moq_string,
};

/// A session task and the connection backing its handle.
struct TaskEntry {
	task: Task<ffi::OnState>,
	link: Link,
}

/// One lifecycle snapshot, converted to a [`moq_connection_state`] for the callback.
pub(crate) struct Lifecycle {
	connects: u64,
	phase: Stage,
}

/// A [`Lifecycle`]'s phase and its data, mirroring [`Phase`] with libmoq's errors.
enum Stage {
	Connecting {
		failure: Option<Error>,
	},
	Connected {
		version: moq_net::Version,
	},
	Disconnected {
		failure: Option<Error>,
	},
	Migrating {
		version: moq_net::Version,
		failure: Option<Error>,
	},
	Closed {
		failure: Option<Error>,
	},
}

impl Lifecycle {
	fn observed(state: moq_tokio::connection::Observation) -> Self {
		let failure = |failure: Option<moq_tokio::Error>| failure.map(map_connect_error);
		Self {
			connects: state.connects,
			phase: match state.phase {
				Phase::Connecting { failure: err, .. } => Stage::Connecting { failure: failure(err) },
				Phase::Connected { version, .. } => Stage::Connected { version },
				Phase::Disconnected { failure: err, .. } => Stage::Disconnected { failure: failure(err) },
				Phase::Migrating {
					version, failure: err, ..
				} => Stage::Migrating {
					version,
					failure: failure(err),
				},
				Phase::Closed { failure: err, .. } => Stage::Closed { failure: failure(err) },
				// A phase this binding doesn't know yet reads as nothing serving.
				_ => Stage::Disconnected { failure: None },
			},
		}
	}

	/// The terminal snapshot: `res` is the session's final result.
	fn closed(connects: u64, res: Result<(), Error>) -> Self {
		Self {
			connects,
			phase: Stage::Closed { failure: res.err() },
		}
	}

	/// The snapshot's failure, which `moq_error()` describes during the callback.
	pub fn failure(&self) -> Option<&Error> {
		match &self.phase {
			Stage::Connecting { failure }
			| Stage::Disconnected { failure }
			| Stage::Migrating { failure, .. }
			| Stage::Closed { failure } => failure.as_ref(),
			Stage::Connected { .. } => None,
		}
	}

	pub fn to_c(&self) -> moq_connection_state {
		let code = |failure: &Option<Error>| failure.as_ref().map_or(0, ffi::ReturnCode::code);
		// Each version's name is static, so the pointer outlives the callback.
		let name = |version: &moq_net::Version| {
			let name = version.as_str();
			moq_string {
				data: name.as_ptr().cast(),
				len: name.len(),
			}
		};
		let (phase, data) = match &self.phase {
			Stage::Connecting { failure } => (
				moq_connection_phase::MOQ_CONNECTION_PHASE_CONNECTING,
				moq_connection_phase_data {
					connecting: moq_connection_offline { failure: code(failure) },
				},
			),
			Stage::Connected { version } => (
				moq_connection_phase::MOQ_CONNECTION_PHASE_CONNECTED,
				moq_connection_phase_data {
					connected: moq_connection_connected { version: name(version) },
				},
			),
			Stage::Disconnected { failure } => (
				moq_connection_phase::MOQ_CONNECTION_PHASE_DISCONNECTED,
				moq_connection_phase_data {
					disconnected: moq_connection_offline { failure: code(failure) },
				},
			),
			Stage::Migrating { version, failure } => (
				moq_connection_phase::MOQ_CONNECTION_PHASE_MIGRATING,
				moq_connection_phase_data {
					migrating: moq_connection_migrating {
						version: name(version),
						failure: code(failure),
					},
				},
			),
			Stage::Closed { failure } => (
				moq_connection_phase::MOQ_CONNECTION_PHASE_CLOSED,
				moq_connection_phase_data {
					closed: moq_connection_offline { failure: code(failure) },
				},
			),
		};
		moq_connection_state {
			phase,
			connects: self.connects,
			data,
		}
	}
}

/// What backs a session handle.
enum Link {
	/// A dialed connection: a loop that redials, so it is offline between connections.
	Dialed {
		/// The first dial, whose handles the connection keeps across reconnects. Boxed so the
		/// accepted variant does not carry its size.
		connection: Box<moq_tokio::Connecting>,
		/// Reads live connection stats, reporting `None` while reconnecting.
		monitor: moq_tokio::connection::Monitor,
	},
	/// A server-accepted session: a single transport, `None` until SETUP completes.
	Accepted(Option<Accepted>),
}

struct Accepted {
	session: moq_net::Session,
}

/// Everything needed to prepare a session without holding the global state lock.
pub(crate) struct Connect {
	pub config: crate::client::Config,
	pub url: Url,
	pub publish: Option<crate::origin::Producer>,
	pub consume: Option<crate::origin::Producer>,
	pub callback: ffi::OnState,
}

impl Connect {
	/// Resolve files and backend configuration before the session is inserted.
	pub fn prepare(self) -> Result<PreparedConnect, Error> {
		let mut client = moq_tokio::client::Config::from(self.config.connect);
		client.implementation = self.config.implementation;
		client.quic = self.config.quic;
		let mut client = client
			.init()
			.map_err(|err| Error::InvalidConfig(err.to_string()))?
			.with_credentials(self.config.tokens)
			.with_reconnect(!self.config.once);
		if let Some(publish) = &self.publish {
			client = client.with_publisher(&publish.producer);
		}
		if let Some(consume) = &self.consume {
			client = client.with_subscriber(consume.producer.clone());
		}

		Ok(PreparedConnect {
			client,
			url: self.url,
			publish: self.publish,
			consume: self.consume,
			callback: self.callback,
		})
	}
}

/// A validated session request ready for insertion into global state.
pub(crate) struct PreparedConnect {
	client: moq_tokio::Client,
	url: Url,
	publish: Option<crate::origin::Producer>,
	consume: Option<crate::origin::Producer>,
	callback: ffi::OnState,
}

#[derive(Default)]
pub struct Session {
	/// Session tasks. Close signals shutdown; the task delivers a final callback, then removes itself.
	task: NonZeroSlab<TaskEntry>,
}

impl Session {
	pub fn connect(&mut self, request: PreparedConnect) -> Result<Id, Error> {
		let PreparedConnect {
			client,
			url,
			publish,
			consume,
			callback,
		} = request;

		// Build the reconnect loop up front so we can grab a monitor for it
		// before moving it into the spawned task.
		let connecting = client.connect(url);
		let monitor = connecting.monitor();
		let link = Link::Dialed {
			connection: Box::new(connecting.clone()),
			monitor: monitor.clone(),
		};

		let (task, closed) = Task::new(callback);
		let id = self.task.insert(TaskEntry { task, link })?;

		tokio::spawn(async move {
			// Keep the origin producers alive for the lifetime of the reconnect loop:
			// the session reads from the publish consumer and writes into the subscribe producer.
			let publish_driver = publish.as_ref().map(|origin| origin.driver.clone()).unwrap_or_default();
			let consume_driver = consume.as_ref().map(|origin| origin.driver.clone()).unwrap_or_default();
			let _publish = publish;
			let _consume = consume;

			// A panic ends only this session, reported through the terminal callback. Boxed so
			// each wrapper holds a pointer: unoptimized builds otherwise copy the future into
			// every layer's frame, overflowing the runtime thread's stack.
			let res = ffi::run(publish_driver.watch(consume_driver.watch(Box::pin(async move {
				tokio::select! {
					// close() requested: drain what the session queued, then close it. Before a
					// session is established there is nothing to drain: the dial just stops.
					_ = closed => match connecting.poll_established(&kio::Waiter::noop()) {
						std::task::Poll::Ready(Err(err)) => Err(map_connect_error(err)),
						_ => connecting.close().await.map_err(map_connect_error),
					},
					res = Self::report(callback, &connecting, &monitor) => res,
				}
			}))))
			.await;
			// The terminal callback waits for the close to reach the peer, so a caller that exits
			// on it doesn't leave the peer to time the connection out.
			let res = crate::ffi::run(async {
				client.close().await;
				publish_driver.check()?;
				consume_driver.check()?;
				res
			})
			.await;

			// Deliver the terminal snapshot after dropping the entry, so the handle is gone
			// once the caller sees it. Pulled out from under the lock so the callback never
			// runs while held.
			let entry = State::lock().session.task.remove(id);
			if let Some(entry) = entry {
				let connects = match &entry.link {
					Link::Dialed { monitor, .. } => monitor.state().connects,
					Link::Accepted(_) => unreachable!("a dialed entry"),
				};
				entry.task.callback.call(&Lifecycle::closed(connects, res));
			}
		});

		Ok(id)
	}

	/// Complete SETUP for an incoming session, reporting it connected once established.
	pub fn accept(
		&mut self,
		request: moq_tokio::server::Request,
		publish: Option<crate::origin::Producer>,
		consume: Option<crate::origin::Producer>,
		callback: ffi::OnState,
	) -> Result<Id, Error> {
		let mut request = request;
		if let Some(publish) = &publish {
			request = request.with_publisher(&publish.producer);
		}
		if let Some(consume) = &consume {
			request = request.with_subscriber(consume.producer.clone());
		}

		let (task, closed) = Task::new(callback);
		let id = self.task.insert(TaskEntry {
			task,
			link: Link::Accepted(None),
		})?;

		tokio::spawn(async move {
			// Keep the origin producers alive for the lifetime of the session.
			let publish_driver = publish.as_ref().map(|origin| origin.driver.clone()).unwrap_or_default();
			let consume_driver = consume.as_ref().map(|origin| origin.driver.clone()).unwrap_or_default();
			let _publish = publish;
			let _consume = consume;

			// A panic ends only this session, reported through the terminal callback. Boxed
			// like the dialed session's.
			let mut res = ffi::run(publish_driver.watch(consume_driver.watch(Box::pin(async move {
				tokio::select! {
					_ = closed => Ok(()),
					res = Self::serve(id, callback, request) => res,
				}
			}))))
			.await;

			let entry = State::lock().session.task.remove(id);
			if let Some(entry) = entry {
				let connects = match &entry.link {
					Link::Accepted(accepted) => u64::from(accepted.is_some()),
					Link::Dialed { .. } => unreachable!("an accepted entry"),
				};
				// Close the transport now rather than whenever the last clone drops.
				if let Link::Accepted(Some(accepted)) = &entry.link
					&& let Err(error) = ffi::run(async {
						if res.is_ok() {
							accepted.session.clone().close().await?;
						} else {
							accepted
								.session
								.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
							let _ = accepted.session.closed().await;
						}
						Ok(())
					})
					.await
				{
					res = Err(error);
				}
				let res = publish_driver.check().and_then(|()| consume_driver.check()).and(res);
				entry.task.callback.call(&Lifecycle::closed(connects, res));
			}
		});

		Ok(id)
	}

	/// Establish an accepted session, publish it to the entry, and wait for it to close.
	async fn serve(id: Id, callback: ffi::OnState, request: moq_tokio::server::Request) -> Result<(), Error> {
		let session = request.ok().await.map_err(map_connect_error)?;

		if let Some(entry) = State::lock().session.task.get_mut(id) {
			entry.link = Link::Accepted(Some(Accepted {
				session: session.clone(),
			}));
		}

		// A server-accepted session is a single transport, so it only ever connects once.
		callback.call(&Lifecycle {
			connects: 1,
			phase: Stage::Connected {
				version: session.version(),
			},
		});
		Err(session.closed().await.into())
	}

	fn link(&self, id: Id) -> Result<&Link, Error> {
		Ok(&self.task.get(id).ok_or(Error::SessionNotFound)?.link)
	}

	/// The session's bandwidth allocator. Every handle shares one reservation registry,
	/// which the session probes for.
	///
	/// Errors with [`Error::Offline`] for an accepted session still in SETUP.
	pub fn allocator(&self, id: Id) -> Result<moq_net::bandwidth::Allocator, Error> {
		match self.link(id)? {
			Link::Dialed { connection, .. } => Ok(connection.allocator()),
			Link::Accepted(accepted) => Ok(accepted.as_ref().ok_or(Error::Offline)?.session.allocator()),
		}
	}

	/// The session's viewers, whose summed ceilings it sends as its PROBE target. A dialed
	/// session's survive reconnects, reading no estimate while offline.
	///
	/// Errors with [`Error::Offline`] for an accepted session still in SETUP.
	pub fn viewers(&self, id: Id) -> Result<moq_net::bandwidth::Viewers, Error> {
		match self.link(id)? {
			Link::Dialed { connection, .. } => Ok(connection.viewers()),
			Link::Accepted(accepted) => Ok(accepted.as_ref().ok_or(Error::Offline)?.session.viewers()),
		}
	}

	/// The grants the session's peer gave it. A dialed session's survive reconnects.
	///
	/// Errors with [`Error::Offline`] for an accepted session still in SETUP.
	pub fn auth(&self, id: Id) -> Result<moq_net::auth::Handle, Error> {
		match self.link(id)? {
			Link::Dialed { connection, .. } => Ok(connection.auth()),
			Link::Accepted(accepted) => Ok(accepted.as_ref().ok_or(Error::Offline)?.session.auth()),
		}
	}

	/// The tokens a dialed session presents. An accepted session presents none.
	pub fn tokens(&self, id: Id) -> Result<moq_net::auth::Tokens, Error> {
		match self.link(id)? {
			Link::Dialed { connection, .. } => Ok(connection.tokens()),
			Link::Accepted(_) => Err(Error::Unsupported(
				"a server-accepted session presents no tokens".into(),
			)),
		}
	}

	/// Mint receive-estimate demand only when the caller asks for a consumer.
	pub fn recv_bandwidth(&self, id: Id) -> Result<Option<moq_net::bandwidth::Consumer>, Error> {
		match self.link(id)? {
			Link::Dialed { connection, .. } => Ok(Some(connection.recv_bandwidth())),
			Link::Accepted(accepted) => Ok(accepted.as_ref().ok_or(Error::Offline)?.session.recv_bandwidth()),
		}
	}

	/// Snapshot the current connection's stats.
	///
	/// Errors with [`Error::SessionNotFound`] if the handle is unknown, or [`Error::Offline`]
	/// if the session has no live connection (reconnecting, or still in SETUP).
	pub fn stats(&self, id: Id) -> Result<moq_net::session::Stats, Error> {
		Ok(self.snapshot(id)?.0)
	}

	/// Statistics and protocol from the same live connection.
	///
	/// Errors with [`Error::SessionNotFound`] if the handle is unknown, or [`Error::Offline`]
	/// if the session has no live connection (reconnecting, or still in SETUP).
	pub fn snapshot(&self, id: Id) -> Result<(moq_net::session::Stats, moq_net::Version), Error> {
		match self.link(id)? {
			Link::Dialed { monitor, .. } => {
				let snapshot = monitor.snapshot().ok_or(Error::Offline)?;
				Ok((snapshot.stats, snapshot.version))
			}
			Link::Accepted(accepted) => {
				let session = &accepted.as_ref().ok_or(Error::Offline)?.session;
				Ok((session.stats(), session.version()))
			}
		}
	}

	/// Deliver each lifecycle change until the connection stops, then return its result.
	///
	/// Changes coalesce: a snapshot is the state when the callback runs, not every step
	/// between. No lock is held, so the C callback is free to re-enter libmoq.
	async fn report(
		callback: ffi::OnState,
		connecting: &moq_tokio::Connecting,
		monitor: &moq_tokio::connection::Monitor,
	) -> Result<(), Error> {
		// The loop may have moved before we got here; the untouched initial state says nothing.
		let mut watch = monitor.lifecycle();
		let mut state = watch.current();
		let initial = matches!(state.phase, Phase::Connecting { failure: None, .. }) && state.connects == 0;
		let closed = |state: &moq_tokio::connection::Observation| matches!(state.phase, Phase::Closed { .. });
		if !initial && !closed(&state) {
			callback.call(&Lifecycle::observed(state.clone()));
		}
		while !closed(&state) {
			let Ok(next) = watch.changed().await else {
				break;
			};
			state = next;
			if !closed(&state) {
				callback.call(&Lifecycle::observed(state.clone()));
			}
		}
		// Settled once the loop closed: the first dial's error, or the established connection's end.
		let connection = kio::wait(|waiter| connecting.poll_established(waiter))
			.await
			.map_err(map_connect_error)?;
		connection.closed().await.map_err(map_connect_error)
	}

	pub fn close(&mut self, id: Id) -> Result<(), Error> {
		// Signal shutdown; the task delivers a final callback and removes itself.
		self.task
			.get_mut(id)
			.ok_or(Error::SessionNotFound)?
			.task
			.close(Error::SessionNotFound)
	}
}

// scan:allow(error-branch, edge): maps errors to the C API's codes and kinds
fn map_connect_error(err: moq_tokio::Error) -> Error {
	match err {
		// Local auth stays the dedicated C status. A scoped protocol close is `Error::Moq`
		// so `moq_error_protocol` can recover the registry and code.
		moq_tokio::Error::MoqNet(moq_net::Error::Stream(moq_net::StreamError::Unauthorized)) => Error::Unauthorized,
		moq_tokio::Error::Panic => Error::Panic,
		moq_tokio::Error::MoqNet(err) => err.into(),
		err => match err.connect_error() {
			Some(moq_tokio::ConnectError::Unauthorized) => Error::Unauthorized,
			Some(moq_tokio::ConnectError::Forbidden) => Error::Forbidden,
			_ => Error::Connect(Arc::new(err.into())),
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::ffi::ReturnCode;

	#[test]
	fn maps_native_auth_connect_errors() {
		assert!(matches!(
			map_connect_error(moq_tokio::ConnectError::Unauthorized.into()),
			Error::Unauthorized
		));
		assert!(matches!(
			map_connect_error(moq_tokio::ConnectError::Forbidden.into()),
			Error::Forbidden
		));
		assert!(matches!(
			map_connect_error(moq_net::Error::Stream(moq_net::StreamError::Unauthorized).into()),
			Error::Unauthorized
		));
		assert!(matches!(
			map_connect_error(moq_net::Error::from(moq_net::SessionError::Unauthorized).into()),
			Error::Moq(moq_net::Error::Session(moq_net::SessionError::Unauthorized))
		));
		assert!(matches!(
			map_connect_error(moq_tokio::Error::ConnectFailed),
			Error::Connect(_)
		));
		assert_eq!(Error::Unauthorized.code(), -34);
		assert_eq!(Error::Forbidden.code(), -35);
		assert_eq!(
			map_connect_error(moq_net::Error::Stream(moq_net::StreamError::Unauthorized).into()).code(),
			-34
		);
		// A refused request's expiry is not a session close, so it has its own status.
		let expired = map_connect_error(moq_net::Error::Expired.into());
		assert_eq!(expired.code(), -42);
		assert!(expired.protocol().is_none());
		assert_eq!(
			map_connect_error(moq_net::Error::from(moq_net::SessionError::Unauthorized).into()).code(),
			-2
		);
		assert_eq!(map_connect_error(moq_tokio::Error::ConnectFailed).code(), -5);
	}
}
