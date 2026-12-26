//! The RTSP client pulling a camera nobody vouches for: the bodies of the `rtsp` and
//! `rtsp_describe` fuzz targets (see [`crate::fuzz`]).

use std::sync::LazyLock;
use std::task::Poll;
use std::time::Duration;

use super::*;
use crate::fake::{Media, Server, Session};

/// The presentations the server describes, picked by the leading byte.
const SETS: &[&[Media]] = &[
	&[Media::H264 { sprop: true }, Media::Aac],
	&[Media::H264 { sprop: false }],
	&[Media::H265, Media::Aac],
	&[Media::Aac, Media::Pcmu],
];

/// Every track's first RTP time, as PLAY's `RTP-Info` reports it.
const RTPTIME: u32 = 1000;

/// How long a pull may outlive its server hanging up: it ends at once, so only a stall gets here.
const HANGUP: Duration = Duration::from_secs(5);

/// The `rtsp_describe` client's [`Config::timeout`]: a scripted response can leave the client
/// waiting on bytes the server never sends (say, a `Content-Length` past the body), which only
/// the timeout ends, so it is short enough to keep the fuzzer fast and well inside [`HANGUP`].
const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(1);

/// Separates the sections of an `rtsp_describe` input, none of which a seed contains.
const SECTION: u8 = 0;

/// The runtime every input's session runs on.
static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.expect("a runtime builds")
});

/// See [`crate::fuzz::rtsp`].
pub(crate) fn rtsp(data: &[u8]) -> bool {
	let Some((&selector, ops)) = data.split_first() else {
		return false;
	};
	pull(selector, Config::default(), |_| {}, ops)
}

/// See [`crate::fuzz::rtsp_describe`].
pub(crate) fn rtsp_describe(data: &[u8]) -> bool {
	let Some((&selector, rest)) = data.split_first() else {
		return false;
	};
	let mut sections = rest.splitn(4, |&byte| byte == SECTION);
	let [describe, setup, play, ops] = std::array::from_fn(|_| sections.next().unwrap_or_default());
	let config = Config {
		timeout: DESCRIBE_TIMEOUT,
		..Default::default()
	};
	let script = |server: &mut Server| {
		server.describe = describe.to_vec();
		server.setup = setup.to_vec();
		server.play = play.to_vec();
	};
	pull(selector, config, script, ops)
}

/// Pull the presentation `selector` picks from a camera `script` adjusts, which plays `ops` then
/// hangs up, and return whether the pull succeeded.
fn pull(selector: u8, config: Config, script: impl FnOnce(&mut Server), ops: &[u8]) -> bool {
	let media = SETS[usize::from(selector) % SETS.len()];
	// Real sockets.
	kio::clock::host_time();
	RUNTIME.block_on(async {
		let mut server = Server::bind(media.to_vec()).await;
		script(&mut server);
		let mut client = Client::new(server.url(), config).expect("the server's URL is an RTSP one");
		// Placed on the first frame rather than after waiting for every sender report.
		client.report_wait = Duration::ZERO;
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default())
			.expect("a fresh broadcast takes a catalog");

		let script = async {
			let Some(mut session) = server.negotiate(RTPTIME).await else {
				return;
			};
			play(&mut session, media, ops).await;
			session.close().await;
		};
		let (pulled, ()) = kio::clock::timeout(
			HANGUP,
			futures_util::future::join(client.pull(&broadcast, &catalog), script),
		)
		.await
		.expect("the pull outlived its server hanging up");
		listed(&broadcast, &catalog);
		pulled.is_ok()
	})
}

/// Play the input's steps, each a tag byte whose top four bits pick the track (modulo the
/// presentation's count) and whose remainder modulo 4 is the kind, then a little-endian `i16` the
/// track's RTP time moves by, in units of 16:
///
/// - 0, a frame: a length byte and that many bytes, sent as one AAC access unit or one NAL.
/// - 1, a sender report: its NTP time as a little-endian `i32` millisecond offset from now.
/// - 2, a loss: a byte of RTP sequence numbers skipped.
/// - 3, a raw RTP payload, as for a frame, marked if the tag's bit 3 is set.
async fn play(session: &mut Session, media: &[Media], mut ops: &[u8]) {
	let mut rtptime = vec![RTPTIME; media.len()];
	while let Some((&[tag, low, high], rest)) = ops.split_first_chunk::<3>() {
		ops = rest;
		let track = usize::from(tag >> 4) % media.len();
		// A track the client skipped, such as G.711, has no channel to send on.
		let set_up = session.set_up(track);
		let time = &mut rtptime[track];
		*time = time.wrapping_add_signed(i32::from(i16::from_le_bytes([low, high])) * 16);
		match tag % 4 {
			kind @ (0 | 3) => {
				let Some((&len, rest)) = ops.split_first() else {
					break;
				};
				let (payload, rest) = rest.split_at(usize::from(len).min(rest.len()));
				ops = rest;
				if !set_up {
					continue;
				}
				match (kind, media[track]) {
					(0, Media::Aac) => session.aac(track, *time, payload).await,
					(0, _) => session.video(track, *time, &[payload]).await,
					_ => session.rtp(track, *time, tag & 8 != 0, payload).await,
				}
			}
			1 => {
				let Some((offset, rest)) = ops.split_first_chunk::<4>() else {
					break;
				};
				ops = rest;
				if !set_up {
					continue;
				}
				let unix = unix_micros(kio::clock::wall()) + i128::from(i32::from_le_bytes(*offset)) * 1000;
				session.report(track, *time, ntp(unix)).await;
			}
			_ => {
				let Some((&lost, rest)) = ops.split_first() else {
					break;
				};
				ops = rest;
				if set_up {
					session.lose(track, u16::from(lost));
				}
			}
		}
	}
}

/// `unix` microseconds as an NTP timestamp (Q32.32 seconds since 1900).
pub(super) fn ntp(unix: i128) -> u64 {
	let secs = (unix.div_euclid(1_000_000) + NTP_UNIX) as u64;
	let frac = ((unix.rem_euclid(1_000_000) as u64) << 32).div_ceil(1_000_000);
	(secs << 32) | frac
}

/// Assert every rendition the catalog lists is a track the broadcast publishes, so the track a
/// subscriber picks from it exists.
fn listed(broadcast: &moq_net::broadcast::Producer, catalog: &moq_mux::catalog::Producer) {
	let snapshot = catalog.snapshot();
	let broadcast = broadcast.consume();
	for name in snapshot.video.renditions.keys().chain(snapshot.audio.renditions.keys()) {
		let published = broadcast
			.track(name)
			.map(|track| track.info().poll_ok(&kio::Waiter::noop()));
		if let Err(err) | Ok(Poll::Ready(Err(err))) = published {
			panic!("the catalog lists {name}, which is not published: {err}");
		}
	}
}

/// A step of [`play`].
fn step(tag: u8, delta: i16, rest: &[u8]) -> Vec<u8> {
	[&[tag][..], &delta.to_le_bytes(), rest].concat()
}

/// A frame step on `track`, `delta` units of 16 after the last.
fn frame(track: u8, delta: i16, payload: &[u8]) -> Vec<u8> {
	step(track << 4, delta, &[&[payload.len() as u8][..], payload].concat())
}

/// A sender report step on `track`, captured `ago` milliseconds before it is sent.
fn report(track: u8, ago: i32) -> Vec<u8> {
	step((track << 4) | 1, 0, &(-ago).to_le_bytes())
}

/// Each target's seeds, keyed by its name: for each presentation, a session that starts on a
/// keyframe, with sender reports, a loss, a fragmented NAL, and a step back in time, and for
/// `rtsp_describe`, the server's own DESCRIBE, SETUP, and PLAY responses ahead of it.
pub(crate) fn seeds() -> Vec<(&'static str, Vec<u8>)> {
	use crate::fake::*;

	// 30 fps at 90 kHz, and 1024 AAC samples at 48 kHz, in units of 16.
	let (video, audio) = (3000 / 16, 1024 / 16);
	let h264 = [
		report(0, 100),
		report(1, 100),
		frame(1, 0, b"early"),
		frame(0, 0, H264_SLICE),
		frame(0, video, H264_IDR),
		frame(1, audio, b"audio"),
		frame(0, video, H264_SLICE),
		step(2, 0, &[3]),
		frame(0, video, H264_SLICE),
		frame(0, video, H264_IDR),
	]
	.concat();
	// An IDR split across two FU-A packets, the first unmarked.
	let fragmented = [
		frame(0, 0, H264_SPS),
		frame(0, 0, H264_PPS),
		step(3, video, &[3, 0x7c, 0x85, H264_IDR[1]]),
		step(3 | 8, 0, &[2, 0x7c, 0x45]),
		frame(0, video, H264_SLICE),
		frame(0, -video, H264_SLICE),
	]
	.concat();
	let h265 = [
		frame(0, 0, H265_VPS),
		frame(0, 0, H265_SPS),
		frame(0, 0, H265_PPS),
		frame(0, 0, H265_IDR),
		frame(1, 0, b"audio"),
		frame(0, video, H265_RASL),
		frame(0, video, H265_TRAIL),
		frame(1, audio, b"audio"),
		frame(0, video, H265_CRA),
	]
	.concat();
	let aac = [
		report(0, 50),
		frame(0, 0, b"one"),
		frame(1, 160 / 16, &[0xff; 160]),
		frame(0, audio, b"two"),
	]
	.concat();

	let sessions = [h264, fragmented, h265, aac];
	let rtsp = sessions
		.iter()
		.zip(0..)
		.map(|(ops, selector)| ("rtsp", [&[selector][..], ops].concat()));
	let scripted = sessions.iter().zip(0..).map(|(ops, selector)| {
		let sdp = describe(SETS[usize::from(selector)]);
		let sections = [&sdp[..], SETUP, PLAY, &ops[..]].join(&SECTION);
		("rtsp_describe", [&[selector][..], &sections].concat())
	});
	rtsp.chain(scripted).collect()
}
