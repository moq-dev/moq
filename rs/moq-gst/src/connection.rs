//! Connection properties shared by publishers and subscribers.

use anyhow::Context;
use gst::glib;
use gst::prelude::*;
use std::time::Duration;

/// How long a test session must stay up before its end redials instead of failing the attempt.
#[cfg(test)]
pub(crate) const TEST_HEALTHY: Duration = Duration::from_millis(250);

#[derive(Debug, Clone)]
pub(crate) struct Settings {
	version: Option<String>,
	websocket_enabled: bool,
	connect_tls_insecure: bool,
	connect_idle_timeout: Option<String>,
	quic_ping_interval: Option<Duration>,
	quic_keylog: bool,
}

impl Default for Settings {
	fn default() -> Self {
		Self {
			version: None,
			websocket_enabled: moq_tokio::websocket::Config::default().resolve().enabled,
			connect_tls_insecure: false,
			connect_idle_timeout: None,
			quic_ping_interval: None,
			quic_keylog: false,
		}
	}
}

pub(crate) fn duration_millis(duration: Duration) -> u64 {
	duration.as_millis().try_into().unwrap_or(u64::MAX)
}

pub(crate) fn properties() -> Vec<glib::ParamSpec> {
	vec![
		glib::ParamSpecString::builder("connect-version")
			.nick("Connect version")
			.blurb(
				"Comma-separated protocol versions to offer, most preferred first; unset offers every stable version",
			)
			.mutable_ready()
			.build(),
		glib::ParamSpecBoolean::builder("connect-websocket-enabled")
			.nick("Connect WebSocket enabled")
			.blurb("Race a WebSocket fallback against QUIC for http(s) URLs")
			.default_value(moq_tokio::websocket::Config::default().resolve().enabled)
			.mutable_ready()
			.build(),
		glib::ParamSpecBoolean::builder("connect-tls-insecure")
			.nick("Connect TLS insecure")
			.blurb("Disable TLS certificate verification")
			.mutable_ready()
			.build(),
		glib::ParamSpecString::builder("connect-idle-timeout")
			.nick("Idle timeout")
			.blurb("QUIC and WebSocket idle timeout (e.g. 10s), none to disable locally, null for transport defaults")
			.mutable_ready()
			.build(),
		glib::ParamSpecUInt64::builder("quic-ping-interval")
			.nick("QUIC PING interval")
			.blurb("QUIC PING interval in milliseconds, 0 or unset derives it from the idle timeout")
			.default_value(0)
			.mutable_ready()
			.build(),
		glib::ParamSpecBoolean::builder("quic-keylog")
			.nick("QUIC TLS key log")
			.blurb("Danger: write TLS session secrets to the file SSLKEYLOGFILE names; without it the start fails")
			.mutable_ready()
			.build(),
	]
}

impl Settings {
	pub(crate) fn set(&mut self, name: &str, value: &glib::Value) {
		match name {
			"connect-version" => self.version = value.get().unwrap(),
			"connect-websocket-enabled" => self.websocket_enabled = value.get().unwrap(),
			"connect-tls-insecure" => self.connect_tls_insecure = value.get().unwrap(),
			"connect-idle-timeout" => self.connect_idle_timeout = value.get().unwrap(),
			"quic-ping-interval" => self.quic_ping_interval = Some(Duration::from_millis(value.get().unwrap())),
			"quic-keylog" => self.quic_keylog = value.get().unwrap(),
			_ => unreachable!(),
		}
	}

	pub(crate) fn get(&self, name: &str) -> glib::Value {
		match name {
			"connect-version" => self.version.to_value(),
			"connect-websocket-enabled" => self.websocket_enabled.to_value(),
			"connect-tls-insecure" => self.connect_tls_insecure.to_value(),
			"connect-idle-timeout" => self.connect_idle_timeout.to_value(),
			"quic-ping-interval" => duration_millis(self.quic_ping_interval.unwrap_or_default()).to_value(),
			"quic-keylog" => self.quic_keylog.to_value(),
			_ => unreachable!(),
		}
	}

	pub(crate) fn resolve(&self) -> anyhow::Result<(moq_tokio::connect::Config, moq_tokio::quic::Config)> {
		let mut connect = moq_tokio::connect::Config::default();
		connect.version = self
			.version
			.iter()
			.flat_map(|versions| versions.split(','))
			.map(str::trim)
			.filter(|version| !version.is_empty())
			.map(|version| version.parse().map_err(anyhow::Error::msg))
			.collect::<anyhow::Result<_>>()?;
		connect.websocket.enabled = Some(self.websocket_enabled);
		connect.tls.insecure = Some(self.connect_tls_insecure);
		connect.backoff.timeout = Some(moq_tokio::cli::Bound::NONE);
		// Tests sit out short backoffs instead of the real seconds; elements expose none of these.
		#[cfg(test)]
		{
			connect.backoff.initial = Some(Duration::from_millis(10).into());
			connect.backoff.max = Some(Duration::from_millis(50).into());
		}
		let mut quic = moq_tokio::quic::Config::default();
		quic.idle_timeout = self
			.connect_idle_timeout
			.as_deref()
			.map(str::parse)
			.transpose()
			.context("connect-idle-timeout must be a duration (e.g. 10s) or none")?;
		// The millisecond PING property uses zero to derive its interval.
		quic.ping_interval = self
			.quic_ping_interval
			.filter(|interval| !interval.is_zero())
			.map(Into::into);
		quic.keylog = self
			.quic_keylog
			.then(|| std::env::var_os("SSLKEYLOGFILE").unwrap_or_default().into());
		Ok((connect, quic))
	}
}

/// Build the client an element dials with.
pub(crate) fn client(
	connect: moq_tokio::connect::Config,
	quic: moq_tokio::quic::Config,
) -> moq_tokio::Result<moq_tokio::Client> {
	let mut config = moq_tokio::client::Config::from(connect);
	config.quic = quic;
	#[cfg(test)]
	{
		config.healthy = Some(TEST_HEALTHY);
	}
	config.init()
}

/// Wait until the reconnect loop `monitor` follows has closed.
pub(crate) async fn closed(monitor: &moq_tokio::connection::Monitor) {
	use moq_tokio::connection::Phase;
	let mut watch = monitor.lifecycle();
	let mut state = watch.current();
	while !matches!(state.phase, Phase::Closed { .. }) {
		match watch.changed().await {
			Ok(next) => state = next,
			Err(_) => break,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn both_elements_parse_the_same_connection_properties() {
		gst::init().unwrap();
		let elements: [gst::Element; 2] = [
			glib::Object::new::<crate::sink::MoqSink>().upcast(),
			glib::Object::new::<crate::source::MoqSrc>().upcast(),
		];
		for element in elements {
			assert!(element.find_property("versions").is_none());
			assert!(element.find_property("quic-idle-timeout").is_none());
			for prop in properties() {
				let actual = element.find_property(prop.name()).unwrap();
				assert_eq!(actual.value_type(), prop.value_type());
				assert!(actual.flags().contains(gst::PARAM_FLAG_MUTABLE_READY));
			}
			element.set_property("quic-ping-interval", 2_000u64);
			assert_eq!(element.property::<u64>("quic-ping-interval"), 2_000);
			element.set_property("connect-version", " moq-transport-18 , moq-lite-06 ");
			assert_eq!(
				element.property::<String>("connect-version"),
				" moq-transport-18 , moq-lite-06 "
			);
		}
	}

	#[test]
	fn idle_timeout_preserves_the_transport_default() {
		use moq_tokio::cli::Bound;

		let explicit = Duration::from_secs(10);
		for (setting, bound) in [
			(None, None),
			(Some("none"), Some(Bound::NONE)),
			(Some("10s"), Some(explicit.into())),
		] {
			let mut settings = Settings::default();
			settings.set("connect-idle-timeout", &setting.to_value());
			let saved = settings.get("connect-idle-timeout");
			let mut restored = Settings::default();
			restored.set("connect-idle-timeout", &saved);
			// This option is what the QUIC and QMux paths resolve against their own defaults.
			let (_, quic) = restored.resolve().unwrap();
			assert_eq!(quic.idle_timeout, bound);
		}
	}

	#[test]
	fn websocket_fallback_defaults_on_and_turns_off() {
		let mut settings = Settings::default();
		assert!(settings.get("connect-websocket-enabled").get::<bool>().unwrap());
		settings.set("connect-websocket-enabled", &false.to_value());
		assert_eq!(settings.resolve().unwrap().0.websocket.enabled, Some(false));
	}

	/// Automatic reads back as zero while its interval follows the idle timeout.
	#[test]
	fn unset_ping_interval_reads_as_automatic() {
		let mut settings = Settings::default();
		assert_eq!(settings.get("quic-ping-interval").get::<u64>().unwrap(), 0);
		settings.set("connect-idle-timeout", &"30s".to_value());
		assert_eq!(settings.get("quic-ping-interval").get::<u64>().unwrap(), 0);
		assert_eq!(settings.resolve().unwrap().1.resolve().ping_interval, None);
	}

	#[test]
	fn properties_reach_versions_tls_and_quic_config() {
		let mut settings = Settings::default();
		for (name, value) in [
			("connect-version", " moq-transport-18 , moq-lite-06 ".to_value()),
			("connect-tls-insecure", true.to_value()),
			("connect-idle-timeout", "15s".to_value()),
			("quic-ping-interval", 0u64.to_value()),
			("quic-keylog", true.to_value()),
		] {
			settings.set(name, &value);
		}
		let (connect, quic) = settings.resolve().unwrap();
		assert_eq!(
			connect.version,
			["moq-transport-18".parse().unwrap(), "moq-lite-06".parse().unwrap()]
		);
		assert_eq!(connect.tls.insecure, Some(true));
		assert_eq!(connect.backoff.timeout, Some(moq_tokio::cli::Bound::NONE));
		let quic = quic.resolve();
		assert_eq!(quic.idle_timeout, Some(Duration::from_secs(15)));
		assert_eq!(quic.ping_interval, None);
		assert!(quic.keylog.is_some());
		settings.set("connect-version", &"moq-lite-99".to_value());
		assert!(settings.resolve().unwrap_err().to_string().contains("moq-lite-99"));
	}
}
