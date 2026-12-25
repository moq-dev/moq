//! SRT client (dial-out): connect to a remote SRT listener and bridge it to MoQ.
//!
//! The mirror of the crate's listener: where that binds a listener and accepts
//! callers, this *dials* a remote `srt://host:port` as an SRT caller and bridges
//! MPEG-TS in one of two directions, selected by the stream-id `m=` mode it sends:
//!
//! - **[`Client::publish`] (push / restream)**: call with `m=publish`, read a MoQ
//!   broadcast from an origin, re-mux it to MPEG-TS with [`moq_mux`], and send it
//!   to the remote listener. This restreams MoQ out to a remote SRT ingest.
//! - **[`Client::pull`] (ingest)**: call with `m=request`, receive the remote's
//!   MPEG-TS, demux it with [`moq_mux`], and publish the result into an origin as
//!   an ordinary MoQ broadcast. This ingests a remote SRT source.
//!
//! It reuses the same MPEG-TS <-> moq bridge and the server's
//! per-frame pacing; only the SRT caller transport is new. The `m=` mode we *send*
//! is the remote's view (it publishes to us on `m=request`, receives from us on
//! `m=publish`), the inverse of the local direction: a local pull asks the remote
//! to send (`m=request`), a local push tells the remote to receive (`m=publish`).

use std::net::SocketAddr;
use std::time::Duration;

use kodecs_srt::{Dial, MediaDirection, StreamId};

use crate::server::{options, serve_publish, serve_subscribe};
use crate::srt::Connection;
use crate::ts::Join;
use crate::{Config, Encryption, Export, Import, Result};

/// An SRT caller that can publish a MoQ broadcast or pull a remote stream.
#[derive(Debug, Clone)]
pub struct Client {
	/// The remote SRT listener to call.
	addr: SocketAddr,
	/// The resource to request, sent as the stream id's `r=` value.
	resource: String,
	/// The stream id [`publish`](Self::publish) sends.
	publish: StreamId,
	/// The stream id [`pull`](Self::pull) sends.
	request: StreamId,
	/// The latency to request when dialing.
	latency: Duration,
	/// Where the caller's socket binds.
	network: crate::srt::Network,
}

impl Client {
	/// Dial `addr` for `resource`, sent as the stream id's `r=` value, as `config` says.
	///
	/// Fails with [`Error::InvalidResource`](crate::Error::InvalidResource) if `resource`
	/// contains `,` or `=`, which delimit the stream id, or makes a stream id longer than
	/// SRT's 512 bytes.
	pub fn new(addr: SocketAddr, resource: impl Into<String>, config: Config) -> Result<Self> {
		let resource = resource.into();
		if resource.contains([',', '=']) {
			return Err(crate::Error::InvalidResource(resource));
		}
		let stream_id = |mode: Mode| StreamId::try_from(format!("#!::r={resource},m={}", mode.as_str())).ok();
		let (Some(publish), Some(request)) = (stream_id(Mode::Publish), stream_id(Mode::Request)) else {
			return Err(crate::Error::InvalidResource(resource));
		};
		let (latency, network) = config.into_parts();
		Ok(Self {
			addr,
			resource,
			publish,
			request,
			latency,
			network,
		})
	}

	/// Push the [`Export`]'s broadcast out to the remote as MPEG-TS until the broadcast ends.
	///
	/// Unlike [`Played::serve`](crate::Played::serve), this also pushes a broadcast that already
	/// finished, while its publisher still serves it.
	pub async fn publish(&self, export: Export<'_>) -> Result<()> {
		let encryption = export.encryption()?;
		let socket = self.call(Mode::Publish, encryption.as_ref()).await?;
		serve_subscribe(socket, self.addr, export, Join::Any).await
	}

	/// Pull a remote MPEG-TS stream into the [`Import`]'s broadcast, published as its ingest
	/// says, until the remote ends.
	///
	/// The finished broadcast then stays up for the ingest's [linger](moq_mux::Ingest::linger),
	/// as [`Publish::accept`](crate::Publish::accept) describes, and the future resolves after that.
	pub async fn pull(&self, import: Import<'_>) -> Result<()> {
		import.selection()?;
		let encryption = import.encryption()?;
		let socket = tokio::select! {
			biased;
			() = import.ingest.stop.stopped() => return Ok(()),
			result = self.call(Mode::Request, encryption.as_ref()) => result?,
		};
		serve_publish(socket, self.addr, import).await
	}

	/// Call the remote, encrypting with `encryption` when there is one.
	pub(crate) async fn call(&self, mode: Mode, encryption: Option<&Encryption>) -> Result<Connection> {
		let (stream_id, direction) = match mode {
			Mode::Publish => (&self.publish, MediaDirection::Send),
			Mode::Request => (&self.request, MediaDirection::Receive),
		};
		let dial = Dial {
			remote: self.addr,
			local: None,
			stream_id: Some(stream_id.clone()),
			encryption: encryption.map(|encryption| encryption.toward(direction)),
		};
		let socket = crate::srt::call(&self.network, dial, options(self.latency)?).await?;
		let negotiated = socket.negotiated();
		tracing::info!(
			addr = %self.addr,
			resource = %self.resource,
			mode = mode.as_str(),
			encrypted = encryption.is_some(),
			key_size = encryption.map(|encryption| encryption.key_size.as_str()),
			send_latency = ?negotiated.peer_latency(),
			recv_latency = ?negotiated.latency(),
			"SRT caller connected",
		);
		Ok(socket)
	}
}

/// The SRT stream-id `m=` mode sent to the remote, i.e. the remote's role.
#[derive(Clone, Copy)]
pub(crate) enum Mode {
	/// `m=publish`: the remote receives media from us (a local push).
	Publish,
	/// `m=request`: the remote sends media to us (a local pull).
	Request,
}

impl Mode {
	fn as_str(self) -> &'static str {
		match self {
			Mode::Publish => "publish",
			Mode::Request => "request",
		}
	}
}

#[cfg(test)]
mod libsrt;

#[cfg(test)]
mod test;
