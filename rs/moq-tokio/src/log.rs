use serde::{Deserialize, Serialize};
use serde_with::DisplayFromStr;
use tracing::Level;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::Registry;
use tracing_subscriber::filter::FilterFn;
#[cfg(any(not(target_os = "android"), test))]
use tracing_subscriber::fmt;
use tracing_subscriber::layer::{Layered, SubscriberExt};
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

/// [`Log`]'s filter.
#[cfg(feature = "env-filter")]
type Filter = tracing_subscriber::EnvFilter;
/// [`Log`]'s filter.
#[cfg(not(feature = "env-filter"))]
type Filter = tracing_subscriber::filter::Targets;

/// The registry under [`Log`]'s filter and [`hides_camera_urls`].
type Filtered = Layered<FilterFn, Layered<Filter, Registry>>;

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
	/// takes only levels and `target=level` directives, and errors on anything else.
	/// Logs go to stderr, or to
	/// logcat on Android. Errors if a subscriber is already installed, so call
	/// it once at startup.
	///
	/// Each event on stderr is exactly one line: a `\n` or `\r` inside it is written as a
	/// literal `\n` or `\r`, so a peer's string can't forge a log line. Logcat records keep
	/// theirs, since logcat frames each record itself, and a subscriber you install yourself
	/// needs its own escaping.
	pub fn init(&self) -> crate::Result<()> {
		let rust_log = std::env::var("RUST_LOG").ok();

		// On Android, route logs to logcat so they can be inspected via ADB/Android Studio.
		// Everywhere else, format to stderr.
		#[cfg(target_os = "android")]
		let subscriber = self.subscriber(
			rust_log.as_deref(),
			tracing_android::layer("MoQNative").map_err(|e| crate::Error::Logcat(std::sync::Arc::new(e)))?,
		)?;
		#[cfg(not(target_os = "android"))]
		let subscriber = self.subscriber(rust_log.as_deref(), output(std::io::stderr))?;

		subscriber
			.try_init()
			.map_err(|e| crate::Error::SetSubscriber(e.to_string()))?;

		Ok(())
	}

	/// What [`init`](Self::init) installs for a `RUST_LOG` value, logging through `output`.
	///
	/// The filter covers the whole subscriber rather than sitting on `output` with `with_filter`:
	/// there, a `log::log_enabled!` it refuses also drops the thread's next event.
	fn subscriber<L>(
		&self,
		rust_log: Option<&str>,
		output: L,
	) -> crate::Result<impl tracing::Subscriber + Send + Sync + use<L>>
	where
		L: tracing_subscriber::Layer<Filtered> + Send + Sync,
	{
		Ok(tracing_subscriber::registry()
			.with(self.filter(rust_log)?)
			.with(FilterFn::new(hides_camera_urls as fn(&tracing::Metadata<'_>) -> bool))
			.with(output))
	}

	/// `RUST_LOG`, else the configured level, under [`CAPS`].
	#[cfg(feature = "env-filter")]
	fn filter(&self, rust_log: Option<&str>) -> crate::Result<Filter> {
		let mut filter = tracing_subscriber::EnvFilter::builder()
			.with_default_directive(self.level().into())
			.parse_lossy(rust_log.unwrap_or_default());
		for (target, level) in CAPS {
			filter = filter.add_directive(format!("{target}={level}").parse()?);
		}
		Ok(filter)
	}

	/// `RUST_LOG`, else the configured level, under [`CAPS`].
	#[cfg(not(feature = "env-filter"))]
	fn filter(&self, rust_log: Option<&str>) -> crate::Result<Filter> {
		targets(rust_log, self.level())
	}
}

/// The `fmt` layer [`Log::init`] logs through, writing to `writer`.
#[cfg(any(not(target_os = "android"), test))]
fn output<W>(writer: W) -> fmt::Layer<Filtered, fmt::format::DefaultFields, OneLine, W>
where
	W: for<'writer> fmt::MakeWriter<'writer> + 'static,
{
	fmt::layer().event_format(OneLine).with_writer(writer)
}

/// The default event format, with every line break inside an event escaped.
///
/// It escapes the finished event rather than wrapping the field formatter's writer:
/// `fmt::format::Writer::new` always turns colours off, and only an event format can turn them
/// back on.
#[cfg(any(not(target_os = "android"), test))]
struct OneLine;

#[cfg(any(not(target_os = "android"), test))]
impl<S, N> fmt::FormatEvent<S, N> for OneLine
where
	S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
	N: for<'writer> fmt::FormatFields<'writer> + 'static,
{
	fn format_event(
		&self,
		ctx: &fmt::FmtContext<'_, S, N>,
		mut writer: fmt::format::Writer<'_>,
		event: &tracing::Event<'_>,
	) -> std::fmt::Result {
		let mut line = String::new();
		fmt::format().with_ansi(writer.has_ansi_escapes()).format_event(
			ctx,
			fmt::format::Writer::new(&mut line),
			event,
		)?;

		// Only the newline that ends the event stays one.
		let line = line.strip_suffix('\n').unwrap_or(&line);
		for part in line.split_inclusive(['\n', '\r']) {
			if let Some(text) = part.strip_suffix('\n') {
				write!(writer, "{text}\\n")?;
			} else if let Some(text) = part.strip_suffix('\r') {
				write!(writer, "{text}\\r")?;
			} else {
				writer.write_str(part)?;
			}
		}
		writeln!(writer)
	}
}

/// The `Targets` filter for a `RUST_LOG` value, else `level`, under [`CAPS`].
///
/// Empty directives, such as a trailing comma leaves, are skipped: `Targets` would read
/// one as a global `error`. A span or field filter is an error: `Targets` would read
/// some forms as a target name that matches nothing.
#[cfg_attr(
	all(feature = "env-filter", not(test)),
	expect(dead_code, reason = "only the build without env-filter logs through it")
)]
fn targets(rust_log: Option<&str>, level: LevelFilter) -> crate::Result<tracing_subscriber::filter::Targets> {
	use tracing_subscriber::filter::Targets;

	let directives: Vec<&str> = rust_log
		.unwrap_or_default()
		.split(',')
		.map(str::trim)
		.filter(|directive| !directive.is_empty())
		.collect();
	if let Some(directive) = directives.iter().find(|directive| directive.contains(['[', '{'])) {
		return Err(crate::Error::Directive(format!(
			"{directive}: span and field filters need the moq-tokio `env-filter` feature"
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
	// `kuic::`, not `kuic`: targets match by prefix, and `kuic` would also cap `kuic_sock`.
	("kuic::", LevelFilter::INFO),
	("moq_tokio::quic::driver", LevelFilter::INFO),
	("tungstenite", LevelFilter::INFO),
	("rustls", LevelFilter::INFO),
	("tracing::span", LevelFilter::OFF),
	("tracing::span::active", LevelFilter::OFF),
	("tokio", LevelFilter::INFO),
	("runtime", LevelFilter::INFO),
];

/// Refuse what `retina::client` logs below `error`: it prints a camera's URLs, whose query may hold
/// a token, at up to `warn`.
///
/// A layer of its own rather than one of [`CAPS`], which a more specific `RUST_LOG` directive, such
/// as `retina::client::parse[{message}]=trace`, outranks.
fn hides_camera_urls(metadata: &tracing::Metadata<'_>) -> bool {
	*metadata.level() == Level::ERROR || !metadata.target().starts_with("retina::client")
}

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
mod test;
