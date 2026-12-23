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
	/// Each event on stderr is exactly one line, with every control character but a tab inside it
	/// escaped: a line break as a literal `\n` or `\r`, and ESC as a literal `\x1b`. So a peer's
	/// string can't forge a log line or drive the terminal. Logcat records aren't escaped, since
	/// logcat frames each record itself, and a subscriber you install yourself needs its own
	/// escaping.
	pub fn init(&self) -> crate::Result<()> {
		self.process()?
			.try_init()
			.map_err(|e| crate::Error::SetSubscriber(e.to_string()))?;

		Ok(())
	}

	/// [`init`](Self::init) without forwarding `log` crate records, for a plugin: the process has
	/// one `log` logger, and it is the host's to set, even after loading us.
	#[cfg(feature = "_plugin")]
	pub fn init_tracing(&self) -> crate::Result<()> {
		tracing::subscriber::set_global_default(self.process()?).map_err(|e| crate::Error::SetSubscriber(e.to_string()))
	}

	/// The subscriber for this process: its `RUST_LOG`, logging to stderr or logcat.
	fn process(&self) -> crate::Result<impl tracing::Subscriber + Send + Sync + use<>> {
		let rust_log = std::env::var("RUST_LOG").ok();

		// On Android, route logs to logcat so they can be inspected via ADB/Android Studio.
		// Everywhere else, format to stderr.
		#[cfg(target_os = "android")]
		let output = tracing_android::layer("MoQNative").map_err(|e| crate::Error::Logcat(std::sync::Arc::new(e)))?;
		#[cfg(not(target_os = "android"))]
		let output = output(std::io::stderr);

		self.subscriber(rust_log.as_deref(), output)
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
fn output<W>(writer: W) -> fmt::Layer<Filtered, EscapedFields, OneLine, W>
where
	W: for<'writer> fmt::MakeWriter<'writer> + 'static,
{
	fmt::layer()
		.event_format(OneLine)
		.fmt_fields(EscapedFields)
		.with_writer(writer)
}

/// The default field format, with ESC escaped inside every value.
///
/// Only here can a value's ESC be told from the one that starts our own colours. [`OneLine`]
/// escapes every other control character.
#[cfg(any(not(target_os = "android"), test))]
struct EscapedFields;

#[cfg(any(not(target_os = "android"), test))]
impl<'writer> fmt::FormatFields<'writer> for EscapedFields {
	fn format_fields<R>(&self, writer: fmt::format::Writer<'writer>, fields: R) -> std::fmt::Result
	where
		R: tracing_subscriber::field::RecordFields,
	{
		use tracing_subscriber::field::VisitOutput;

		let mut visitor = EscapedVisitor(fmt::format::DefaultVisitor::new(writer, true));
		fields.record(&mut visitor);
		visitor.0.finish()
	}
}

/// The visitor behind [`EscapedFields`]. The methods it leaves out all call `record_debug`.
#[cfg(any(not(target_os = "android"), test))]
struct EscapedVisitor<'writer>(fmt::format::DefaultVisitor<'writer>);

#[cfg(any(not(target_os = "android"), test))]
impl tracing::field::Visit for EscapedVisitor<'_> {
	/// Already escaped: as a message by `DefaultVisitor`, and as any other field by `str`'s `Debug`.
	fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
		self.0.record_str(field, value);
	}

	/// Already escaped by `DefaultVisitor`, which colours the inside of the value too.
	fn record_error(&mut self, field: &tracing::field::Field, value: &(dyn std::error::Error + 'static)) {
		self.0.record_error(field, value);
	}

	fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
		self.0.record_debug(field, &EscapedValue(value));
	}
}

/// A value whose `Debug` output has each ESC escaped.
#[cfg(any(not(target_os = "android"), test))]
struct EscapedValue<'a>(&'a dyn std::fmt::Debug);

#[cfg(any(not(target_os = "android"), test))]
impl std::fmt::Debug for EscapedValue<'_> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		use std::fmt::Write;

		struct Escaping<'a, 'b>(&'a mut std::fmt::Formatter<'b>);

		impl Write for Escaping<'_, '_> {
			fn write_str(&mut self, text: &str) -> std::fmt::Result {
				for part in text.split_inclusive('\x1b') {
					match part.strip_suffix('\x1b') {
						Some(text) => write!(self.0, "{text}\\x1b")?,
						None => self.0.write_str(part)?,
					}
				}
				Ok(())
			}
		}

		write!(Escaping(f), "{:?}", self.0)
	}
}

/// The default event format, with every control character inside an event escaped but tabs and
/// the ESC of our own colours. [`EscapedFields`] escapes a value's ESC.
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
		let escaped = |c: char| c.is_control() && !matches!(c, '\t' | '\x1b');
		for part in line.split_inclusive(escaped) {
			let Some(control) = part.chars().next_back().filter(|&c| escaped(c)) else {
				writer.write_str(part)?;
				continue;
			};
			writer.write_str(&part[..part.len() - control.len_utf8()])?;
			// Spelled as `tracing-subscriber` spells those it escapes itself.
			match control {
				'\n' => writer.write_str("\\n")?,
				'\r' => writer.write_str("\\r")?,
				c if c.is_ascii() => write!(writer, "\\x{:02x}", u32::from(c))?,
				c => write!(writer, "\\u{{{:x}}}", u32::from(c))?,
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
