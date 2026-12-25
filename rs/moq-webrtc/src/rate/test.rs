use std::time::Duration;

use super::*;

fn cap() -> Cap {
	// 8 kbps is 1000 bytes per second, so a burst of one second is 1000 bytes.
	Cap::new(Rate::from_kbps(8))
}

#[test]
fn steering_never_exceeds_the_cap() {
	for bps in [0, 1, 8_000, 2_500_000, u64::MAX] {
		let cap = Cap::new(Rate::from_bps(bps));
		assert!(steer(cap) <= cap.rate, "{bps}");
	}
}

/// Media passes up to the cap plus its burst, which idle time never banks more than once.
#[test]
fn a_meter_refuses_media_past_its_cap() {
	enum Step {
		Set(Option<Cap>),
		Pass(u64),
		Refuse(u64),
	}
	use Step::{Pass, Refuse, Set};

	let capped = Some(cap());
	let lower = Some(Cap::new(Rate::from_kbps(4)));
	for (case, steps) in [
		(
			"the burst at once, then the cap",
			vec![(0, Set(capped)), (0, Pass(1000)), (1000, Pass(1000)), (1000, Refuse(1))],
		),
		(
			"idle",
			vec![(0, Set(capped)), (3_600_000, Pass(1000)), (3_600_000, Refuse(1))],
		),
		("uncapped", vec![(0, Set(None)), (0, Pass(u64::MAX))]),
		(
			"lowered",
			vec![(0, Set(capped)), (0, Set(lower)), (0, Pass(500)), (0, Refuse(1))],
		),
		(
			"capped later",
			vec![
				(0, Set(None)),
				(0, Pass(u64::MAX)),
				(1000, Set(capped)),
				(1000, Pass(1000)),
				(1000, Refuse(1)),
			],
		),
	] {
		let (_, Set(mut limit)) = steps[0] else { unreachable!() };
		let mut meter = Meter::new(limit, Instant::ZERO);
		for (n, (ms, step)) in steps.into_iter().enumerate().skip(1) {
			let now = Instant::ZERO.saturating_add(Duration::from_millis(ms));
			match step {
				Set(cap) => {
					limit = cap;
					meter.set(cap, now);
				}
				Pass(bytes) => assert_eq!(meter.charge(bytes, now), Ok(()), "{case}: step {n}"),
				Refuse(bytes) => assert_eq!(meter.charge(bytes, now), Err(limit.unwrap()), "{case}: step {n}"),
			}
		}
	}
}

/// A sustained rate passes at the cap for good, and past it until the overshoot spends the burst.
#[test]
fn a_sustained_overshoot_is_refused_once_the_burst_is_spent() {
	// 500 bytes every half second is exactly the cap; 550 spends 50 bytes of burst per tick.
	for (bytes, refused) in [(500, None), (550, Some(11))] {
		let mut meter = Meter::new(Some(cap()), Instant::ZERO);
		let first = (1..120).find(|i| {
			let now = Instant::ZERO.saturating_add(Duration::from_millis(500 * i));
			meter.charge(bytes, now).is_err()
		});
		assert_eq!(first, refused, "{bytes} bytes");
	}
}

#[tokio::test(start_paused = true)]
async fn rtx_probes_do_not_spend_the_same_whip_payload_twice() {
	let mut rtc = crate::session::rtc_with_codecs(&[str0m::format::Codec::Vp8]);
	let mid = "video".into();
	rtc.direct_api().declare_media(mid, str0m::media::MediaKind::Video);
	rtc.direct_api().expect_stream_rx(1.into(), Some(2.into()), mid, None);
	let codecs = rtc.codec_config();
	let vp8 = codecs
		.params()
		.iter()
		.find(|p| p.spec().codec == str0m::format::Codec::Vp8)
		.unwrap();
	let rtx = vp8.resend().unwrap();
	let mut meter = Meter::new(Some(cap()), Instant::ZERO);
	let mut history = History::default();
	let mut header = str0m::rtp::RtpHeader {
		payload_type: vp8.pt(),
		ssrc: 1.into(),
		sequence_number: 42,
		..Default::default()
	};
	let now = Instant::ZERO;
	history.charge(&mut meter, &mut rtc, &header, &[1; 500], now).unwrap();
	header.payload_type = rtx;
	header.ssrc = 2.into();
	let mut repair = vec![0, 42];
	repair.extend([1; 500]);
	// Padding-only RTX with the same OSN must not evict the primary.
	history.charge(&mut meter, &mut rtc, &header, &[0, 42], now).unwrap();
	for _ in 0..3 {
		history.charge(&mut meter, &mut rtc, &header, &repair, now).unwrap();
	}
	// A second stream with identical media has its own credit cost.
	header.ssrc = 3.into();
	let mut other = Meter::new(Some(cap()), now);
	history.charge(&mut other, &mut rtc, &header, &repair, now).unwrap();
	assert_eq!(other.pacer().unwrap().available(now), 500);
	header.ssrc = 2.into();
	// A lost primary seen only as RTX spends its payload once, without the OSN.
	repair[1] = 43;
	history.charge(&mut meter, &mut rtc, &header, &repair, now).unwrap();
	repair[2] = 2;
	assert_eq!(history.charge(&mut meter, &mut rtc, &header, &repair, now), Err(cap()));
}
