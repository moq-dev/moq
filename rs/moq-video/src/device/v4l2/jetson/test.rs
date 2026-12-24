use super::*;

/// A failed engine stays failed: a later open neither tests it again nor finds it working.
#[test]
fn an_engine_is_tested_once() {
	let engine = Engine::new("/dev/null");
	assert!(
		engine
			.check(|| Err(Error::codec(anyhow::anyhow!("no answer"))))
			.is_err()
	);
	let again = engine.check(|| panic!("tested twice")).unwrap_err();
	assert!(again.to_string().contains("no answer"), "{again}");
}

/// Naming either of the Jetson's nodes selects it, naming any other leaves the call to the
/// kernel's codecs, and naming none takes the engine's own node where the host has it.
#[test]
fn a_named_device_picks_the_codec() {
	let nvenc = Path::new("/dev/v4l2-nvenc");
	assert_eq!(ENCODER.node(Some(nvenc)), Some(nvenc));
	assert_eq!(DECODER.node(Some(nvenc)), Some(nvenc));
	assert_eq!(ENCODER.node(Some(Path::new("/dev/video11"))), None);
	assert_eq!(Engine::new("/dev/null").node(None), Some(Path::new("/dev/null")));
	assert_eq!(Engine::new("/dev/no-such-node").node(None), None);
}
