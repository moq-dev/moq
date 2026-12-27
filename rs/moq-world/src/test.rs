use super::*;

fn parse(args: &[&str]) -> Config {
	Config::parse_from(&args.iter().map(std::ffi::OsStr::new).collect::<Vec<_>>()).expect("should parse")
}

/// The flags `demo/justfile` passes, and the defaults the browser viewer assumes.
#[test]
fn matches_demo_invocation() {
	let config = parse(&["--connect", "http://localhost:4443"]);
	config.check_deprecated().expect("the demo uses current spellings");
	let url = config
		.client
		.target
		.url
		.expect("the connect URL should reach the dial config");
	assert_eq!((url.host_str(), url.port()), (Some("localhost"), Some(4443)));
	assert_eq!(config.broadcast, "world.hang");
	assert_eq!(config.viewer_prefix, "viewer/world");
	assert_eq!(config.fps.get(), 25);
	assert!(!config.no_marker);
}

#[test]
fn a_nested_world_overrides_the_defaults() {
	let config = parse(&[
		"--broadcast",
		"world/gpu1.hang",
		"--viewer-prefix",
		"viewer/world/gpu1",
		"--fps",
		"10",
		"--no-marker",
	]);
	assert_eq!(config.broadcast, "world/gpu1.hang");
	assert_eq!(config.viewer_prefix, "viewer/world/gpu1");
	assert_eq!(config.fps.get(), 10);
	assert!(config.no_marker);
}

#[test]
fn zero_fps_is_refused() {
	assert!(Config::parse_from(&["--fps", "0"].map(std::ffi::OsStr::new)).is_err());
}

/// A released spelling still parses, so the process can name its replacement.
#[test]
fn the_released_connect_spelling_is_refused() {
	let config = parse(&["--client-connect", "http://localhost:4443"]);
	assert_eq!(config.client.target.url, None);
	let err = config.check_deprecated().expect_err("must refuse").to_string();
	assert!(err.contains("--client-connect"), "{err}");
	assert!(err.contains("--connect / MOQ_CONNECT"), "{err}");
}
