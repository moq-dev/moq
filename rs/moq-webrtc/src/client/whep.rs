//! `client pull`: dial a remote WHEP endpoint, ingest RTP into a
//! local moq-net broadcast.
//!
//! Mints an SDP offer with `recvonly` audio and video, POSTs it to the
//! WHEP resource URL with `Content-Type: application/sdp`, parses the
//! returned answer, then hands the resulting `str0m::Rtc` to the internal
//! session driver in ingest mode (the same sink the WHIP server uses).

use str0m::{
	Candidate,
	media::{Direction, MediaKind},
};
use url::Url;

use crate::{Error, Result, client::Client, ingest::IngestSink, session};

pub(crate) async fn dial(
	client: &Client,
	url: Url,
	broadcast: moq_net::broadcast::Producer,
	catalog: moq_mux::catalog::Producer,
) -> Result<()> {
	let sink = Box::new(IngestSink::new(broadcast, catalog));

	let socket = session::bind_udp(client.policy.clone()).await?;
	let mut rtc = session::rtc_config().build(kio::clock::now().into_std());
	for addr in socket.locals() {
		let cand = Candidate::host(*addr, "udp").map_err(Error::rtc)?;
		rtc.add_local_candidate(cand);
	}

	// Ask for both audio and video, recvonly. The remote answer can decline
	// either by signaling inactive on that m-line.
	let mut api = rtc.sdp_api();
	let mids = [
		api.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None),
		api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None),
	];
	let (offer, pending) = api.apply().ok_or(Error::NoSdpChanges)?;

	let res = client.exchange(&url, offer).await?;
	let answer = client.answer(res).await?;
	rtc.sdp_api().accept_answer(pending, answer).map_err(Error::rtc)?;
	// The URL routinely carries the auth token in its query, or userinfo.
	tracing::info!(url = %moq_tokio::RedactedUrl::new(&url), "whep client connected");

	let mut session = session::Session::ingest(rtc, socket, sink, false)?;
	for mid in mids {
		session.open_media(mid)?;
	}
	session::end("whep client", session.run().await)?;
	session.finish()?;
	Ok(())
}
