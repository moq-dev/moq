use super::*;
use std::time::Duration;

fn cap(bps: u64) -> Cap {
	Cap::new(Rate::from_bps(bps))
}

#[test]
fn an_ingest_closes_past_the_cap_plus_burst() {
	let start = Instant::now();
	let cap = cap(80_000).with_burst(Duration::from_millis(500));
	let mut meter = Meter::new(Some(cap), start);
	// 5000 bytes of burst, then 10000 a second.
	meter.charge(5000, start).unwrap();
	assert_eq!(meter.charge(1, start), Err(cap.rate));
	let later = start.saturating_add(Duration::from_millis(100));
	meter.charge(1000, later).unwrap();
	assert_eq!(meter.charge(1, later), Err(cap.rate));
}

#[test]
fn an_uncapped_meter_charges_nothing_until_capped() {
	let start = Instant::now();
	let mut meter = Meter::new(None, start);
	meter.charge(u64::MAX / 2, start).unwrap();
	meter.set(Some(cap(16_000)), start);
	meter.charge(2000, start).unwrap();
	assert!(meter.charge(1, start).is_err());
	meter.set(None, start);
	meter.charge(u64::MAX / 2, start).unwrap();
}

/// A burst shorter than one full packet at its rate still admits one, so a publisher far
/// under its cap survives its first full-size packet.
#[test]
fn a_short_burst_still_takes_a_full_packet() {
	let start = Instant::now();
	// A 1250-byte burst at 1 Mbps.
	let cap = cap(1_000_000).with_burst(Duration::from_millis(10));
	for mut meter in [Meter::new(Some(cap), start), {
		let mut meter = Meter::new(Some(self::cap(1_000_000)), start);
		meter.set(Some(cap), start);
		meter
	}] {
		meter.charge(MAX_PAYLOAD, start).unwrap();
		assert!(meter.charge(1, start).is_err());
	}
}

/// A cap raised while the publisher is idle earns credit at the new rate from the change on.
#[test]
fn a_raised_cap_earns_at_its_rate_while_idle() {
	let start = Instant::now();
	let mut meter = Meter::new(Some(cap(16_000)), start);
	meter.charge(2000, start).unwrap();
	meter.set(Some(cap(80_000)), start);
	let later = start.saturating_add(Duration::from_millis(100));
	meter.charge(1000, later).unwrap();
	assert!(meter.charge(1, later).is_err());
}

/// A limit reports each new cap, and nothing without one.
#[tokio::test(start_paused = true)]
async fn changes_follow_the_limit() {
	let limit = Limit::new(cap(8000));
	let mut watched = Some(limit.clone());
	limit.set(cap(16_000));
	assert_eq!(changed(&mut watched).await, Some(cap(16_000)));
	limit.set(None);
	assert_eq!(changed(&mut watched).await, None);
	assert!(
		kio::clock::timeout(Duration::from_secs(1), changed(&mut None))
			.await
			.is_err()
	);
}
