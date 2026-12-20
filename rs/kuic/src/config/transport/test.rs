use super::*;
use crate::LimitsError;

/// `None` is how to leave these unset; a zero would read as a setting it is not.
#[test]
fn validate_refuses_zero_timers() {
	let config = Config {
		idle_timeout: Some(Duration::ZERO),
		..Config::default()
	};
	assert_eq!(config.validate(), Err(ConfigError::IdleTimeout));
	let mut config = Config::default();
	config.limits.ping_interval = Some(Duration::ZERO);
	assert_eq!(config.validate(), Err(ConfigError::Limits(LimitsError::PingInterval)));
}

/// The ACK delay is advertised in whole milliseconds, from 1 ms (the `min_ack_delay` advertised)
/// to under 2^14 ms, and anything else is refused rather than clamped.
#[test]
fn validate_bounds_max_ack_delay() {
	for (delay, valid) in [
		(Duration::ZERO, false),
		(Duration::from_micros(999), false),
		(Duration::from_millis(1), true),
		(Duration::from_micros(1_500), true),
		(Duration::from_millis(50), true),
		(Duration::from_millis((1 << 14) - 1), true),
		(Duration::from_micros(((1 << 14) - 1) * 1000 + 999), true),
		(Duration::from_millis(1 << 14), false),
		(Duration::MAX, false),
	] {
		let config = Config {
			max_ack_delay: delay,
			..Config::default()
		};
		let expected = if valid { Ok(()) } else { Err(ConfigError::MaxAckDelay) };
		assert_eq!(config.validate(), expected, "{delay:?}");
	}
}

/// The timer holds an acknowledgement exactly as long as the wire says it may.
#[test]
fn max_ack_delay_truncates_to_whole_millis() {
	let config = Config {
		max_ack_delay: Duration::from_micros(1_999),
		..Config::default()
	};
	assert_eq!(config.max_ack_delay_millis(), VarInt(1));
	assert_eq!(config.local_max_ack_delay(), Duration::from_millis(1));
	assert_eq!(Config::default().max_ack_delay_millis(), VarInt(50));
}
