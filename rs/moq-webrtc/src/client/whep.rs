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

pub(super) async fn pull(client: &Client, pull: super::Pull<'_>) -> Result<()> {
	use moq_mux::catalog::Stream as _;

	let options = moq_net::origin::RouteOptions::hidden().with_identity(pull.identity, 0);
	let ingest = pull.ingest;
	// A budget of its own, so this publisher's newest groups never crowd out another's.
	let limited = (ingest.live_edges).map(|limit| pull.publisher.clone().with_live_edges(Some(limit)));
	let publisher = limited.as_ref().unwrap_or(pull.publisher);
	let route = publisher.route(&pull.broadcast, options)?;
	let sink = IngestSink::routed(route.clone(), ingest.catalog())?;
	let mut updates = sink.catalog.consume()?;
	let mut session = tokio::select! {
		biased;
		_ = ingest.stop.stopped() => return Ok(()),
		result = dial(client, pull.url, sink) => result?,
	};
	{
		// Some codecs need a frame before publishing their first rendition.
		let run = session.run();
		tokio::pin!(run);
		loop {
			tokio::select! {
				biased;
				_ = ingest.stop.stopped() => break,
				update = updates.next(), if !route.is_announced() => {
					update?.ok_or(Error::CatalogClosed)?;
					route.announce()?;
					tracing::info!(broadcast = %pull.broadcast, "publishing WHEP broadcast");
				}
				result = &mut run => {
					session::end("whep client", result)?;
					break;
				}
			}
		}
	}
	if route.is_announced() {
		session.finish_ingest(&ingest.stop, ingest.linger).await
	} else {
		session.finish()?;
		Ok(())
	}
}

pub(super) async fn dial(client: &Client, url: Url, sink: IngestSink) -> Result<session::Session> {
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
	let (answer, password) = client.answer(res).await?;
	rtc.sdp_api().accept_answer(pending, answer).map_err(Error::rtc)?;
	// The URL routinely carries the auth token in its query, or userinfo.
	tracing::info!(url = %moq_tokio::RedactedUrl::new(&url), "whep client connected");

	let mut session = session::Session::ingest(rtc, socket, Box::new(sink), false)?;
	session.set_peer_password(password);
	for mid in mids {
		session.open_media(mid)?;
	}
	Ok(session)
}
