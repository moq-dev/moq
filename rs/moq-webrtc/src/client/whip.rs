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
	change::SdpAnswer,
	format::Codec,
	media::{Direction, MediaKind},
};
use url::Url;

use crate::{Error, Result, client::Client, egress::EgressSource, session};

pub(crate) async fn dial(client: &Client, url: Url, source: moq_mux::Source) -> Result<()> {
	let source = EgressSource::new(source).await?;
	let codecs = source.catalog_codecs();
	if codecs.is_empty() {
		return Err(Error::NoRenditions);
	}

	let socket = session::bind_udp().await?;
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
	if codecs.iter().any(|codec| matches!(codec, Codec::Opus)) {
		mids.push(api.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None));
	}
	if codecs
		.iter()
		.any(|codec| matches!(codec, Codec::H264 | Codec::H265 | Codec::Vp8 | Codec::Vp9 | Codec::Av1))
	{
		mids.push(api.add_media(MediaKind::Video, Direction::SendOnly, None, None, None));
	}
	let (offer, pending) = api.apply().ok_or(Error::NoSdpChanges)?;

	let res = client
		.http()
		.post(url.clone())
		.header(reqwest::header::CONTENT_TYPE, "application/sdp")
		.header(reqwest::header::ACCEPT, "application/sdp")
		.body(offer.to_sdp_string())
		.send()
		.await
		.map_err(crate::Error::http)?;

	if !res.status().is_success() {
		return Err(Error::HttpStatus(res.status().as_u16()));
	}

	// A redirect can move the session. Only delete resources on the answering origin.
	let resource = res
		.headers()
		.get(reqwest::header::LOCATION)
		.and_then(|value| value.to_str().ok())
		.filter(|value| !value.trim().is_empty() && !value.trim_start().starts_with('#'))
		.and_then(|location| res.url().join(location).ok())
		.filter(|resource| resource.scheme() == res.url().scheme() && resource.origin() == res.url().origin());

	let body = res.text().await.map_err(crate::Error::http)?;
	let answer = SdpAnswer::from_sdp_string(&body).map_err(|err| Error::InvalidSdp(err.to_string()))?;

	rtc.sdp_api().accept_answer(pending, answer).map_err(Error::rtc)?;
	// The URL routinely carries the auth token in its query, or userinfo.
	tracing::info!(url = %moq_tokio::RedactedUrl::new(&url), "whip client connected");

	let mut session = session::Session::egress(rtc, socket, source, false)?;
	for mid in mids {
		session.open_media(mid)?;
	}
	session::end("whip client", session.run().await)?;

	// Some servers rely solely on the DTLS close_notify sent by the session.
	let Some(mut resource) = resource else {
		return Ok(());
	};
	if resource.origin() == url.origin() {
		if resource.query().is_none() {
			resource.set_query(url.query());
		}
		// reqwest extracts URL userinfo into Authorization before sending the POST.
		if resource.username().is_empty() && resource.password().is_none() {
			resource.set_username(url.username()).expect("HTTP URL has a host");
			resource.set_password(url.password()).expect("HTTP URL has a host");
		}
	}

	// Do not follow a redirect that could replay the DELETE against another origin.
	let res = reqwest::Client::builder()
		.redirect(reqwest::redirect::Policy::none())
		.build()
		.map_err(Error::http)?
		.delete(resource)
		.send()
		.await
		.map_err(Error::http)?;
	// The peer may already have released the resource on close_notify.
	if !res.status().is_success() && res.status() != reqwest::StatusCode::NOT_FOUND {
		return Err(Error::HttpStatus(res.status().as_u16()));
	}
	Ok(())
}
