//! SDP plumbing.
//!
//! WHIP/WHEP both shovel SDP between a peer and str0m as `application/sdp`
//! request/response bodies. On top of str0m's offer/answer parse/serialize this
//! refuses data channels, other kinds it carries no media for, and surplus media lines, and
//! repairs the answer's text where str0m's falls short.

use std::{borrow::Cow, collections::HashSet};

use str0m::Candidate;

use crate::{Error, Result};

/// An offer's sections the gateway refuses, each answered rejected beside str0m's answer.
///
/// str0m has no setting that refuses a section: it accepts an offered `m=application`
/// section and runs SCTP that nobody reads, gives every media line its own send buffer,
/// and leaves a kind it does not know, such as `m=text`, out of its answer, which a
/// browser then refuses whole for missing a section (RFC 3264 section 6). So
/// [`parse_offer`] takes those sections out before str0m sees the offer, and
/// [`render_answer`] puts each back at its index, with port 0 and out of the BUNDLE
/// group.
#[derive(Debug, Default)]
pub struct Refused {
	/// Each refused section's index among the offer's media sections, in order, and
	/// its rejected answer.
	sections: Vec<(usize, String)>,
}

/// Which of an offer's audio and video sections the answer accepts.
#[derive(Clone, Copy, Debug)]
pub enum Lines {
	/// Every one: an ingest publishes each line as a rendition of its own.
	Every,
	/// The first of each kind: an egress serves one rendition per kind, so another line
	/// would only repeat a viewer's subscription, packetization, and encryption.
	FirstOfKind,
}

/// An offer as str0m takes it, and what the gateway needs from it beside str0m.
pub struct Offer {
	pub sdp: str0m::change::SdpOffer,
	pub refused: Refused,
	/// The offerer's ICE password, which str0m keeps to itself.
	pub password: String,
}

/// The most media sections an offer may carry, refused ones included. An ingest publishes each one it
/// accepts as a catalog rendition, and readers refuse a catalog with more.
const MAX_SECTIONS: usize = 256;

/// The most distinct ICE candidates a description may carry: RFC 8445 section 6.1.2.5 has an agent
/// check at most 100 candidate pairs by default, as str0m does, so more could never all be tried.
const MAX_CANDIDATES: usize = 100;

/// The most `a=candidate:` lines an offer may carry. An offerer that does not bundle repeats its
/// candidates in each section, so this allows more lines than [`MAX_CANDIDATES`].
const MAX_CANDIDATE_LINES: usize = 4 * MAX_CANDIDATES;

/// Parse an `application/sdp` body as an offer, setting aside every section that is not
/// audio or video and any media section `lines` refuses. An offer with more than [`MAX_SECTIONS`]
/// or [`MAX_CANDIDATE_LINES`] is refused before anything parses it, and one with more than
/// [`MAX_CANDIDATES`] or from an ICE-lite agent after. The gateway is one itself, and two could
/// never connect, since neither starts.
pub fn parse_offer(body: &str, lines: Lines) -> Result<Offer> {
	let (mut sections, mut candidates) = (0, 0);
	for line in body.split('\n') {
		sections += usize::from(line.starts_with("m="));
		candidates += usize::from(line.starts_with("a=candidate:"));
	}
	if sections > MAX_SECTIONS {
		return Err(Error::InvalidSdp(format!(
			"the offer has more than {MAX_SECTIONS} media sections"
		)));
	}
	if candidates > MAX_CANDIDATE_LINES {
		return Err(Error::InvalidSdp(format!(
			"the offer has more than {MAX_CANDIDATE_LINES} ICE candidate lines"
		)));
	}
	let (body, refused) = refuse(body, lines)?;
	let offered = sections.saturating_sub(refused.sections.len());
	// Nothing left to negotiate, which str0m refuses only once a session is set up.
	if offered == 0 {
		return Err(Error::InvalidSdp("the offer has no audio or video section".into()));
	}
	if offered > MAX_SECTIONS {
		return Err(Error::InvalidSdp(format!(
			"the offer has more than {MAX_SECTIONS} audio and video sections"
		)));
	}
	let sdp = read_whole(&body, offered).map_err(Error::InvalidSdp)?;
	if sdp.session.ice_lite() {
		return Err(Error::InvalidSdp(
			"the offer is from an ICE-lite agent, as this server is".into(),
		));
	}
	check_candidates((sdp.session.ice_candidates()).chain(sdp.media_lines.iter().flat_map(|m| m.ice_candidates())))?;
	let password = ice_password(&body)
		.ok_or_else(|| Error::InvalidSdp("the offer has no ICE credentials".into()))?
		.to_string();
	Ok(Offer { sdp, refused, password })
}

/// Refuse a description with more than [`MAX_CANDIDATES`]. One repeated in several sections
/// counts once, as str0m adds it once.
pub(crate) fn check_candidates<'a>(candidates: impl Iterator<Item = &'a Candidate>) -> Result<()> {
	if candidates.collect::<HashSet<_>>().len() > MAX_CANDIDATES {
		return Err(Error::InvalidSdp(format!(
			"the description has more than {MAX_CANDIDATES} ICE candidates"
		)));
	}
	Ok(())
}

/// The ICE password `sdp` gives, resolved as str0m resolves it: from the first section
/// of the BUNDLE group (any section without one) whose ufrag and password are each its
/// own or the session's, or else the session's.
pub(crate) fn ice_password(sdp: &str) -> Option<&str> {
	let (session, sections) = split_sections(sdp, "\n");
	fn find<'a>(lines: &[&'a str], key: &str) -> Option<&'a str> {
		lines.iter().find_map(|line| line.trim_end().strip_prefix(key))
	}
	let (ufrag, password) = (find(&session, "a=ice-ufrag:"), find(&session, "a=ice-pwd:"));
	let first = find(&session, "a=group:BUNDLE").and_then(|group| group.split_whitespace().next());
	sections
		.iter()
		.filter(|section| first.is_none_or(|first| find(section, "a=mid:") == Some(first)))
		.find_map(|section| {
			find(section, "a=ice-ufrag:").or(ufrag)?;
			find(section, "a=ice-pwd:").or(password)
		})
		.or_else(|| ufrag.and(password))
}

/// Parse SDP text that must hold `sections` media sections, read to its end.
///
/// str0m reads the longest prefix that parses and drops the rest, even inside the last section,
/// so an offer it stopped short in would be answered without what it dropped (RFC 3264 section
/// 6), or set up without its transport. A section appended after the text is read only when all
/// of it is, and is taken off again; line breaks at the end lose nothing.
pub(crate) fn read_whole(sdp: &str, sections: usize) -> std::result::Result<str0m::change::SdpOffer, String> {
	let mut text = sdp;
	while let Some(rest) = text.strip_suffix('\n') {
		text = rest.strip_suffix('\r').unwrap_or(rest);
	}
	let read =
		str0m::change::SdpOffer::from_sdp_string(&format!("{text}\r\n{READ_TO_END}")).map_err(|err| err.to_string())?;
	if read.media_lines.len() != sections + 1 {
		return Err(format!(
			"the description does not parse past media section {}",
			read.media_lines.len().min(sections)
		));
	}
	let mut whole = (*read).clone();
	whole.media_lines.pop();
	Ok(whole.into())
}

/// A section [`read_whole`] appends to SDP text to learn whether str0m reads all of it.
const READ_TO_END: &str = "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\na=mid:end\r\n";

/// The attributes of the transport a BUNDLE group shares. A max-bundle offer can carry
/// them only on the group's first section, which may be a data channel.
const TRANSPORT: [&str; 7] = [
	"a=ice-ufrag:",
	"a=ice-pwd:",
	"a=ice-options:",
	"a=fingerprint:",
	"a=setup:",
	"a=candidate:",
	"a=end-of-candidates",
];

/// Split SDP text into its session lines and each media section's lines, every line
/// keeping its own ending.
fn split_sections<'a>(sdp: &'a str, ending: &str) -> (Vec<&'a str>, Vec<Vec<&'a str>>) {
	let mut session = Vec::new();
	let mut sections: Vec<Vec<&str>> = Vec::new();
	for line in sdp.split_inclusive(ending) {
		if line.starts_with("m=") {
			sections.push(vec![line]);
		} else if let Some(section) = sections.last_mut() {
			section.push(line);
		} else {
			session.push(line);
		}
	}
	(session, sections)
}

/// The port of a section's `m=<media> <port> ...` line.
fn port<'a>(section: &[&'a str]) -> Option<&'a str> {
	section.first()?.split_whitespace().nth(1)
}

/// Take each section that is not audio or video out of an offer, and each audio or video
/// section `lines` refuses, with its mid out of the BUNDLE group.
///
/// A refused section in the group keeps its share of the group's transport: each
/// attribute no other section or the session carries moves to the session, as do its
/// candidates, which str0m reads from either.
///
/// A refused section without a mid, protocol, or (for a data channel) format is an error, as
/// str0m makes it for a section it reads: its rejected answer could not name them, and an
/// offerer refuses an answer that does not.
fn refuse(offer: &str, lines: Lines) -> Result<(Cow<'_, str>, Refused)> {
	let mut refused = Refused::default();
	let surplus = match lines {
		Lines::Every => false,
		Lines::FirstOfKind => offer.matches("m=audio").nth(1).is_some() || offer.matches("m=video").nth(1).is_some(),
	};
	let other = offer
		.split('\n')
		.filter(|line| line.starts_with("m="))
		.any(|line| !matches!(line.split_whitespace().next(), Some("m=audio" | "m=video")));
	if !surplus && !other {
		return Ok((Cow::Borrowed(offer), refused));
	}

	// The offer's CRLF or LF survives.
	let (session, sections) = split_sections(offer, "\n");
	let group: HashSet<&str> = session
		.iter()
		.find_map(|line| line.trim_end().strip_prefix("a=group:BUNDLE"))
		.map(|group| group.split_whitespace().collect())
		.unwrap_or_default();

	let mut kept = Vec::new();
	let mut mids = HashSet::new();
	let mut transport = Vec::new();
	let (mut audio, mut video) = (false, false);
	for (index, section) in sections.into_iter().enumerate() {
		let mut tokens = section[0].split_whitespace();
		let media = tokens.next().unwrap_or_default();
		// A disabled (port 0) section counts too: a max-bundle offer disables every section
		// but its first, marking them bundle-only, and str0m still accepts them.
		let seen = match media {
			"m=audio" => Some(&mut audio),
			"m=video" => Some(&mut video),
			_ => None,
		};
		let keep = match seen {
			Some(seen) => matches!(lines, Lines::Every) || !std::mem::replace(seen, true),
			None => false,
		};
		if keep {
			kept.push(section);
			continue;
		}
		// m=<media> <port> <proto> <fmt>...; the answer echoes the media and proto. A data
		// channel echoes its formats, and a media line takes the placeholder static payload
		// [`render_answer`] gives one str0m rejects, since a dynamic one needs its `a=rtpmap`.
		let (Some(_port), Some(proto)) = (tokens.next(), tokens.next()) else {
			return Err(Error::InvalidSdp(format!("{media} line has no protocol")));
		};
		let formats = match media {
			"m=application" => tokens.collect::<Vec<_>>().join(" "),
			_ => "0".to_string(),
		};
		if formats.is_empty() {
			return Err(Error::InvalidSdp(format!("{media} line has no format")));
		}
		let mut answer = format!("{media} 0 {proto} {formats}\r\nc=IN IP4 0.0.0.0\r\n");
		let mid = section
			.iter()
			.find_map(|line| line.trim_end().strip_prefix("a=mid:"))
			.filter(|mid| !mid.is_empty())
			.ok_or_else(|| Error::InvalidSdp(format!("{media} section has no a=mid")))?;
		answer.push_str(&format!("a=mid:{mid}\r\n"));
		mids.insert(mid);
		if group.contains(&mid) {
			transport.extend(
				section
					.into_iter()
					.filter(|line| TRANSPORT.iter().any(|a| line.starts_with(a))),
			);
		}
		// A media section names its direction, which an offerer such as str0m requires.
		if media != "m=application" {
			answer.push_str("a=inactive\r\n");
		}
		refused.sections.push((index, answer));
	}

	// At most one of each other key, decided up front so the work stays linear in the
	// offer. Every candidate moves: str0m dedupes them.
	let mut taken: Vec<&str> = TRANSPORT
		.iter()
		.copied()
		.filter(|key| {
			session
				.iter()
				.chain(kept.iter().flatten())
				.any(|line| line.starts_with(key))
		})
		.collect();
	let mut hoisted: Vec<&str> = Vec::new();
	for line in transport {
		let key = TRANSPORT
			.iter()
			.copied()
			.find(|a| line.starts_with(a))
			.unwrap_or_default();
		if key == "a=candidate:" {
			hoisted.push(line);
		} else if !taken.contains(&key) {
			taken.push(key);
			hoisted.push(line);
		}
	}

	let mut out = String::with_capacity(offer.len());
	for line in session {
		let text = line.trim_end();
		match text.strip_prefix("a=group:BUNDLE") {
			Some(group) => {
				let group: Vec<&str> = group.split_whitespace().filter(|mid| !mids.contains(mid)).collect();
				if !group.is_empty() {
					let ending = &line[text.len()..];
					out.push_str(&format!("a=group:BUNDLE {}{ending}", group.join(" ")));
				}
			}
			None => out.push_str(line),
		}
	}
	// A line from the offer's last section may end it without a line break, which the media
	// sections following it here need.
	let ending = if offer.contains("\r\n") { "\r\n" } else { "\n" };
	for line in hoisted {
		out.push_str(line);
		if !line.ends_with('\n') {
			out.push_str(ending);
		}
	}
	for line in kept.into_iter().flatten() {
		out.push_str(line);
	}
	Ok((Cow::Owned(out), refused))
}

/// Serialize an SDP answer for the `application/sdp` response body, with each of the
/// offer's [`Refused`] sections answered rejected in its place.
///
/// str0m can emit a *rejected* media line (port 0) with an EMPTY format list,
/// e.g. `m=audio 0 UDP/TLS/RTP/SAVPF `. This happens when we restrict the
/// `CodecConfig` (see [`crate::session::rtc_config_with_codecs`]) and the peer's offer
/// carries a codec the broadcast can't egress -- the classic case being AAC
/// audio over WHEP, which we can't carry, so the audio m-line comes back
/// rejected with no payload. An m-line with no `<fmt>` violates RFC 4566, and a
/// browser rejects the WHOLE answer in `setRemoteDescription`, killing playback
/// of the media (e.g. video) that WAS negotiated. So we give any such line a
/// placeholder static payload; the media stays rejected (port 0), so the
/// placeholder is never used.
///
/// str0m also mints a MediaStream per line, so every line is moved to [`STREAM_ID`].
pub fn render_answer(answer: &str0m::change::SdpAnswer, refused: &Refused) -> String {
	// SDP uses CRLF line endings (RFC 4566); splitting and rejoining on "\r\n"
	// round-trips exactly, including the trailing CRLF.
	let answer = answer
		.to_sdp_string()
		.split("\r\n")
		.map(|line| share_stream(line).unwrap_or_else(|| ensure_media_format(line)))
		.collect::<Vec<Cow<str>>>()
		.join("\r\n");
	restore_sections(&candidates_on_accepted(&answer), refused)
}

/// Move the answer's candidates off a rejected first section onto the first accepted one.
///
/// str0m writes them only on the first section, where the BUNDLE group's tag usually
/// sits. A rejected first section, such as audio a broadcast can't egress, is out of the
/// group, so a browser would ignore its candidates.
fn candidates_on_accepted(answer: &str) -> Cow<'_, str> {
	let (session, mut sections) = split_sections(answer, "\r\n");
	let is_candidate = |line: &&str| line.starts_with("a=candidate:") || line.starts_with("a=end-of-candidates");
	let Some(first) = sections.first() else {
		return Cow::Borrowed(answer);
	};
	if port(first) != Some("0") || !first.iter().any(is_candidate) {
		return Cow::Borrowed(answer);
	}
	let Some(accepted) = sections.iter().position(|section| port(section) != Some("0")) else {
		return Cow::Borrowed(answer);
	};
	let (candidates, rest): (Vec<&str>, Vec<&str>) = sections[0].iter().copied().partition(is_candidate);
	sections[0] = rest;
	sections[accepted].extend(candidates);
	Cow::Owned(session.into_iter().chain(sections.into_iter().flatten()).collect())
}

/// Put each refused section back into the answer at its offer's index.
fn restore_sections(answer: &str, refused: &Refused) -> String {
	if refused.sections.is_empty() {
		return answer.to_string();
	}
	let mut out = String::with_capacity(answer.len() + 64 * refused.sections.len());
	let mut pending = refused.sections.iter().peekable();
	let mut index = 0;
	for line in answer.split_inclusive("\r\n") {
		if line.starts_with("m=") {
			// Refused sections come before the accepted one now at their index.
			while let Some((_, section)) = pending.next_if(|(at, _)| *at == index) {
				out.push_str(section);
				index += 1;
			}
			index += 1;
		}
		out.push_str(line);
	}
	// Those after the last accepted section.
	for (_, section) in pending {
		out.push_str(section);
	}
	out
}

/// Add a `b=TIAS` line at `rate` to every audio and video section the answer accepts, so
/// the publisher's encoder targets at most `rate` from its first frame.
///
/// TIAS (RFC 3890) is bits per second without transport overhead, and what Chrome and
/// Firefox read first. It is the only line: str0m's parser takes at most one `b=` per
/// section and fails the whole description on a second, so adding `b=AS` too would break
/// every str0m publisher, this crate's own WHIP client included. str0m renders no
/// bandwidth line in an answer, so it's spliced into the text after the section's `c=`
/// line, where RFC 4566 orders `b=`.
pub fn cap_answer(answer: &str, rate: moq_net::bandwidth::Rate) -> String {
	let lines = format!("b=TIAS:{}\r\n", rate.as_bps());
	let mut out = String::with_capacity(answer.len() + 64);
	let mut capped = false;
	for line in answer.split_inclusive("\r\n") {
		if line.starts_with("m=") {
			// m=<media> <port> ...; a rejected section has port 0.
			let mut tokens = line.split_whitespace();
			let media = tokens.next().unwrap_or_default();
			capped = matches!(media, "m=audio" | "m=video") && tokens.next() != Some("0");
		}
		out.push_str(line);
		if capped && line.starts_with("c=") {
			out.push_str(&lines);
			capped = false;
		}
	}
	out
}

/// The MediaStream every line we send belongs to. A browser plays audio and video in sync
/// only within one stream.
pub const STREAM_ID: &str = "moq";

/// Move a line naming str0m's own MediaStreams to [`STREAM_ID`], keeping its track; `None`
/// for any other line.
fn share_stream(line: &str) -> Option<Cow<'_, str>> {
	const SEMANTIC: &str = "a=msid-semantic: WMS ";
	if line.starts_with(SEMANTIC) {
		return Some(Cow::Owned(format!("{SEMANTIC}{STREAM_ID}")));
	}
	// `a=msid:<stream> <track>`, or the same as an `a=ssrc:<ssrc>` attribute.
	let attribute = line.strip_prefix("a=")?;
	let attribute = attribute.strip_prefix("ssrc:").map_or(Some(attribute), |ssrc| {
		ssrc.split_once(' ').map(|(_, attribute)| attribute)
	})?;
	let (_, track) = attribute.strip_prefix("msid:")?.split_once(' ')?;
	let prefix = &line[..line.len() - attribute.len()];
	Some(Cow::Owned(format!("{prefix}msid:{STREAM_ID} {track}")))
}

/// Give an `m=` line a placeholder format payload when it has none (see
/// [`render_answer`]); every other line passes through untouched.
fn ensure_media_format(line: &str) -> Cow<'_, str> {
	if !line.starts_with("m=") {
		return Cow::Borrowed(line);
	}
	// m=<media> <port> <proto> <fmt>...; fewer than 4 tokens means no <fmt>.
	if line.split_whitespace().count() >= 4 {
		return Cow::Borrowed(line);
	}
	Cow::Owned(format!("{} 0", line.trim_end()))
}

/// Build a stable WHIP/WHEP resource identifier from a UUID v4.
pub fn new_resource_id() -> String {
	uuid::Uuid::new_v4().to_string()
}

/// Parse a `Location:`-style resource path into its trailing UUID component.
///
/// WHIP DELETEs come back to `/<broadcast>/<resource-id>`; this strips
/// everything but the id so the gateway can look up the session.
#[cfg(feature = "server")]
pub fn parse_resource_id(path: &str) -> Result<uuid::Uuid> {
	let last = path
		.rsplit('/')
		.find(|s| !s.is_empty())
		.ok_or_else(|| Error::InvalidSdp("missing resource id".into()))?;
	last.parse::<uuid::Uuid>()
		.map_err(|err| Error::InvalidSdp(err.to_string()))
}

#[cfg(test)]
mod test;
