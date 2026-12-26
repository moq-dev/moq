//! Test support, enabled by the `_fuzz` feature: fuzz target bodies for what a WebRTC peer sends
//! the gateway before and after it authenticates, plus their seeds.
//!
//! str0m parses SDP, STUN, DTLS, RTP, and RTCP, and depacketizes media, and fuzzes all of it
//! itself. These targets start where it hands over: the offer text the gateway rewrites around
//! str0m, the shared socket's demux that routes a datagram before any session sees it, and the
//! frames str0m depacketized on their way to the broadcast.
//!
//! The bodies live here rather than in the root `fuzz/` package's shims so the tests below replay them
//! on stable, which is what turns a crash the fuzzer found into a regression `just check` runs.
//!
//! It tracks the crate's internals, so it can change in any release. See `fuzz/README.md` for the workflow.

use std::collections::{HashMap, HashSet};

use bytes::Bytes;
use kio::clock::Instant;
use str0m::format::Codec;
use str0m::media::{MediaKind, MediaTime, Mid};

use crate::session::{Ingest, Ingested, Line, MediaSink};

/// One fuzz target body: it returns whether the input was accepted, which is what [`seeds`] is
/// checked against.
pub type Target = fn(&[u8]) -> bool;

/// Every target, keyed by the name of its `fuzz/fuzz_targets/moq-webrtc/<name>.rs` shim.
pub const TARGETS: &[(&str, Target)] = &[("sdp", sdp), ("stun", stun), ("rtp", rtp)];

/// The codecs the gateway ingests and egresses.
const CODECS: [Codec; 6] = [
	Codec::Opus,
	Codec::H264,
	Codec::H265,
	Codec::Vp8,
	Codec::Vp9,
	Codec::Av1,
];

/// An offer, as a WHIP or WHEP request body: a selector byte whose low bit answers every line
/// (WHIP) or the first of each kind (WHEP) and whose next bit caps the answer's bitrate, then the
/// offer text.
///
/// An offer str0m accepts gets an answer, capped or not, with one media section per offered one,
/// each of the offered kind, in order, as RFC 3264 section 6 requires and a browser enforces. str0m
/// stands in for the offerer: an answer to an offer it reads whole, it reads whole too.
pub fn sdp(data: &[u8]) -> bool {
	let Some((&selector, body)) = data.split_first() else {
		return false;
	};
	let Ok(offer) = std::str::from_utf8(body) else {
		return false;
	};
	let lines = match selector & 1 {
		0 => crate::sdp::Lines::Every,
		_ => crate::sdp::Lines::FirstOfKind,
	};
	let Ok(crate::sdp::Offer {
		sdp: parsed, refused, ..
	}) = crate::sdp::parse_offer(offer, lines)
	else {
		return false;
	};
	let mut rtc = crate::session::rtc_config_with_codecs(&CODECS).build(kio::clock::now().into_std());
	let candidate = str0m::Candidate::host(([192, 0, 2, 1], 4000).into(), "udp").expect("a host candidate");
	rtc.add_local_candidate(candidate);
	let Ok(answer) = rtc.sdp_api().accept_offer(parsed) else {
		return false;
	};
	let mut answer = crate::sdp::render_answer(&answer, &refused);
	if selector & 2 != 0 {
		answer = crate::sdp::cap_answer(&answer, moq_net::bandwidth::Rate::from_bps(2_500_000));
	}

	assert_eq!(kinds(&answer), kinds(offer), "{answer}");
	// Only an offer str0m reads whole, since a refused section's answer echoes the offered protocol
	// (RFC 8829 section 5.3.1), which str0m need not read.
	let sections = kinds(offer).len();
	if crate::sdp::read_whole(offer, sections).is_ok()
		&& let Err(err) = crate::sdp::read_whole(&answer, sections)
	{
		panic!("str0m does not read the answer whole: {err}\n{answer}");
	}
	true
}

/// Each media section's kind, the first token of its `m=` line, in order.
fn kinds(sdp: &str) -> Vec<&str> {
	sdp.lines()
		.filter(|line| line.starts_with("m="))
		.map(|line| line.split_whitespace().next().unwrap_or_default())
		.collect()
}

/// Datagrams to the WHIP/WHEP servers' shared media socket; see the server STUN handler.
pub fn stun(data: &[u8]) -> bool {
	crate::server::stun(data)
}

/// The events str0m raises on an ingest session, as the session hands them to the broadcast: lines
/// opening, frames depacketized on them, and their sender reports, then the publisher's clean end.
///
/// Each step starts with a tag byte whose top two bits pick one of four lines and whose remainder
/// modulo 4 is the kind:
///
/// - 0, a line opens: a byte whose low seven bits pick its codec and whose top bit says it
///   negotiated PLI.
/// - 1, a frame (a keyframe if the tag's bit 2 is set): its RTP time as a little-endian `i32`
///   microsecond step from the line's last, a byte of milliseconds since the last arrival, a
///   little-endian `u16` length, and its payload.
/// - 2, a sender report: its NTP time as a little-endian `i32` millisecond offset from the
///   session's start and its RTP time as a little-endian `u32` at 90 kHz.
/// - 3, a gap: a byte of seconds without any event.
///
/// Beyond "does not panic", the heap it allocates stays within `moq_mux::fuzz::run`'s bound, which
/// counts once the binary registers `moq_mux::fuzz::Counting`, as the shim and these tests do.
pub fn rtp(data: &[u8]) -> bool {
	moq_mux::fuzz::run(ingest, data)
}

/// The body of [`rtp`].
fn ingest(mut data: &[u8]) -> bool {
	let clock = kio::clock::Deadlines::with_wall(Instant::ZERO, kio::clock::Manual::WALL_START);
	let _entered = clock.enter();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let Ok(catalog) = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()) else {
		return false;
	};
	let mut sink = crate::ingest::IngestSink::new(broadcast, catalog);
	let mut ingest = Ingest::default();
	let mut now = Instant::ZERO;
	let mut media: HashMap<Mid, u64> = HashMap::new();
	let mut opened = HashSet::new();
	let mut accepted = false;

	while let Some((&tag, rest)) = data.split_first() {
		data = rest;
		let mid = Mid::from(["0", "1", "2", "3"][usize::from(tag >> 6)]);
		match tag % 4 {
			0 => {
				let Some((&choice, rest)) = data.split_first() else {
					break;
				};
				data = rest;
				// A session opens each negotiated line once.
				if !opened.insert(mid) {
					continue;
				}
				let codec = CODECS[usize::from(choice & 0x7f) % CODECS.len()];
				let (kind, audio_params) = match codec {
					Codec::Opus => (MediaKind::Audio, Some((48_000, 2))),
					_ => (MediaKind::Video, None),
				};
				let line = Line {
					mid,
					kind,
					codec,
					audio_params,
					pli: choice & 0x80 != 0,
				};
				if ingest.open(&mut sink, line, now).is_err() {
					return false;
				}
			}
			1 => {
				let Some((step, rest)) = data.split_first_chunk::<4>() else {
					break;
				};
				let Some((&[waited, low, high], rest)) = rest.split_first_chunk::<3>() else {
					break;
				};
				let (payload, rest) = rest.split_at(usize::from(u16::from_le_bytes([low, high])).min(rest.len()));
				data = rest;
				now = now.saturating_add(std::time::Duration::from_millis(u64::from(waited)));
				clock.advance(now);
				// str0m only raises frames on a line it opened.
				if !opened.contains(&mid) {
					continue;
				}
				let media_us = media.entry(mid).or_insert(1 << 32);
				*media_us = media_us.saturating_add_signed(i64::from(i32::from_le_bytes(*step)));
				let frame = Ingested {
					mid,
					keyframe: tag & 4 != 0,
					media_us: *media_us,
					arrival: now,
					payload: Bytes::copy_from_slice(payload),
				};
				if ingest.frame(&mut sink, frame, now).is_err() {
					return false;
				}
				accepted = true;
			}
			2 => {
				let Some((ntp, rest)) = data.split_first_chunk::<4>() else {
					break;
				};
				let Some((rtp, rest)) = rest.split_first_chunk::<4>() else {
					break;
				};
				data = rest;
				let offset = i64::from(i32::from_le_bytes(*ntp));
				#[expect(clippy::disallowed_types, reason = "str0m sender reports carry SystemTime")]
				let start = std::time::SystemTime::from(kio::clock::Manual::WALL_START);
				let ntp_time = match offset.is_negative() {
					true => start.checked_sub(std::time::Duration::from_millis(offset.unsigned_abs())),
					false => start.checked_add(std::time::Duration::from_millis(offset.unsigned_abs())),
				};
				let Some(ntp_time) = ntp_time else {
					continue;
				};
				let sender = str0m::rtp::rtcp::SenderInfo {
					ssrc: 0.into(),
					ntp_time,
					rtp_time: MediaTime::from_90khz(u64::from(u32::from_le_bytes(*rtp))),
					sender_packet_count: 0,
					sender_octet_count: 0,
				};
				ingest.observe(mid, sender);
			}
			_ => {
				let Some((&seconds, rest)) = data.split_first() else {
					break;
				};
				data = rest;
				now = now.saturating_add(std::time::Duration::from_secs(u64::from(seconds)));
				clock.advance(now);
			}
		}
	}
	sink.finish().is_ok() && accepted
}

/// One input to start a target from.
pub struct Seed {
	/// The target it feeds, a key of [`TARGETS`].
	pub target: &'static str,
	/// The input, selector bytes included.
	pub data: Vec<u8>,
}

/// The starting corpus: the offers browsers and this crate's own client send, the demux's routing
/// scenarios, and an ingest of every codec with sender reports.
///
/// Every seed is accepted, so the fuzzer starts from inputs that reach past the first check.
pub fn seeds() -> Vec<Seed> {
	let mut seeds = Vec::new();

	for offer in offers() {
		for selector in 0..4 {
			seeds.push(Seed {
				target: "sdp",
				data: [&[selector][..], offer.as_bytes()].concat(),
			});
		}
	}

	for data in crate::server::stun_seeds() {
		seeds.push(Seed { target: "stun", data });
	}

	// Opus keeps its default TOC, H.264 is a whole access unit, and VP8 and VP9 are keyframe headers.
	let sps: &[u8] = &[
		0x67, 0x42, 0xc0, 0x1f, 0xda, 0x01, 0x40, 0x16, 0xe9, 0xb8, 0x08, 0x08, 0x0a, 0x00, 0x00, 0x07, 0xd0, 0x00,
		0x01, 0xd4, 0xc0, 0x80,
	];
	let h264 = [
		&[0, 0, 0, 1][..],
		sps,
		&[0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80],
		&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21],
	]
	.concat();
	let opus: &[u8] = &[0xfc, 0xff, 0xfe];
	let vp8: &[u8] = &[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00];
	let vp9: &[u8] = &[0x82, 0x49, 0x83, 0x42, 0x20, 0x13, 0xf0, 0x0e, 0xf0, 0x00];
	let open = |line: u8, codec: u8| vec![line << 6, codec];
	let frame = |line: u8, keyframe: bool, step: i32, waited: u8, payload: &[u8]| {
		let mut event = vec![line << 6 | 1 | u8::from(keyframe) << 2];
		event.extend_from_slice(&step.to_le_bytes());
		event.push(waited);
		event.extend_from_slice(&(payload.len() as u16).to_le_bytes());
		event.extend_from_slice(payload);
		event
	};
	let report = |line: u8, ntp: i32, rtp: u32| {
		let mut event = vec![line << 6 | 2];
		event.extend_from_slice(&ntp.to_le_bytes());
		event.extend_from_slice(&rtp.to_le_bytes());
		event
	};

	// Audio and H.264 with PLI, then their sender reports, which move both onto one clock.
	let mut data = [open(0, 0), open(1, 0x81)].concat();
	for index in 0..6 {
		data.extend(frame(0, true, 20_000, 20, opus));
		data.extend(frame(1, index % 3 == 0, 33_333, 13, &h264));
	}
	data.extend([report(0, 100, 0), report(1, 100, 0)].concat());
	for index in 0..4 {
		data.extend(frame(0, true, 20_000, 20, opus));
		data.extend(frame(1, index == 2, 33_333, 13, &h264));
	}
	seeds.push(Seed { target: "rtp", data });

	// VP8 and VP9 lines that wait for their keyframes, a late frame, and a gap.
	let mut data = [open(2, 3), open(3, 4)].concat();
	data.extend(frame(2, false, 0, 0, vp8));
	data.extend(frame(2, true, 33_333, 33, vp8));
	data.extend(frame(3, true, 0, 0, vp9));
	data.extend(frame(2, false, -50_000, 1, vp8));
	data.extend([3, 5]);
	data.extend(frame(3, true, 5_000_000, 0, vp9));
	seeds.push(Seed { target: "rtp", data });

	seeds
}

/// Offers in the shapes WHIP and WHEP see: a browser's with a data channel, a max-bundle one, and
/// one per codec.
fn offers() -> Vec<String> {
	let section = |kind: &str, mid: u8, formats: &[(u8, &str)], bundle_only: bool| {
		let mut text = format!(
			"m={kind} {} UDP/TLS/RTP/SAVPF {}\r\nc=IN IP4 0.0.0.0\r\n",
			if bundle_only { 0 } else { 9 },
			formats
				.iter()
				.map(|(pt, _)| pt.to_string())
				.collect::<Vec<_>>()
				.join(" ")
		);
		text.push_str(&format!("a=mid:{mid}\r\na=sendrecv\r\na=rtcp-mux\r\n"));
		if bundle_only {
			text.push_str("a=bundle-only\r\n");
		} else {
			text.push_str(
				"a=ice-ufrag:abcd\r\na=ice-pwd:abcdefghijklmnopqrstuvwx\r\na=setup:actpass\r\n\
				 a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n",
			);
		}
		for (pt, rtpmap) in formats {
			text.push_str(&format!("a=rtpmap:{pt} {rtpmap}\r\n"));
			if rtpmap.starts_with("H264") {
				text.push_str(&format!(
					"a=fmtp:{pt} level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\na=rtcp-fb:{pt} nack pli\r\n"
				));
			}
		}
		text
	};
	let session = |mids: &str| format!("v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=group:BUNDLE {mids}\r\n");
	let audio = [(111, "opus/48000/2")];
	let video = [
		(96, "VP8/90000"),
		(98, "VP9/90000"),
		(102, "H264/90000"),
		(45, "AV1/90000"),
		(49, "H265/90000"),
	];
	let channel =
		"m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\na=mid:2\r\na=sctp-port:5000\r\n";

	let mut offers = vec![
		// A browser's: audio, video, and a data channel.
		format!(
			"{}{}{}{channel}",
			session("0 1 2"),
			section("audio", 0, &audio, false),
			section("video", 1, &video, false)
		),
		// Max-bundle: every section but the first bundle-only, with two video lines.
		format!(
			"{}{}{}{}",
			session("0 1 3"),
			section("audio", 0, &audio, false),
			section("video", 1, &video, true),
			section("video", 3, &video[..1], true)
		),
		// The data channel first, carrying the bundle's transport.
		format!(
			"{}{}{}",
			session("2 0"),
			channel.replace("a=mid:2\r\n", "a=mid:2\r\na=ice-ufrag:abcd\r\na=ice-pwd:abcdefghijklmnopqrstuvwx\r\na=setup:actpass\r\na=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n"),
			section("audio", 0, &audio, true)
		),
		// A kind the gateway refuses last, carrying the bundle's transport, without a final line
		// break.
		format!(
			"{}{}m=text 9 UDP/TLS/RTP/SAVPF 98\r\nc=IN IP4 0.0.0.0\r\na=mid:4\r\na=rtpmap:98 t140/1000\r\n\
			 a=ice-ufrag:abcd\r\na=ice-pwd:abcdefghijklmnopqrstuvwx\r\na=setup:actpass\r\n\
			 a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n\
			 a=end-of-candidates",
			session("0 4"),
			section("audio", 0, &audio, true)
		),
	];
	for format in video {
		offers.push(format!("{}{}", session("0"), section("video", 0, &[format], false)));
	}
	offers
}

#[cfg(test)]
#[global_allocator]
static ALLOCATOR: moq_mux::fuzz::Counting = moq_mux::fuzz::Counting;

#[cfg(test)]
mod tests {
	use super::*;

	fn target(name: &str) -> Target {
		TARGETS
			.iter()
			.find(|(target, _)| *target == name)
			.unwrap_or_else(|| panic!("no such target: {name}"))
			.1
	}

	/// Every seed is accepted, and every target has one.
	///
	/// A corpus the parser refuses leaves the fuzzer mutating noise against an early `return`.
	#[test]
	fn seeds_are_accepted() {
		let seeds = seeds();
		for (name, _) in TARGETS {
			assert!(seeds.iter().any(|seed| seed.target == *name), "no seed for {name}");
		}
		for (index, seed) in seeds.iter().enumerate() {
			assert!(target(seed.target)(&seed.data), "{} seed {index} refused", seed.target);
		}
	}

	/// Replay the inputs committed under `fuzz/regressions/`, so a bug the fuzzer found stays
	/// fixed on the stable toolchain, in the suite CI already runs.
	#[test]
	fn regressions() {
		let root =
			std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"))
				.join("fuzz/regressions");

		for (name, target) in TARGETS {
			let dir = root.join(name);
			// Skip only a missing directory, so an unreadable one fails instead of passing empty.
			if !dir.try_exists().expect("could not check the regression directory") {
				continue;
			}
			for entry in std::fs::read_dir(&dir).expect("could not read the regression directory") {
				let path = entry.expect("could not read the regression directory").path();
				let text = std::fs::read_to_string(&path).expect("could not read a regression input");
				let bytes = text.split_whitespace().collect::<Vec<_>>();
				let data = bytes
					.iter()
					.map(|byte| u8::from_str_radix(byte, 16).expect("regression input is not hexadecimal"))
					.collect::<Vec<_>>();
				target(&data);
			}
		}
	}
}
