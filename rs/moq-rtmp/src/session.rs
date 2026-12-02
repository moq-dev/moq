//! kodecs-rtmp's sessions, stamped with kio's clock.
//!
//! kodecs-rtmp reads no clock: each session method that may originate a message takes the
//! caller's time. These wrappers pass milliseconds since the session began on kio's
//! monotonic clock, so a simulated clock drives every stamp and a wall-clock step leaves them
//! alone. Methods that take no time reach the inner session through `Deref`.

use std::ops::{Deref, DerefMut};

use kodecs_rtmp::chunk_io::Packet;
use kodecs_rtmp::sessions::{
	ClientSessionConfig, ClientSessionError, ClientSessionResult, PublishRequestType, ServerSessionConfig,
	ServerSessionError, ServerSessionResult,
};
use kodecs_rtmp::time::RtmpTimestamp;

/// When a session began, on kio's clock.
struct Epoch(kio::clock::Instant);

impl Epoch {
	fn new() -> Self {
		Self(kio::clock::Instant::now())
	}

	/// Milliseconds since the session began; RTMP timestamps wrap every 2^32 ms.
	fn now(&self) -> RtmpTimestamp {
		RtmpTimestamp::new(self.0.elapsed().as_millis() as u32)
	}
}

/// A [`kodecs_rtmp::sessions::ServerSession`] stamped with kio's clock.
pub(crate) struct ServerSession {
	inner: kodecs_rtmp::sessions::ServerSession,
	epoch: Epoch,
}

impl ServerSession {
	pub fn new(config: ServerSessionConfig) -> Result<(Self, Vec<ServerSessionResult>), ServerSessionError> {
		let epoch = Epoch::new();
		let (inner, results) = kodecs_rtmp::sessions::ServerSession::new(epoch.now(), config)?;
		Ok((Self { inner, epoch }, results))
	}

	pub fn handle_input(&mut self, bytes: &[u8]) -> Result<Vec<ServerSessionResult>, ServerSessionError> {
		self.inner.handle_input(self.epoch.now(), bytes)
	}

	pub fn accept_request(&mut self, request_id: u32) -> Result<Vec<ServerSessionResult>, ServerSessionError> {
		self.inner.accept_request(self.epoch.now(), request_id)
	}

	pub fn reject_request(
		&mut self,
		request_id: u32,
		code: &str,
		description: &str,
	) -> Result<Vec<ServerSessionResult>, ServerSessionError> {
		self.inner
			.reject_request(self.epoch.now(), request_id, code, description)
	}

	pub fn finish_playing(&mut self, stream_id: u32) -> Result<Packet, ServerSessionError> {
		self.inner.finish_playing(self.epoch.now(), stream_id)
	}

	#[cfg(test)]
	pub fn send_ping_request(&mut self) -> Result<(Packet, RtmpTimestamp), ServerSessionError> {
		self.inner.send_ping_request(self.epoch.now())
	}
}

impl Deref for ServerSession {
	type Target = kodecs_rtmp::sessions::ServerSession;

	fn deref(&self) -> &Self::Target {
		&self.inner
	}
}

impl DerefMut for ServerSession {
	fn deref_mut(&mut self) -> &mut Self::Target {
		&mut self.inner
	}
}

/// A [`kodecs_rtmp::sessions::ClientSession`] stamped with kio's clock.
pub(crate) struct ClientSession {
	inner: kodecs_rtmp::sessions::ClientSession,
	epoch: Epoch,
}

impl ClientSession {
	pub fn new(config: ClientSessionConfig) -> Result<(Self, Vec<ClientSessionResult>), ClientSessionError> {
		let epoch = Epoch::new();
		let (inner, results) = kodecs_rtmp::sessions::ClientSession::new(config)?;
		Ok((Self { inner, epoch }, results))
	}

	pub fn handle_input(&mut self, bytes: &[u8]) -> Result<Vec<ClientSessionResult>, ClientSessionError> {
		self.inner.handle_input(self.epoch.now(), bytes)
	}

	pub fn request_connection(&mut self, app_name: String) -> Result<ClientSessionResult, ClientSessionError> {
		self.inner.request_connection(self.epoch.now(), app_name)
	}

	pub fn request_playback(&mut self, stream_key: String) -> Result<ClientSessionResult, ClientSessionError> {
		self.inner.request_playback(self.epoch.now(), stream_key)
	}

	pub fn request_publishing(
		&mut self,
		stream_key: String,
		publish_type: PublishRequestType,
	) -> Result<ClientSessionResult, ClientSessionError> {
		self.inner
			.request_publishing(self.epoch.now(), stream_key, publish_type)
	}

	pub fn stop_publishing(&mut self) -> Result<Vec<ClientSessionResult>, ClientSessionError> {
		self.inner.stop_publishing(self.epoch.now())
	}

	#[cfg(test)]
	pub fn send_ping_request(&mut self) -> Result<(Packet, RtmpTimestamp), ClientSessionError> {
		self.inner.send_ping_request(self.epoch.now())
	}
}

impl Deref for ClientSession {
	type Target = kodecs_rtmp::sessions::ClientSession;

	fn deref(&self) -> &Self::Target {
		&self.inner
	}
}

impl DerefMut for ClientSession {
	fn deref_mut(&mut self) -> &mut Self::Target {
		&mut self.inner
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Stamps follow kio's monotonic clock from the session's start, wrap every 2^32 ms, and
	/// ignore a wall-clock step (an NTP correction).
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

		let (mut session, _) = ClientSession::new(ClientSessionConfig::new()).unwrap();
		kio::clock::sleep(std::time::Duration::from_millis(1_000)).await;
		let (_, stamp) = session.send_ping_request().unwrap();
		assert_eq!(stamp, RtmpTimestamp::new(1_000));
	}
}
