//! kodecs-rtmp's sessions, timed by kio's clock and with their typestate erased.
//!
//! kodecs-rtmp reads no clock: each session method that may originate a message takes the time
//! elapsed since the session began. These wrappers measure it on kio's monotonic clock from
//! their own creation, so a simulated clock drives every stamp and a wall-clock step leaves them
//! alone. They also hold the session in whichever state the peer moved it to, so a read loop can
//! keep one value; a call the current state does not allow fails with [`Error::State`].

use kodecs_rtmp::chunk_io::Packet;
use kodecs_rtmp::sessions::{
	ClientSessionAny, ClientSessionConfig, ClientSessionError, ClientSessionResult, PublishMode, ServerSessionAny,
	ServerSessionConfig, ServerSessionError, ServerSessionResult,
};
use kodecs_rtmp::time::RtmpTimestamp;

/// A session call that failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Error<E> {
	#[error(transparent)]
	Rtmp(#[from] E),
	/// The session's current state does not allow the call.
	#[error("cannot {action} in RTMP session state {state}")]
	State { action: &'static str, state: String },
	/// An earlier call failed, which ends the session.
	#[error("the RTMP session ended after an error")]
	Ended,
}

/// A [`kodecs_rtmp::sessions::ServerSession`] timed by kio's clock.
pub(crate) struct ServerSession {
	/// `None` once a failed call consumed the session.
	inner: Option<ServerSessionAny>,
	start: kio::clock::Instant,
}

type ServerResult<T> = Result<T, Error<ServerSessionError>>;

impl ServerSession {
	pub fn new(config: ServerSessionConfig) -> Result<(Self, Vec<ServerSessionResult>), ServerSessionError> {
		let start = kio::clock::Instant::now();
		let (inner, results) = kodecs_rtmp::sessions::ServerSession::new(config)?;
		Ok((
			Self {
				inner: Some(inner.into()),
				start,
			},
			results,
		))
	}

	/// Whether the peer ended the session, as when the input carrying its publish or play also
	/// withdraws it.
	pub fn is_completed(&self) -> bool {
		matches!(self.inner, Some(ServerSessionAny::Completed(_)))
	}

	fn take(&mut self) -> ServerResult<ServerSessionAny> {
		self.inner.take().ok_or(Error::Ended)
	}

	/// Put `session` back and report that it cannot `action`.
	fn refuse<T>(&mut self, session: ServerSessionAny, action: &'static str) -> ServerResult<T> {
		let state = format!("{session:?}");
		self.inner = Some(session);
		Err(Error::State { action, state })
	}

	pub fn handle_input(&mut self, bytes: &[u8]) -> ServerResult<Vec<ServerSessionResult>> {
		let (next, results) = self.take()?.handle_input(bytes, self.start.elapsed())?;
		self.inner = Some(next);
		Ok(results)
	}

	pub fn set_connect_response_properties(
		&mut self,
		properties: std::collections::HashMap<String, kodecs_rtmp::amf0::Amf0Value>,
	) -> ServerResult<()> {
		match self.inner.as_mut().ok_or(Error::Ended)? {
			ServerSessionAny::Started(session) => session.set_connect_response_properties(properties),
			ServerSessionAny::ConnectRequested(session) => session.set_connect_response_properties(properties),
			other => {
				return Err(Error::State {
					action: "set connect response properties",
					state: format!("{other:?}"),
				});
			}
		}
		Ok(())
	}

	/// Accept the pending connect, publish, or play request.
	pub fn accept(&mut self) -> ServerResult<Vec<ServerSessionResult>> {
		let elapsed = self.start.elapsed();
		let (next, results): (ServerSessionAny, _) = match self.take()? {
			ServerSessionAny::ConnectRequested(session) => {
				session.accept_connect(elapsed).map(|(s, r)| (s.into(), r))?
			}
			ServerSessionAny::PublishRequested(session) => {
				session.accept_publish(elapsed).map(|(s, r)| (s.into(), r))?
			}
			ServerSessionAny::PlayRequested(session) => session.accept_play(elapsed).map(|(s, r)| (s.into(), r))?,
			other => return self.refuse(other, "accept a request"),
		};
		self.inner = Some(next);
		Ok(results)
	}

	/// Reject the pending connect, publish, or play request with `code` and `description`.
	pub fn reject(&mut self, code: &str, description: &str) -> ServerResult<Vec<ServerSessionResult>> {
		let elapsed = self.start.elapsed();
		let (next, results): (ServerSessionAny, _) = match self.take()? {
			ServerSessionAny::ConnectRequested(session) => session
				.reject_connect(code, description, elapsed)
				.map(|(s, r)| (s.into(), r))?,
			ServerSessionAny::PublishRequested(session) => session
				.reject_publish(code, description, elapsed)
				.map(|(s, r)| (s.into(), r))?,
			ServerSessionAny::PlayRequested(session) => session
				.reject_play(code, description, elapsed)
				.map(|(s, r)| (s.into(), r))?,
			other => return self.refuse(other, "reject a request"),
		};
		self.inner = Some(next);
		Ok(results)
	}

	fn playing(
		&mut self,
		action: &'static str,
	) -> ServerResult<&mut kodecs_rtmp::sessions::ServerSession<kodecs_rtmp::sessions::server::Playing>> {
		match self.inner.as_mut().ok_or(Error::Ended)? {
			ServerSessionAny::Playing(session) => Ok(session),
			other => Err(Error::State {
				action,
				state: format!("{other:?}"),
			}),
		}
	}

	pub fn send_video_data(
		&mut self,
		data: bytes::Bytes,
		timestamp: RtmpTimestamp,
		can_be_dropped: bool,
	) -> ServerResult<Packet> {
		Ok(self
			.playing("send video")?
			.send_video_data(data, timestamp, can_be_dropped)?)
	}

	pub fn send_audio_data(
		&mut self,
		data: bytes::Bytes,
		timestamp: RtmpTimestamp,
		can_be_dropped: bool,
	) -> ServerResult<Packet> {
		Ok(self
			.playing("send audio")?
			.send_audio_data(data, timestamp, can_be_dropped)?)
	}

	pub fn finish_playing(&mut self) -> ServerResult<Packet> {
		let elapsed = self.start.elapsed();
		let (next, packet) = match self.take()? {
			ServerSessionAny::Playing(session) => session.finish_playing(elapsed)?,
			other => return self.refuse(other, "finish playing"),
		};
		self.inner = Some(next.into());
		Ok(packet)
	}

	#[cfg(test)]
	pub fn send_ping_request(&mut self) -> ServerResult<(Packet, RtmpTimestamp)> {
		let elapsed = self.start.elapsed();
		Ok(self.inner.as_mut().ok_or(Error::Ended)?.send_ping_request(elapsed)?)
	}
}

/// A [`kodecs_rtmp::sessions::ClientSession`] timed by kio's clock.
pub(crate) struct ClientSession {
	/// `None` once a failed call consumed the session.
	inner: Option<ClientSessionAny>,
	start: kio::clock::Instant,
}

type ClientResult<T> = Result<T, Error<ClientSessionError>>;

impl ClientSession {
	pub fn new(config: ClientSessionConfig) -> Self {
		let start = kio::clock::Instant::now();
		let inner = kodecs_rtmp::sessions::ClientSession::new(config);
		Self {
			inner: Some(inner.into()),
			start,
		}
	}

	fn take(&mut self) -> ClientResult<ClientSessionAny> {
		self.inner.take().ok_or(Error::Ended)
	}

	/// Put `session` back and report that it cannot `action`.
	fn refuse<T>(&mut self, session: ClientSessionAny, action: &'static str) -> ClientResult<T> {
		let state = format!("{session:?}");
		self.inner = Some(session);
		Err(Error::State { action, state })
	}

	pub fn handle_input(&mut self, bytes: &[u8]) -> ClientResult<Vec<ClientSessionResult>> {
		let (next, results) = self.take()?.handle_input(bytes, self.start.elapsed())?;
		self.inner = Some(next);
		Ok(results)
	}

	#[cfg(test)]
	pub fn set_connect_request_properties(
		&mut self,
		properties: std::collections::HashMap<String, kodecs_rtmp::amf0::Amf0Value>,
	) -> ClientResult<()> {
		match self.inner.as_mut().ok_or(Error::Ended)? {
			ClientSessionAny::Disconnected(session) => session.set_connect_request_properties(properties),
			other => {
				return Err(Error::State {
					action: "set connect request properties",
					state: format!("{other:?}"),
				});
			}
		}
		Ok(())
	}

	pub fn request_connection(&mut self, app_name: String) -> ClientResult<ClientSessionResult> {
		let elapsed = self.start.elapsed();
		match self.inner.as_mut().ok_or(Error::Ended)? {
			ClientSessionAny::Disconnected(session) => Ok(session.request_connection(app_name, elapsed)?),
			other => Err(Error::State {
				action: "request a connection",
				state: format!("{other:?}"),
			}),
		}
	}

	pub fn request_playback(&mut self, stream_key: String) -> ClientResult<ClientSessionResult> {
		let elapsed = self.start.elapsed();
		match self.inner.as_mut().ok_or(Error::Ended)? {
			ClientSessionAny::Connected(session) => Ok(session.request_playback(stream_key, elapsed)?),
			other => Err(Error::State {
				action: "request playback",
				state: format!("{other:?}"),
			}),
		}
	}

	pub fn request_publishing(&mut self, stream_key: String, mode: PublishMode) -> ClientResult<ClientSessionResult> {
		let elapsed = self.start.elapsed();
		match self.inner.as_mut().ok_or(Error::Ended)? {
			ClientSessionAny::Connected(session) => Ok(session.request_publishing(stream_key, mode, elapsed)?),
			other => Err(Error::State {
				action: "request publishing",
				state: format!("{other:?}"),
			}),
		}
	}

	/// Unpublish (`deleteStream`), returning the packet to send.
	pub fn stop_publishing(&mut self) -> ClientResult<Packet> {
		let elapsed = self.start.elapsed();
		let (next, packet) = match self.take()? {
			ClientSessionAny::PublishRequested(session) => session.stop_publishing(elapsed)?,
			ClientSessionAny::Publishing(session) => session.stop_publishing(elapsed)?,
			other => return self.refuse(other, "stop publishing"),
		};
		self.inner = Some(next.into());
		Ok(packet)
	}

	fn publishing(
		&mut self,
		action: &'static str,
	) -> ClientResult<&mut kodecs_rtmp::sessions::ClientSession<kodecs_rtmp::sessions::client::Publishing>> {
		match self.inner.as_mut().ok_or(Error::Ended)? {
			ClientSessionAny::Publishing(session) => Ok(session),
			other => Err(Error::State {
				action,
				state: format!("{other:?}"),
			}),
		}
	}

	pub fn publish_video_data(
		&mut self,
		data: bytes::Bytes,
		timestamp: RtmpTimestamp,
		can_be_dropped: bool,
	) -> ClientResult<ClientSessionResult> {
		Ok(self
			.publishing("publish video")?
			.publish_video_data(data, timestamp, can_be_dropped)?)
	}

	pub fn publish_audio_data(
		&mut self,
		data: bytes::Bytes,
		timestamp: RtmpTimestamp,
		can_be_dropped: bool,
	) -> ClientResult<ClientSessionResult> {
		Ok(self
			.publishing("publish audio")?
			.publish_audio_data(data, timestamp, can_be_dropped)?)
	}

	pub fn publish_data(&mut self, data: bytes::Bytes, timestamp: RtmpTimestamp) -> ClientResult<ClientSessionResult> {
		Ok(self.publishing("publish data")?.publish_data(data, timestamp)?)
	}

	#[cfg(test)]
	pub fn send_ping_request(&mut self) -> ClientResult<(Packet, RtmpTimestamp)> {
		let elapsed = self.start.elapsed();
		Ok(self.inner.as_mut().ok_or(Error::Ended)?.send_ping_request(elapsed)?)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Sessions are timed on kio's monotonic clock from their own creation, so a wall-clock step
	/// (an NTP correction) leaves stamps alone; they wrap every 2^32 ms.
	#[kio::test]
	async fn sessions_stamp_kio_time() {
		let (mut session, _) = ServerSession::new(ServerSessionConfig::new()).unwrap();
		kio::clock::sleep(std::time::Duration::from_millis(12_345)).await;
		let (_, stamp) = session.send_ping_request().unwrap();
		assert_eq!(stamp, RtmpTimestamp::new(12_345));
		kio::clock::sleep(std::time::Duration::from_millis(1 << 32)).await;
		kio::clock::sim::step_wall(kio::clock::Wall::UNIX_EPOCH);
		let (_, stamp) = session.send_ping_request().unwrap();
		assert_eq!(stamp, RtmpTimestamp::new(12_345));

		let mut session = ClientSession::new(ClientSessionConfig::new());
		kio::clock::sleep(std::time::Duration::from_millis(1_000)).await;
		let (_, stamp) = session.send_ping_request().unwrap();
		assert_eq!(stamp, RtmpTimestamp::new(1_000));
	}

	/// A call the session's state does not allow fails and leaves the session usable.
	#[kio::test]
	async fn a_call_in_the_wrong_state_keeps_the_session() {
		let (mut session, _) = ServerSession::new(ServerSessionConfig::new()).unwrap();
		session.accept().unwrap_err();
		session.finish_playing().unwrap_err();
		session.send_ping_request().unwrap();

		let mut session = ClientSession::new(ClientSessionConfig::new());
		session.stop_publishing().unwrap_err();
		session.request_connection("live".into()).unwrap();
	}
}
