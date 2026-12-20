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

#[test]
fn media_under_the_cap_passes() {
	let t0 = Instant::ZERO;
	let mut meter = Meter::new(Some(cap()), t0);
	// 500 bytes every half second is exactly the cap, for a minute.
	for i in 0..120 {
		assert!(
			meter
				.charge(500, t0.saturating_add(Duration::from_millis(500 * i)))
				.is_ok(),
			"{i}"
		);
	}
}

#[test]
fn media_past_the_cap_plus_burst_is_refused() {
	let t0 = Instant::ZERO;
	let mut meter = Meter::new(Some(cap()), t0);
	// The whole burst at once is allowed.
	assert!(meter.charge(1000, t0).is_ok());
	// A second later, one more second of the cap is allowed, but no more.
	assert!(meter.charge(1000, t0.saturating_add(Duration::from_secs(1))).is_ok());
	assert_eq!(meter.charge(1, t0.saturating_add(Duration::from_secs(1))), Err(cap()));
}

#[test]
fn a_sustained_overshoot_is_refused_once_the_burst_is_spent() {
	let t0 = Instant::ZERO;
	let mut meter = Meter::new(Some(cap()), t0);
	// 10% over the cap: 550 bytes every half second spends 50 bytes of burst per tick.
	let refused = (1..100).find(|i| {
		meter
			.charge(550, t0.saturating_add(Duration::from_millis(500 * i)))
			.is_err()
	});
	assert_eq!(refused, Some(11));
}

#[test]
fn idle_time_banks_no_more_than_the_burst() {
	let t0 = Instant::ZERO;
	let mut meter = Meter::new(Some(cap()), t0);
	let later = t0.saturating_add(Duration::from_secs(3600));
	assert!(meter.charge(1000, later).is_ok());
	assert!(meter.charge(1, later).is_err());
}

#[test]
fn an_uncapped_meter_passes_everything() {
	let t0 = Instant::ZERO;
	let mut meter = Meter::new(None, t0);
	assert!(meter.charge(u64::MAX, t0).is_ok());
}

#[test]
fn a_lowered_cap_clamps_the_banked_burst() {
	let t0 = Instant::ZERO;
	let mut meter = Meter::new(Some(cap()), t0);
	let lower = Cap::new(Rate::from_kbps(4));
	meter.set(Some(lower), t0);
	assert!(meter.charge(500, t0).is_ok());
	assert_eq!(meter.charge(1, t0), Err(lower));
}

#[test]
fn capping_an_uncapped_session_grants_a_full_burst() {
	let t0 = Instant::ZERO;
	let mut meter = Meter::new(None, t0);
	assert!(meter.charge(u64::MAX, t0).is_ok());
	meter.set(Some(cap()), t0.saturating_add(Duration::from_secs(1)));
	assert!(meter.charge(1000, t0.saturating_add(Duration::from_secs(1))).is_ok());
	assert!(meter.charge(1, t0.saturating_add(Duration::from_secs(1))).is_err());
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
