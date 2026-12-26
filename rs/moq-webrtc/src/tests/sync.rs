//! What a viewer needs to play a WHEP session's sound in time with its picture.

use std::time::Duration;

use kio::clock::Instant;
use str0m::format::Codec;
use str0m::media::{Direction, MediaKind, MediaTime};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc};

use crate::egress::EgressClock;
use crate::{sdp, session};

const CODECS: [Codec; 2] = [Codec::Vp8, Codec::Opus];

/// Advance `from` to `now`, hand its datagrams to `to`, and return its events.
fn drive(from: &mut Rtc, to: &mut Rtc, now: Instant) -> Vec<Event> {
	from.handle_input(Input::Timeout(now.into_std())).unwrap();
	let mut events = Vec::new();
	loop {
		match from.poll_output().unwrap() {
			Output::Timeout(_) => return events,
			Output::Event(event) => events.push(event),
			Output::Transmit(packet) => {
				let receive = Receive::new(Protocol::Udp, packet.source, packet.destination, &packet.contents).unwrap();
				to.handle_input(Input::Receive(now.into_std(), receive)).unwrap();
			}
		}
	}
}

/// A browser syncs two tracks once they share a MediaStream and it holds two sender reports
/// of each, which must place a presentation time shared by both at one wallclock.
#[test]
fn a_viewer_can_sync_sound_to_picture_within_seconds() {
	let start = kio::clock::now();
	let peer = |port: u16| {
		let mut rtc = session::rtc_config_with_codecs(&CODECS).build(start.into_std());
		rtc.add_local_candidate(Candidate::host(([127, 0, 0, 1], port).into(), "udp").unwrap());
		rtc
	};
	let (mut gateway, mut viewer) = (peer(1000), peer(2000));
	let mut api = viewer.sdp_api();
	let lines = [(MediaKind::Video, 33), (MediaKind::Audio, 20)]
		.map(|(kind, spacing)| (api.add_media(kind, Direction::RecvOnly, None, None, None), spacing));
	let (offer, pending) = api.apply().unwrap();
	let offer = sdp::parse_offer(&offer.to_sdp_string(), sdp::Lines::FirstOfKind).unwrap();
	let answer = gateway.sdp_api().accept_offer(offer.sdp).unwrap();
	let answer = sdp::render_answer(&answer, &offer.refused);

	let streams: Vec<_> = (answer.lines())
		.filter_map(|line| line.strip_prefix("a=msid:")?.split_once(' '))
		.collect();
	assert_eq!(streams.len(), 2, "{answer}");
	assert_eq!(streams[0].0, streams[1].0, "one stream");
	assert_ne!(streams[0].1, streams[1].1, "two tracks");
	let answer = str0m::change::SdpAnswer::from_sdp_string(&answer).unwrap();
	viewer.sdp_api().accept_answer(pending, answer).unwrap();

	// Media starts well past zero, as a viewer joins a live broadcast partway.
	const JOINED: u64 = 60_000;
	let mut clock = EgressClock::default();
	let mut connected = None;
	let mut reports = [const { Vec::new() }; 2];
	for ms in 0..10_000 {
		let now = start.saturating_add(Duration::from_millis(ms));
		let connected = match connected {
			Some(at) => at,
			None if gateway.is_connected() && viewer.is_connected() => *connected.insert(ms),
			None => u64::MAX,
		};
		if let Some(elapsed) = ms.checked_sub(connected) {
			if elapsed > 2_500 {
				break;
			}
			for (mid, spacing) in lines {
				if elapsed % spacing != 0 {
					continue;
				}
				let time = MediaTime::from_millis(JOINED + elapsed);
				let wallclock = clock.wallclock(time, now);
				let writer = gateway.writer(mid).unwrap();
				let params = *writer.payload_params().next().unwrap();
				let time = time.rebase(params.spec().clock_rate);
				writer
					.write(params.pt(), wallclock.into_std(), time, vec![0x10; 100])
					.unwrap();
				gateway.handle_input(Input::Timeout(now.into_std())).unwrap();
			}
		}
		drive(&mut gateway, &mut viewer, now);
		for event in drive(&mut viewer, &mut gateway, now) {
			let Event::SenderFeedback(feedback) = event else {
				continue;
			};
			let line = lines.iter().position(|(mid, _)| *mid == feedback.mid).unwrap();
			reports[line].push(feedback.sender_info);
		}
	}
	assert!(connected.is_some());

	let [video, audio] = reports.each_ref().map(|reports| {
		assert!(reports.len() >= 2, "only {} reports", reports.len());
		let report = reports.last().unwrap();
		// The wallclock the report gives presentation time zero.
		report.ntp_time - Duration::from(report.rtp_time)
	});
	let apart = video.duration_since(audio).unwrap_or_else(|err| err.duration());
	assert!(apart < Duration::from_millis(1), "{apart:?} apart");
}
