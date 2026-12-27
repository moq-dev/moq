//! `client publish`: dial a remote WHIP endpoint and push a MoQ broadcast
//! out as RTP.
//!
//! Mints an SDP offer with `sendonly` audio + video, POSTs it to the WHIP
//! resource URL, parses the returned answer, and hands the resulting
//! `str0m::Rtc` to the internal session driver running in egress mode. The
//! bitstream / RTP packetization is identical to the WHEP server path, so
//! most of the work lives in the crate-private egress source.

use str0m::{
	Candidate,
	format::Codec,
	media::{Direction, MediaKind},
};
use url::Url;

use crate::{
	Error, Result,
	client::{Client, PublishOptions},
	egress::EgressSource,
	sdp, session,
};

pub(crate) async fn dial(client: &Client, url: Url, source: moq_mux::Source, options: PublishOptions) -> Result<()> {
	let source = EgressSource::new(source).await?;
	let codecs = source.catalog_codecs();
	if codecs.is_empty() {
		return Err(Error::NoRenditions);
	}

	let socket = session::bind_udp(client.policy.clone())?;
	// Restrict to codecs the catalog can actually source so the remote
	// answer doesn't pick a codec we have no rendition for.
	let mut rtc = session::rtc_with_codecs(&codecs);
	for addr in socket.locals() {
		let cand = Candidate::host(*addr, "udp").map_err(Error::rtc)?;
		rtc.add_local_candidate(cand);
	}

	// Only advertise media kinds the catalog can source. str0m emits a rejected
	// m-line with no payload types when a kind has no enabled codecs, which is not
	// valid SDP and cannot be parsed by the WHIP server.
	let mut api = rtc.sdp_api();
	let mut mids = Vec::new();
	let stream = || Some(sdp::STREAM_ID.to_string());
	if codecs.iter().any(|codec| matches!(codec, Codec::Opus)) {
		mids.push(api.add_media(MediaKind::Audio, Direction::SendOnly, stream(), None, None));
	}
	if codecs
		.iter()
		.any(|codec| matches!(codec, Codec::H264 | Codec::H265 | Codec::Vp8 | Codec::Vp9 | Codec::Av1))
	{
		mids.push(api.add_media(MediaKind::Video, Direction::SendOnly, stream(), None, None));
	}
	let (offer, pending) = api.apply().ok_or(Error::NoSdpChanges)?;

	let res = client.exchange(&url, offer, options.bearer.as_ref()).await?;
	// A redirect can move the session. Only delete resources on the answering origin.
	let resource = res
		.headers()
		.get(reqwest::header::LOCATION)
		.and_then(|value| value.to_str().ok())
		.filter(|value| !value.trim().is_empty() && !value.trim_start().starts_with('#'))
		.and_then(|location| res.url().join(location).ok())
		.filter(|resource| resource.scheme() == res.url().scheme() && resource.origin() == res.url().origin());

	let (answer, password) = client.answer(res).await?;
	rtc.sdp_api().accept_answer(pending, answer).map_err(Error::rtc)?;
	log_connected(&url);

	let mut session = session::Session::egress(rtc, socket, source, false)?;
	session.set_peer_password(password);
	for mid in mids {
		session.open_media(mid)?;
	}
	session::end("whip client", session.run().await)?;

	// Some servers rely solely on the DTLS close_notify sent by the session.
	let Some(mut resource) = resource else {
		return Ok(());
	};
	// Neither the dialed URL's credentials nor the bearer may reach another origin.
	let dialed = resource.origin() == url.origin();
	if dialed {
		if resource.query().is_none() {
			resource.set_query(url.query());
		}
		// reqwest extracts URL userinfo into Authorization before sending the POST.
		if resource.username().is_empty() && resource.password().is_none() {
			resource.set_username(url.username()).expect("HTTP URL has a host");
			resource.set_password(url.password()).expect("HTTP URL has a host");
		}
	}

	client
		.delete(resource, options.bearer.as_ref().filter(|_| dialed))
		.await
}

pub(super) fn log_connected(url: &Url) {
	tracing::info!(origin = %url.origin().ascii_serialization(), "whip client connected");
}
