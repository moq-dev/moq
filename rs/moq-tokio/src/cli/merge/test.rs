use super::*;

#[derive(usage_rs::Cli, Clone, serde::Serialize, serde::Deserialize)]
#[usage(name = "test")]
struct Settings {
	#[usage(long, setting = "url")]
	url: String,
	#[usage(long, setting = "token")]
	token: String,
}

#[test]
fn origins_debug_redacts_resolved_values() {
	let argv = [
		std::ffi::OsStr::new("--url"),
		std::ffi::OsStr::new("https://relay.example/live?jwt=jwt-secret"),
		std::ffi::OsStr::new("--token"),
		std::ffi::OsStr::new("connection-token"),
	];
	let (settings, cli) = Settings::parse_from_with_settings(&argv).unwrap();
	let env = usage_rs::config::EnvLayer::new([]);
	let (settings, origins) = Merge {
		registry: Settings::SETTINGS_REGISTRY,
		cli: &cli,
		env: &env,
		file: None,
	}
	.apply(settings)
	.unwrap();

	assert_eq!(settings.url, "https://relay.example/live?jwt=jwt-secret");
	assert_eq!(settings.token, "connection-token");
	assert!(origins.origin_key("url").is_some());
	assert!(origins.origin_key("token").is_some());

	let debug = format!("{origins:?}");
	assert!(!debug.contains("?jwt="), "{debug}");
	assert!(!debug.contains("jwt-secret"), "{debug}");
	assert!(!debug.contains("connection-token"), "{debug}");
}
