use str0m::Candidate;
use str0m::change::{SdpAnswer, SdpPendingOffer};
use str0m::format::Codec;
use str0m::media::{Direction, MediaKind};

use super::*;

const SESSION: &str = "v=0\r\no=- 1 2 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\n";
const AUDIO: &str = "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\nc=IN IP4 0.0.0.0\r\na=mid:a\r\na=sendonly\r\na=rtcp-mux\r\na=rtpmap:111 opus/48000/2\r\n";
const CHANNEL: &str = "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\na=mid:dc\r\n";
const TEXT: &str = "m=text 9 UDP/TLS/RTP/SAVPF 98\r\nc=IN IP4 0.0.0.0\r\na=mid:t\r\n";
const ICE: &str = "a=ice-ufrag:abcd\r\na=ice-pwd:abcdefghijklmnopqrstuvwx\r\na=setup:actpass\r\n";
const FINGERPRINT: &str = "a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n";

/// An offer str0m makes of `media` beside `channel`, and what takes its answer.
fn offered(media: &[(MediaKind, Direction)], channel: bool) -> (str0m::Rtc, String, SdpPendingOffer) {
	let mut rtc = crate::session::rtc_config().build(kio::clock::now().into_std());
	let mut api = rtc.sdp_api();
	for (kind, direction) in media {
		api.add_media(*kind, *direction, None, None, None);
	}
	if channel {
		api.add_channel("chat".into());
	}
	let (offer, pending) = api.apply().unwrap();
	(rtc, offer.to_sdp_string(), pending)
}

/// Answer `offer` as the gateway does with one local candidate, requiring one section per offered
/// one (RFC 3264 section 6), in order, which accepts it where `accepted` says so. The BUNDLE group
/// is what is accepted, and its first section alone carries the candidates.
fn answer(offer: &str, lines: Lines, codecs: &[Codec], accepted: &[bool]) -> SdpAnswer {
	let parsed = parse_offer(offer, lines).unwrap();
	let mut rtc = crate::session::rtc_with_codecs(codecs);
	rtc.add_local_candidate(Candidate::host(([1, 1, 1, 1], 1000).into(), "udp").unwrap());
	let answer = render_answer(&rtc.sdp_api().accept_offer(parsed.sdp).unwrap(), &parsed.refused);

	let split = |sdp: &str| -> Vec<String> { sdp.split("\nm=").map(|section| format!("{section}\n")).collect() };
	let mid = |section: &str| {
		let mid = section.lines().find_map(|line| line.strip_prefix("a=mid:"));
		mid.unwrap().trim_end().to_string()
	};
	let (offered, answered) = (split(offer), split(&answer));
	assert_eq!(
		(offered.len(), answered.len()),
		(accepted.len() + 1, accepted.len() + 1),
		"{answer}"
	);
	let mut bundle = String::from("a=group:BUNDLE");
	for ((offered, answered), accepted) in offered.iter().zip(&answered).skip(1).zip(accepted) {
		let (kind, mid) = (offered.split(' ').next().unwrap(), mid(offered));
		let first = bundle.ends_with("BUNDLE");
		assert_eq!(answered.contains("a=candidate:"), *accepted && first, "{answer}");
		if *accepted {
			assert!(answered.starts_with(&format!("{kind} 9 ")), "{answer}");
			assert!(answered.contains(&format!("\r\na=mid:{mid}\r\n")), "{answer}");
			bundle += &format!(" {mid}");
			continue;
		}
		// str0m writes a line it rejects itself in full, but the gateway only what SDP requires.
		let rest = match kind {
			"application" => format!("UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\na=mid:{mid}\r\n"),
			"text" => format!("UDP/TLS/RTP/SAVPF 0\r\nc=IN IP4 0.0.0.0\r\na=mid:{mid}\r\na=inactive\r\n"),
			_ => "UDP/TLS/RTP/SAVPF 0\r\n".to_string(),
		};
		assert!(answered.starts_with(&format!("{kind} 0 {rest}")), "{answer}");
		assert!(answered.contains(&format!("\r\na=mid:{mid}\r\n")), "{answer}");
	}
	assert!(answered[0].contains(&format!("{bundle}\r\n")), "{answer}");
	SdpAnswer::from_sdp_string(&answer).unwrap()
}

/// What the gateway carries is accepted beside what it does not, and the offerer takes that answer:
/// a data channel, audio a broadcast can't egress, and a play's surplus lines, which would multiply
/// a viewer's work, while an ingest keeps every line as a rendition.
#[test]
fn an_offer_is_answered_section_for_section() {
	use Direction::{RecvOnly, SendOnly};
	use MediaKind::{Audio, Video};

	let repeated = [Video, Audio, Video, Audio, Video].map(|kind| (kind, RecvOnly));
	let both = [Codec::Opus, Codec::Vp8];
	for (media, channel, lines, codecs, accepted) in [
		(
			&[(Audio, SendOnly)][..],
			true,
			Lines::Every,
			&[Codec::Opus][..],
			&[true, false][..],
		),
		(
			&[(Audio, RecvOnly), (Video, RecvOnly)],
			false,
			Lines::Every,
			&[Codec::Vp8],
			&[false, true],
		),
		(
			&repeated,
			false,
			Lines::FirstOfKind,
			&both,
			&[true, true, false, false, false],
		),
		(&repeated, false, Lines::Every, &both, &[true; 5]),
	] {
		let (mut offerer, offer, pending) = offered(media, channel);
		let answer = answer(&offer, lines, codecs, accepted);
		offerer.sdp_api().accept_answer(pending, answer).unwrap();
	}
}

/// A refused section, a data channel or a kind the gateway carries no media for, may come first,
/// or carry the transport of the group it tags for the bundle-only media, last in the offer and
/// without the line break str0m reads its last line without too.
#[test]
fn a_refused_section_lends_the_media_its_transport() {
	let bundled = AUDIO.replace("audio 9", "audio 0") + "a=bundle-only\r\n";
	let transport = format!("{ICE}{FINGERPRINT}a=candidate:1 1 udp 1 2.2.2.2 2000 typ host\r\n");
	for (offer, accepted) in [
		// LF line endings, as some clients send, survive the refusal.
		(
			format!("{SESSION}a=group:BUNDLE dc a\r\n{CHANNEL}a=sctp-port:5000\r\n{AUDIO}{transport}")
				.replace("\r\n", "\n"),
			[false, true],
		),
		(
			format!("{SESSION}a=group:BUNDLE dc a\r\n{CHANNEL}{transport}a=sctp-port:5000\r\n{bundled}"),
			[false, true],
		),
		(
			format!("{SESSION}a=group:BUNDLE t a\r\n{TEXT}{transport}{AUDIO}"),
			[false, true],
		),
		(
			format!("{SESSION}a=group:BUNDLE a t\r\n{bundled}{TEXT}{transport}a=end-of-candidates"),
			[true, false],
		),
	] {
		for lines in [Lines::Every, Lines::FirstOfKind] {
			answer(&offer, lines, &[Codec::Opus], &accepted);
		}
	}
}

/// An offer is refused where str0m would stop reading it, whose answer would drop what follows or
/// set a session up without its transport, and where the answer could not match it section for
/// section: a refused section with no mid, protocol, or data channel format for its rejected answer
/// to name, or no audio or video section at all.
#[test]
fn an_offer_the_answer_cannot_match_is_refused() {
	let audio = format!("{SESSION}a=ice-ufrag:u\r\na=ice-pwd:p\r\n{AUDIO}");
	let unnamed = AUDIO.replace("a=mid:a\r\n", "");
	let whole = format!("{audio}{ICE}{FINGERPRINT}");
	for (offer, every, first) in [
		(audio.clone(), true, true),
		// A WHEP offer's surplus line is refused, so it needs a mid of its own.
		(format!("{audio}{}", AUDIO.replace("mid:a", "mid:b")), true, true),
		(format!("{audio}{unnamed}"), false, false),
		// Trailing line breaks lose nothing, and the last line may end the offer without one, but a
		// bare CR ends no line, so str0m would drop the fingerprint before it.
		(format!("{whole}\r\n\r\n"), true, true),
		(whole.trim_end().to_string(), true, true),
		(whole.trim_end_matches('\n').to_string(), false, false),
		(format!("{audio}{ICE}\r\n{FINGERPRINT}"), false, false),
		(format!("{audio}m=video\r\n"), false, false),
		(SESSION.to_string(), false, false),
		(format!("{SESSION}{TEXT}"), false, false),
		(format!("{SESSION}{CHANNEL}"), false, false),
		(format!("{audio}{}", TEXT.replace("a=mid:t\r\n", "")), false, false),
		(format!("{audio}{}", TEXT.replace("a=mid:t", "a=mid:")), false, false),
		(
			format!("{audio}{}", TEXT.replace(" UDP/TLS/RTP/SAVPF 98", "")),
			false,
			false,
		),
		(
			format!("{audio}{}", CHANNEL.replace(" webrtc-datachannel", "")),
			false,
			false,
		),
	] {
		assert_eq!(parse_offer(&offer, Lines::Every).is_ok(), every, "{offer:?}");
		assert_eq!(parse_offer(&offer, Lines::FirstOfKind).is_ok(), first, "{offer:?}");
	}
}

/// An offer gives the password its offerer signs ICE answers with, even from a refused
/// section, and from where str0m takes the transport: the BUNDLE group's first section,
/// with the session's lines filling in.
#[test]
fn an_offer_gives_its_ice_password() {
	let creds = str0m::IceCreds::new();
	let mut offerer = crate::session::rtc_config()
		.set_local_ice_credentials(creds.clone())
		.build(kio::clock::now().into_std());
	let mut api = offerer.sdp_api();
	api.add_channel("chat".into());
	api.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
	let offer = api.apply().unwrap().0.to_sdp_string();

	let audio = AUDIO.replace("a=mid:a\r\n", "a=setup:actpass\r\n") + FINGERPRINT;
	let inherited = format!("{SESSION}a=ice-pwd:session\r\n{audio}a=mid:0\r\na=ice-ufrag:own\r\n");
	let bundled = format!(
		"{SESSION}a=group:BUNDLE 1 0\r\n{audio}a=mid:0\r\na=ice-ufrag:a\r\na=ice-pwd:first\r\n{audio}a=mid:1\r\na=ice-ufrag:b\r\na=ice-pwd:bundled\r\n"
	);
	for (offer, password) in [
		(&offer, creds.pass.as_str()),
		(&inherited, "session"),
		(&bundled, "bundled"),
	] {
		let parsed = parse_offer(offer, Lines::Every).unwrap();
		assert_eq!(parsed.password, password, "{offer}");
	}
	let unmatched = "v=0\r\na=ice-ufrag:u\r\na=ice-pwd:session\r\na=group:BUNDLE none\r\nm=audio 9\r\na=mid:0\r\n";
	assert_eq!(ice_password(unmatched), Some("session"));
}

/// An offer has at most as many media sections as a catalog lists renditions, counting ones
/// the answer refuses, such as a data channel.
#[test]
fn an_offer_with_257_media_sections_is_refused() {
	let limits = include_str!("../../../hang/fixtures/catalog-limits.json");
	assert!(limits.contains(&format!("\"renditions\": {MAX_SECTIONS}\n")));

	let parse = |count| {
		let (_, offer, _) = offered(&vec![(MediaKind::Audio, Direction::SendOnly); count], true);
		parse_offer(&offer, Lines::Every)
	};
	assert_eq!(parse(255).unwrap().sdp.media_lines.len(), 255);
	let refused = parse(256).err().unwrap();
	assert!(matches!(refused, Error::InvalidSdp(_)), "{refused:?}");
}

/// Media sections and candidate lines are counted before anything parses the offer, so this one,
/// which would not parse, is refused for its size.
#[test]
fn an_oversized_offer_is_refused_unparsed() {
	let refused = |body: String| match parse_offer(&body, Lines::FirstOfKind) {
		Err(Error::InvalidSdp(err)) => err,
		result => panic!("{:?}", result.err()),
	};
	for section in ["m=application\r\n", "m=text\n", "m=audio\r\n"] {
		assert!(refused(section.repeat(MAX_SECTIONS + 1)).contains("media sections"));
		assert!(!refused(section.repeat(MAX_SECTIONS)).contains("media sections"));
	}
	let line = "a=candidate:nonsense\r\n";
	assert!(refused(line.repeat(MAX_CANDIDATE_LINES + 1)).contains("candidate lines"));
	assert!(!refused(line.repeat(MAX_CANDIDATE_LINES)).contains("candidate lines"));
}

/// The server is ICE-lite, and two such agents would each wait for the other.
#[test]
fn an_ice_lite_offer_is_refused() {
	let mut rtc = crate::session::rtc_config()
		.set_ice_lite(true)
		.build(kio::clock::now().into_std());
	let mut api = rtc.sdp_api();
	api.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
	let offer = api.apply().unwrap().0.to_sdp_string();
	assert!(offer.contains("a=ice-lite\r\n"));
	let refused = parse_offer(&offer, Lines::Every).err().unwrap();
	assert!(matches!(refused, Error::InvalidSdp(_)), "{refused:?}");
	assert!(parse_offer(&offer.replace("a=ice-lite\r\n", ""), Lines::Every).is_ok());
}

/// An offer has at most as many candidates as an ICE agent checks pairs, and one repeated in
/// each section, as a browser that may not get a BUNDLE writes them, counts once.
#[test]
fn an_offer_with_101_candidates_is_refused() {
	let (_, offer, _) = offered(&[(MediaKind::Audio, Direction::SendOnly); 2], false);
	let parse = |count: u16| {
		let candidates: String = (0..count)
			.map(|n| format!("a=candidate:{n} 1 udp 1 1.1.1.1 {} typ host\r\n", 1000 + n))
			.collect();
		let offer = offer.replace("a=mid:", &format!("{candidates}a=mid:"));
		assert_eq!(offer.matches("a=candidate:").count(), 2 * usize::from(count));
		parse_offer(&offer, Lines::Every)
	};
	assert_eq!(parse(100).unwrap().sdp.media_lines[1].ice_candidates().count(), 100);
	let refused = parse(101).err().unwrap();
	assert!(matches!(refused, Error::InvalidSdp(_)), "{refused:?}");
}

/// A body near the request limit of transport lines and data channels stays linear:
/// each key and mid is checked against a set decided once, not rescanned per line.
/// With only data channels left, no BUNDLE group is either.
#[test]
fn a_flood_of_refused_transport_stays_linear() {
	const LINES: usize = 100_000;
	let mut offer = format!("{SESSION}a=group:BUNDLE dc");
	for mid in 0..LINES {
		offer.push_str(&format!(" {mid}"));
	}
	offer.push_str(&format!("\r\n{CHANNEL}"));
	offer.push_str(&"a=ice-ufrag:u\r\n".repeat(LINES));
	offer.push_str(&"a=setup:actpass\r\n".repeat(LINES));
	for n in 0..LINES {
		offer.push_str(&format!("a=candidate:{n} 1 udp 1 1.1.1.1 1000 typ host\r\n"));
	}
	for mid in 0..LINES {
		offer.push_str(&format!(
			"m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=mid:{mid}\r\n"
		));
	}

	// Quadratic work here takes ~10^10 comparisons, past nextest's timeout.
	let (body, refused) = refuse(&offer, Lines::Every).unwrap();
	assert_eq!(refused.sections.len(), LINES + 1);
	assert_eq!(body.matches("a=ice-ufrag:").count(), 1);
	assert_eq!(body.matches("a=setup:").count(), 1);
	assert_eq!(body.matches("a=candidate:").count(), LINES);
	assert!(!body.contains("a=group:BUNDLE"));
}

#[test]
fn a_capped_answer_bounds_each_accepted_media_section() {
	let section = |media: &str, mid: u8| format!("m={media}\r\nc=IN IP4 0.0.0.0\r\na=mid:{mid}\r\n");
	let audio = section("audio 9 UDP/TLS/RTP/SAVPF 111", 0);
	let rejected =
		section("video 0 UDP/TLS/RTP/SAVPF 0", 1) + &section("application 0 UDP/DTLS/SCTP webrtc-datachannel", 2);
	let video = section("video 9 UDP/TLS/RTP/SAVPF 96", 3);
	let bounded = |section: &str| section.replace("a=mid", "b=TIAS:2500000\r\na=mid");
	assert_eq!(
		cap_answer(
			&format!("{SESSION}{audio}{rejected}{video}"),
			moq_net::bandwidth::Rate::from_kbps(2_500)
		),
		format!("{SESSION}{}{rejected}{}", bounded(&audio), bounded(&video)),
	);
}

/// str0m writes a rejected line without the format SDP requires; every other line is left alone.
#[test]
fn a_rejected_line_with_no_format_gets_a_placeholder() {
	let rejected = "m=audio 0 UDP/TLS/RTP/SAVPF 0";
	let video = "m=video 9 UDP/TLS/RTP/SAVPF 96 97";
	for (line, expected) in [
		("m=audio 0 UDP/TLS/RTP/SAVPF ", rejected),
		("m=audio 0 UDP/TLS/RTP/SAVPF", rejected),
		(video, video),
		("a=ice-ufrag:abcd", "a=ice-ufrag:abcd"),
	] {
		assert_eq!(ensure_media_format(line), expected);
	}
}
