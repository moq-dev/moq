use futures::try_join;
use tokio::io::AsyncReadExt;

use super::session::Sorter;

/// Our control stream, held so it stays open until dropped. The [`Sorter`] holds the peer's.
pub struct Settings(crate::quic::driver::send::Stream);

impl Settings {
	/// Our control stream, which a close must leave open.
	pub(crate) fn control(&self) -> &crate::quic::driver::send::Stream {
		&self.0
	}

	// Establish the H3 connection.
	pub async fn connect(conn: &crate::quic::driver::connection::Connection) -> Result<(Self, Sorter), super::Error> {
		let recv = Self::accept(conn);
		let send = Self::open(conn);

		// Run both tasks concurrently until one errors or they both complete.
		let (send, sorter) = try_join!(send, recv)?;
		Ok((Self(send), sorter))
	}

	/// Find the peer's control stream and read its SETTINGS.
	///
	/// It stays with the sorter, as do the streams that arrive ahead of it, for the session to
	/// take over.
	async fn accept(conn: &crate::quic::driver::connection::Connection) -> Result<Sorter, super::Error> {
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

		sorter.keep_control(recv);
		Ok(sorter)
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
