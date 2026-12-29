use super::*;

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
	for codec in [Codec::Av1, Codec::Vp9] {
		pool.prewarm(codec, &Config::new()).unwrap();
	}
	assert_eq!(pool.idle(), 0);
}
