use futures::try_join;
use tokio::io::AsyncReadExt;

use super::session::Sorter;
use moq_net::transport::web;

pub struct Settings {
	/// Our control stream, held so it stays open until dropped.
	send: crate::quic::driver::send::Stream,

	/// The peer's control stream, held so it stays open until dropped.
	recv: crate::quic::driver::recv::Stream,
}

impl Settings {
	/// Both control streams, the peer's and ours, which a close must leave open.
	pub(crate) fn control_ids(&self) -> [crate::quic::driver::stream::Id; 2] {
		[self.recv.id(), self.send.id()]
	}

	/// Our control stream, for tests that check the peer never stopped it.
	#[cfg(test)]
	pub(crate) fn control(&self) -> &crate::quic::driver::send::Stream {
		&self.send
	}

	// Establish the H3 connection.
	pub async fn connect(conn: &crate::quic::driver::connection::Connection) -> Result<(Self, Sorter), super::Error> {
		let recv = Self::accept(conn);
		let send = Self::open(conn);

		// Run both tasks concurrently until one errors or they both complete.
		let (send, (recv, sorter)) = try_join!(send, recv)?;
		Ok((Self { send, recv }, sorter))
	}

	/// Find the peer's control stream and read its SETTINGS.
	///
	/// The streams that arrive ahead of it stay with the sorter, for the session to take over.
	async fn accept(
		conn: &crate::quic::driver::connection::Connection,
	) -> Result<(crate::quic::driver::recv::Stream, Sorter), super::Error> {
		let mut sorter = Sorter::default();
		let mut recv = kio::wait(|waiter| sorter.poll_control(conn, waiter)).await?;

		// Reading the header took the stream type, which the SETTINGS reader expects to see.
		let mut control = (&[0u8][..]).chain(&mut recv);
		let settings = web_transport_proto::Settings::read(&mut control)
			.await
			.map_err(super::Error::settings)?;

		tracing::debug!(?settings, "received SETTINGS frame");

		if settings.supports_webtransport() == 0 {
			return Err(super::HandshakeError::Unsupported.into());
		}

		web::Recv::hold(&mut recv);
		Ok((recv, sorter))
	}
	async fn open(
		conn: &crate::quic::driver::connection::Connection,
	) -> Result<crate::quic::driver::send::Stream, super::Error> {
		let mut settings = web_transport_proto::Settings::default();
		settings.enable_webtransport(1);

		tracing::debug!(?settings, "sending SETTINGS frame");

		let mut send = conn.open_uni(Default::default()).await?;
		settings.write(&mut send).await.map_err(super::Error::settings)?;

		Ok(send)
	}
}
