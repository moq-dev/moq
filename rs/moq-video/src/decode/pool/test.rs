use super::*;
use crate::decode::Backend;

/// Streams starting together ask for a decoder each before any exists, so the ones being
/// created count against the pool: only as many are created as it can hold.
#[test]
fn prewarms_in_flight_take_room() {
	let mut slots = Slots::new();
	let reserved = (0..100).filter(|_| slots.reserve(3)).count();
	assert_eq!(reserved, 3);

	assert_eq!(slots.fill(Some("a"), 3), None);
	assert!(!slots.reserve(3), "a created decoder keeps the room it was promised");
	assert_eq!(slots.fill(None, 3), None);
	assert!(slots.reserve(3), "a failed create gives its room back");
}

/// A pool full of decoders no stream takes any more makes way for the ones in use.
#[test]
fn a_full_pool_drops_the_decoder_idle_longest() {
	let mut slots = Slots::new();
	assert_eq!(slots.give("old", 2), None);
	assert_eq!(slots.give("new", 2), None);
	assert_eq!(slots.give("newer", 2), Some("old"));
	assert_eq!(slots.take(|decoder| *decoder == "new"), Some("new"));
	assert_eq!(slots.take(|decoder| *decoder == "new"), None);
}

/// A config that would never take from the pool adds nothing to it, on a host with the
/// pooling hardware too.
#[test]
fn a_config_that_cannot_pool_prewarms_nothing() {
	let pool = Pool::new(PoolConfig::new(NonZeroUsize::new(4).unwrap()));
	let configs = [
		Config {
			backend: Backend::Software,
			..Config::new()
		},
		Config {
			backend: Backend::Named("vaapi".into()),
			..Config::new()
		},
		// A codec node steers selection past NVDEC.
		Config {
			device: crate::Device::Video("/dev/video11".into()),
			..Config::new()
		},
	];
	for config in configs {
		pool.prewarm(Codec::H264, &config).unwrap();
	}
	pool.prewarm(Codec::Av1, &Config::new()).unwrap();
	assert_eq!(pool.idle(), 0);
}
