use serde::{Deserialize, Serialize};
use serde_with::DisplayFromStr;
use tracing::Level;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use url::Url;

/// Tracing log configuration.
#[serde_with::serde_as]
#[derive(Clone, usage_rs::Args, Serialize, Deserialize, Debug)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
pub struct Log {
	/// The level filter to use.
	#[serde_as(as = "DisplayFromStr")]
	#[usage(
		name = "log-level",
		long = "log-level",
		default = "info",
		env = "MOQ_LOG_LEVEL",
		setting = "log.level"
	)]
	pub level: Level,
}

impl Default for Log {
	fn default() -> Self {
		Self { level: Level::INFO }
	}
}

impl Log {
	/// Log at the given level and below.
	pub fn new(level: Level) -> Self {
		Self { level }
	}

	/// The configured level as a filter.
	pub fn level(&self) -> LevelFilter {
		LevelFilter::from_level(self.level)
	}

	/// Install this as the process-wide tracing subscriber.
	///
	/// `RUST_LOG` overrides the configured level. Without the `env-filter` feature it
	/// takes only levels, `target=level`, and field-presence `target[{field}]=level`
	/// directives, and errors on anything else.
	/// Logs go to stderr, or to
	/// logcat on Android. Errors if a subscriber is already installed, so call
	/// it once at startup.
	pub fn init(&self) -> crate::Result<()> {
		let filter = self.filter()?;

		let registry = tracing_subscriber::registry();

		// On Android, route logs to logcat so they can be inspected via ADB/Android Studio.
		// Everywhere else, format to stderr.
		#[cfg(target_os = "android")]
		let registry = {
			let logcat_layer = tracing_android::layer("MoQNative")
				.map_err(|e| crate::Error::Logcat(std::sync::Arc::new(e)))?
				.with_filter(filter);
			registry.with(logcat_layer)
		};

		#[cfg(not(target_os = "android"))]
		let registry = {
			let fmt_layer = tracing_subscriber::fmt::layer()
				.with_writer(std::io::stderr)
				.with_filter(filter);
			registry.with(fmt_layer)
		};

		registry
			.try_init()
			.map_err(|e| crate::Error::SetSubscriber(e.to_string()))?;

		Ok(())
	}

	/// `RUST_LOG`, else the configured level, under [`CAPS`].
	#[cfg(feature = "env-filter")]
	fn filter(&self) -> crate::Result<tracing_subscriber::EnvFilter> {
		let mut filter = tracing_subscriber::EnvFilter::builder()
			.with_default_directive(self.level().into())
			.from_env_lossy();
		for (target, level) in CAPS {
			filter = filter.add_directive(format!("{target}={level}").parse()?);
		}
		Ok(filter)
	}

	/// `RUST_LOG`, else the configured level, under [`CAPS`].
	#[cfg(not(feature = "env-filter"))]
	fn filter(&self) -> crate::Result<tracing_subscriber::filter::Targets> {
		targets(std::env::var("RUST_LOG").ok().as_deref(), self.level())
	}
}

/// The `Targets` filter for a `RUST_LOG` value, else `level`, under [`CAPS`].
///
/// Empty directives, such as a trailing comma leaves, are skipped: `Targets` would read
/// one as a global `error`. `Targets` applies field-presence filters (`target[{field}]`),
/// but would read a span filter (`target[span]`) as a target name that matches nothing,
/// so that is an error.
#[cfg_attr(
	feature = "env-filter",
	allow(dead_code, reason = "only the build without env-filter logs through it")
)]
fn targets(rust_log: Option<&str>, level: LevelFilter) -> crate::Result<tracing_subscriber::filter::Targets> {
	use tracing_subscriber::filter::Targets;

	let directives: Vec<&str> = rust_log
		.unwrap_or_default()
		.split(',')
		.map(str::trim)
		.filter(|directive| !directive.is_empty())
		.collect();
	let span = |directive: &&&str| {
		let selector = directive.split('=').next().unwrap_or_default();
		selector.replacen("[{", "", 1).contains(['[', '{'])
	};
	if let Some(directive) = directives.iter().find(span) {
		return Err(crate::Error::Directive(format!(
			"{directive}: span filters need the moq-tokio `env-filter` feature"
		)));
	}
	let targets = match directives.is_empty() {
		true => Targets::new().with_default(level),
		false => directives.join(",").parse::<Targets>()?,
	};
	Ok(CAPS
		.into_iter()
		.fold(targets, |targets, (target, level)| targets.with_target(target, level)))
}

/// Levels for noisy targets that apply whatever the configured level or `RUST_LOG` says.
const CAPS: [(&str, LevelFilter); 9] = [
	("h2", LevelFilter::WARN),
	("moq_quic", LevelFilter::INFO),
	("moq_tokio::quic::driver", LevelFilter::INFO),
	("tungstenite", LevelFilter::INFO),
	("rustls", LevelFilter::INFO),
	("tracing::span", LevelFilter::OFF),
	("tracing::span::active", LevelFilter::OFF),
	("tokio", LevelFilter::INFO),
	("runtime", LevelFilter::INFO),
];

/// A URL rendered without its credentials, for logging.
///
/// A relay URL routinely carries an auth token in its query (`?jwt=...`), and any
/// URL may carry HTTP userinfo (`https://user:pass@host/`). [`Display`] prints only
/// the scheme, host, port, and path, so wrap every URL headed for a log line.
///
/// ```
/// # use moq_tokio::RedactedUrl;
/// let url = url::Url::parse("https://user:pass@relay.example.com/anon/demo?jwt=secret").unwrap();
/// assert_eq!(RedactedUrl::new(&url).to_string(), "https://relay.example.com/anon/demo");
/// ```
///
/// [`Display`]: std::fmt::Display
#[derive(Clone, Copy)]
pub struct RedactedUrl<'a>(&'a Url);

impl<'a> RedactedUrl<'a> {
	/// Borrow `url` for redacted display.
	pub fn new(url: &'a Url) -> Self {
		Self(url)
	}
}

/// Delegates to [`Display`](std::fmt::Display) so `?redacted` in a log macro can't
/// undo the redaction a derived impl would have printed straight through.
impl std::fmt::Debug for RedactedUrl<'_> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{self}")
	}
}

impl std::fmt::Display for RedactedUrl<'_> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}://", self.0.scheme())?;

		// `host_str` brackets an IPv6 literal and `port` is `None` for the scheme's
		// default, so both render the way `Url`'s own `Display` would.
		if let Some(host) = self.0.host_str() {
			f.write_str(host)?;
			if let Some(port) = self.0.port() {
				write!(f, ":{port}")?;
			}
		}

		f.write_str(self.0.path())
	}
}

#[cfg(test)]
mod tests {
	use super::{RedactedUrl, targets};
	use tracing::level_filters::LevelFilter;
	use url::Url;

	#[test]
	fn targets_fall_back_to_the_level_and_keep_the_caps() {
		for rust_log in [None, Some(""), Some(" , ")] {
			let filter = targets(rust_log, LevelFilter::DEBUG).unwrap();
			assert!(filter.would_enable("moq_net", &tracing::Level::DEBUG), "{rust_log:?}");
			assert!(!filter.would_enable("h2", &tracing::Level::INFO), "{rust_log:?}");
		}
	}

	#[test]
	fn targets_take_rust_log_over_the_level() {
		// The trailing comma must not add a global `error` that hides `info`.
		let filter = targets(Some("info,moq_net=trace,"), LevelFilter::ERROR).unwrap();
		assert!(filter.would_enable("moq_ffi", &tracing::Level::INFO));
		assert!(filter.would_enable("moq_net::session", &tracing::Level::TRACE));
		assert!(!filter.would_enable("moq_quic", &tracing::Level::DEBUG));
	}

	#[test]
	fn targets_refuse_what_they_cannot_apply() {
		// `Targets` would read a span filter as a target name that matches nothing.
		for rust_log in [
			"info,moq_net[session]=debug",
			"moq_net[session{id}]=debug",
			"moq_net=loud",
		] {
			assert!(targets(Some(rust_log), LevelFilter::INFO).is_err(), "{rust_log}");
		}
	}

	#[test]
	fn targets_keep_field_presence_filters() {
		let filter = targets(Some("info,moq_net::client[{version}]=debug"), LevelFilter::ERROR).unwrap();
		assert!(filter.would_enable("moq_ffi", &tracing::Level::INFO));
		assert!(filter.to_string().contains("moq_net::client[{version}]=debug"));
	}

	fn redact(url: &str) -> String {
		RedactedUrl::new(&Url::parse(url).unwrap()).to_string()
	}

	#[test]
	fn drops_query_and_userinfo() {
		let rendered = redact("https://user:pass@relay.example.com/anon/demo?jwt=secret#frag");
		assert_eq!(rendered, "https://relay.example.com/anon/demo");
		for secret in ["jwt", "secret", "user", "pass", "frag"] {
			assert!(!rendered.contains(secret), "{rendered} leaked {secret}");
		}
	}

	#[test]
	fn debug_matches_display() {
		let url = Url::parse("https://user:pass@relay.example.com/anon/demo?jwt=secret").unwrap();
		let redacted = RedactedUrl::new(&url);
		assert_eq!(format!("{redacted:?}"), redacted.to_string());
	}

	#[test]
	fn keeps_the_dial_target() {
		assert_eq!(redact("https://relay.example.com/"), "https://relay.example.com/");
		assert_eq!(
			redact("tcp://relay.example.com:4443/anon"),
			"tcp://relay.example.com:4443/anon"
		);
		assert_eq!(redact("https://[::1]:8443/anon"), "https://[::1]:8443/anon");
		assert_eq!(redact("unix:///run/moq/internal.sock"), "unix:///run/moq/internal.sock");
	}
}
