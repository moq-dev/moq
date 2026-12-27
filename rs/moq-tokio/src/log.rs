use serde::{Deserialize, Serialize};
use serde_with::DisplayFromStr;
use tracing::Level;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::Registry;
use tracing_subscriber::filter::{FilterFn, Targets};
#[cfg(any(not(target_os = "android"), test))]
use tracing_subscriber::fmt;
use tracing_subscriber::layer::{Layer, Layered, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use url::Url;

/// The output format for [`Log`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, usage_rs::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum LogFormat {
	/// One human-readable line per event.
	#[default]
	Text,
	/// One JSON object per event. Requires the `moq-tokio` `json` feature.
	Json,
}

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

	/// The output format. JSON is available to native binaries that enable the `json` feature.
	#[usage(
		long = "log-format",
		env = "MOQ_LOG_FORMAT",
		setting = "log.format",
		value_enum,
		default = "text"
	)]
	pub format: LogFormat,
}

/// The directives from `RUST_LOG`, or the configured level.
#[cfg(feature = "env-filter")]
type Directives = tracing_subscriber::EnvFilter;
#[cfg(not(feature = "env-filter"))]
type Directives = Targets;

/// All subscribers enforce the hard caps, regardless of the reloadable filter.
type Capped = Layered<FilterFn, Registry>;

/// Reload explicit QUIC overrides together with the directives they came from.
type Filter = Layered<QuicCaps, Directives, Capped>;
type Filtered<F = Filter> = Layered<F, Capped>;

/// Changes the level of the subscriber [`Log::init_handle`] installed.
///
/// Dropping it leaves the subscriber logging at its last level.
#[derive(Debug)]
pub struct LogHandle(tracing_subscriber::reload::Handle<Filter, Capped>);

impl LogHandle {
	/// Log at `level` and below from now on. `RUST_LOG` still overrides it, as for [`Log::init`].
	pub fn set_level(&self, level: Level) -> crate::Result<()> {
		let filter = Log::new(level).filter(std::env::var("RUST_LOG").ok().as_deref())?;
		self.0
			.reload(filter)
			.map_err(|e| crate::Error::SetSubscriber(e.to_string()))
	}
}

impl Default for Log {
	fn default() -> Self {
		Self {
			level: Level::INFO,
			format: LogFormat::Text,
		}
	}
}

impl Log {
	/// Log at the given level and below.
	pub fn new(level: Level) -> Self {
		Self {
			level,
			format: LogFormat::Text,
		}
	}

	/// The configured level as a filter.
	pub fn level(&self) -> LevelFilter {
		LevelFilter::from_level(self.level)
	}

	/// Install this as the process-wide tracing subscriber.
	///
	/// `RUST_LOG` overrides the configured level. Without the `env-filter` feature it
	/// takes only levels and `target=level` directives, and errors on anything else.
	/// Noisy dependencies stay capped at a level like `debug`, or when named, as in `rustls=debug`.
	/// Only the QUIC stack logs past its cap when named exactly:
	/// `RUST_LOG=info,kuic::=debug,moq_tokio::quic::driver=debug`. The broader `kuic=debug` does not.
	/// Logs go to stderr, or to
	/// logcat on Android. Errors if a subscriber is already installed, so call
	/// it once at startup.
	///
	/// In text mode, each event on stderr is exactly one line, with every control character but a
	/// tab inside it escaped. A line break is a literal `\n` or `\r`, and ESC is a literal `\x1b`,
	/// so a peer's string can't forge a log line or drive the terminal. In JSON mode, the event is
	/// one JSON line and terminal controls are escaped as JSON `\u` sequences. Selecting JSON
	/// without the `json` feature, or on Android, returns [`crate::Error::LogFormatUnavailable`].
	/// Logcat records aren't escaped, since logcat frames each record itself, and a subscriber you
	/// install yourself needs its own escaping.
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

	/// [`init`](Self::init), returning a handle that changes the level while the process runs.
	///
	/// Events the filter can't rule out up front take a read lock, so prefer `init` when the level is fixed.
	///
	/// 0.23 removes this: [`init`](Self::init) returns the handle instead.
	pub fn init_handle(&self) -> crate::Result<LogHandle> {
		let filter = self.filter(std::env::var("RUST_LOG").ok().as_deref())?;
		let (filter, handle) = tracing_subscriber::reload::Layer::new(filter);
		subscriber(filter, process_output(self)?)
			.try_init()
			.map_err(|e| crate::Error::SetSubscriber(e.to_string()))?;

		Ok(LogHandle(handle))
	}

	/// The subscriber for this process: its `RUST_LOG`, logging to stderr or logcat.
	fn process(&self) -> crate::Result<impl tracing::Subscriber + Send + Sync + use<>> {
		self.subscriber(std::env::var("RUST_LOG").ok().as_deref(), process_output(self)?)
	}

	/// What [`init`](Self::init) installs for a `RUST_LOG` value, logging through `output`.
	fn subscriber<L>(
		&self,
		rust_log: Option<&str>,
		output: L,
	) -> crate::Result<impl tracing::Subscriber + Send + Sync + use<L>>
	where
		L: tracing_subscriber::Layer<Filtered> + Send + Sync,
	{
		Ok(subscriber(self.filter(rust_log)?, output))
	}

	fn filter(&self, rust_log: Option<&str>) -> crate::Result<Filter> {
		#[cfg(feature = "env-filter")]
		let directives = Directives::builder()
			.with_default_directive(self.level().into())
			.parse_lossy(rust_log.unwrap_or_default());
		#[cfg(not(feature = "env-filter"))]
		let directives = targets(rust_log, self.level())?;

		// Only plain directives that name QUIC raise the ceiling. The full filter still
		// decides whether to log, including any span and field directives.
		let overrides = rust_log
			.unwrap_or_default()
			.split(',')
			.map(str::trim)
			.filter(|directive| !directive.contains(['[', '{']))
			.filter_map(|directive| directive.parse::<Targets>().ok())
			.flatten()
			.filter(|(target, _)| names_quic(target))
			.collect();
		Ok(directives.and_then(QuicCaps(overrides)))
	}
}

/// The registry under `filter`, a [`Filter`] or a layer holding one, logging through `output`.
///
/// The filter covers the whole subscriber rather than sitting on `output` with `with_filter`:
/// there, a `log::log_enabled!` it refuses also drops the thread's next event.
fn subscriber<F, L>(filter: F, output: L) -> impl tracing::Subscriber + Send + Sync + use<F, L>
where
	F: tracing_subscriber::Layer<Capped> + Send + Sync,
	L: tracing_subscriber::Layer<Filtered<F>> + Send + Sync,
{
	tracing_subscriber::registry()
		.with(FilterFn::new(within_caps as fn(&tracing::Metadata<'_>) -> bool))
		.with(filter)
		.with(output)
}

/// Where this process logs: logcat on Android, so ADB and Android Studio show it, else stderr.
fn process_output<F>(log: &Log) -> crate::Result<Box<dyn Layer<Filtered<F>> + Send + Sync + 'static>>
where
	F: tracing_subscriber::Layer<Capped> + Send + Sync,
{
	#[cfg(target_os = "android")]
	{
		if log.format == LogFormat::Json {
			return Err(crate::Error::LogFormatUnavailable(
				"JSON logging is not supported on Android",
			));
		}
		let output = tracing_android::layer("MoQNative").map_err(|e| crate::Error::Logcat(std::sync::Arc::new(e)))?;
		return Ok(Box::new(output));
	}

	#[cfg(not(target_os = "android"))]
	match log.format {
		LogFormat::Text => Ok(Box::new(output(std::io::stderr))),
		LogFormat::Json => {
			#[cfg(feature = "json")]
			{
				Ok(Box::new(json_output(std::io::stderr)))
			}
			#[cfg(not(feature = "json"))]
			{
				Err(crate::Error::LogFormatUnavailable(
					"JSON logging requires the moq-tokio `json` feature",
				))
			}
		}
	}
}

/// The `fmt` layer [`Log::init`] logs through, writing to `writer`.
#[cfg(any(not(target_os = "android"), test))]
fn output<S, W>(writer: W) -> fmt::Layer<S, EscapedFields, OneLine, W>
where
	S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
	W: for<'writer> fmt::MakeWriter<'writer> + 'static,
{
	fmt::layer()
		.event_format(OneLine)
		.fmt_fields(EscapedFields)
		.with_writer(writer)
}

/// The JSON formatter with the same terminal-safety guarantee as [`OneLine`].
#[cfg(all(feature = "json", any(not(target_os = "android"), test)))]
#[derive(Debug, Default, Clone, Copy)]
struct JsonFormat;

#[cfg(all(feature = "json", any(not(target_os = "android"), test)))]
impl<S, N> fmt::FormatEvent<S, N> for JsonFormat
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
		tracing_subscriber::fmt::format().json().with_ansi(false).format_event(
			ctx,
			fmt::format::Writer::new(&mut line),
			event,
		)?;

		for part in line.split_inclusive(|c: char| matches!(c, '\x7f' | '\u{80}'..='\u{9f}')) {
			let Some(control) = part
				.chars()
				.next_back()
				.filter(|&c| matches!(c, '\x7f' | '\u{80}'..='\u{9f}'))
			else {
				writer.write_str(part)?;
				continue;
			};
			writer.write_str(&part[..part.len() - control.len_utf8()])?;
			write!(writer, "\\u{:04x}", u32::from(control))?;
		}
		Ok(())
	}
}

/// JSON output with event fields nested below `fields` (the tracing-subscriber default).
#[cfg(all(feature = "json", any(not(target_os = "android"), test)))]
fn json_output<S, W>(writer: W) -> impl tracing_subscriber::Layer<S> + Send + Sync
where
	S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
	W: for<'writer> fmt::MakeWriter<'writer> + Send + Sync + 'static,
{
	fmt::layer()
		.event_format(JsonFormat)
		.fmt_fields(fmt::format::JsonFields::new())
		.with_ansi(false)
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

/// The `Targets` filter for a `RUST_LOG` value, else `level`.
///
/// Empty directives, such as a trailing comma leaves, are skipped: `Targets` would read
/// one as a global `error`. A span or field filter is an error: `Targets` would read
/// some forms as a target name that matches nothing.
#[cfg_attr(
	all(feature = "env-filter", not(test)),
	expect(dead_code, reason = "only the build without env-filter logs through it")
)]
fn targets(rust_log: Option<&str>, level: LevelFilter) -> crate::Result<Targets> {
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
	Ok(match directives.is_empty() {
		true => Targets::new().with_default(level),
		false => directives.join(",").parse()?,
	})
}

fn in_module(target: &str, module: &str) -> bool {
	target
		.strip_prefix(module)
		.is_some_and(|suffix| suffix.is_empty() || suffix.starts_with("::"))
}

fn is_quic(target: &str) -> bool {
	in_module(target, "kuic") || in_module(target, "moq_tokio::quic::driver")
}

/// Whether a `RUST_LOG` directive for `target` names the QUIC stack closely enough to lift its cap:
/// `kuic::` or a module under it, not the broader `kuic`.
fn names_quic(target: &str) -> bool {
	target.starts_with("kuic::") || in_module(target, "moq_tokio::quic::driver")
}

/// Broad levels stop at info for QUIC, even under a parent directive like `kuic=trace` or
/// `moq_tokio=trace`.
#[derive(Debug)]
struct QuicCaps(Targets);

impl Layer<Capped> for QuicCaps {
	fn enabled(&self, metadata: &tracing::Metadata<'_>, _: tracing_subscriber::layer::Context<'_, Capped>) -> bool {
		*metadata.level() <= Level::INFO
			|| !is_quic(metadata.target())
			|| self.0.would_enable(metadata.target(), metadata.level())
	}
}

/// The most each target and its submodules can log, whatever the configured level or `RUST_LOG` says.
const CAPS: [(&str, LevelFilter); 7] = [
	("h2", LevelFilter::WARN),
	// The handshake traces the whole request, including any JWT in the query.
	("tungstenite", LevelFilter::INFO),
	("rustls", LevelFilter::INFO),
	("tracing::span", LevelFilter::OFF),
	("tracing::span::active", LevelFilter::OFF),
	("tokio", LevelFilter::INFO),
	("runtime", LevelFilter::INFO),
];

/// Keep caps outside the reloadable filter, where a more specific directive could override them.
fn within_caps(metadata: &tracing::Metadata<'_>) -> bool {
	hides_camera_urls(metadata)
		&& CAPS
			.iter()
			.all(|&(target, cap)| *metadata.level() <= cap || !in_module(metadata.target(), target))
}

/// Refuse what `retina::client` logs below `error`: it prints camera URLs, whose query may hold a token.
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
