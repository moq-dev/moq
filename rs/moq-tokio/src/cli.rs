//! Answering a Usage parse result when the generated `parse()` cannot own the process.
//!
//! [`usage_rs::render_failure`] renders [`usage_rs::Error::Help`], `HelpAll` and `Version`
//! as an empty string: they are questions rather than failures, and the generated
//! `parse()` is expected to take them first. A binary that parses more than once
//! never reaches that code, so it has to answer them itself. Both shapes exist here:
//! a TOML merge (the `toml` feature) that layers CLI, env, and file with recorded provenance, and
//! moq-cli's repeated `--` stage grammar. [`Duration`] parses the human-readable
//! values used by those flags and TOML keys, and [`Bound`] a limit `none` turns off.

pub(crate) mod bound;
pub(crate) mod duration;
#[cfg(feature = "toml")]
mod merge;

use std::ffi::OsStr;

pub use bound::Bound;
pub use duration::Duration;
#[cfg(feature = "toml")]
pub use merge::{FileSource, Merge};

/// Provenance for CLI and environment settings, including file settings with `toml`.
///
/// The underlying resolution retains values so the merge can apply precedence, but callers only
/// need to ask where a setting came from. Keeping that resolution behind this type makes a traced
/// configuration unable to print URLs, credentials, or other resolved values by accident.
#[derive(Clone, Default)]
pub struct Origins(Option<usage_rs::config::Resolved>);

impl From<usage_rs::config::Resolved> for Origins {
	fn from(resolved: usage_rs::config::Resolved) -> Self {
		Self(Some(resolved))
	}
}

impl Origins {
	/// Return the origin of the winning value for a dotted setting key.
	pub fn origin_key(&self, key: &str) -> Option<&usage_rs::config::Origin> {
		self.0.as_ref()?.origin_key(key)
	}
}

impl PartialEq for Origins {
	fn eq(&self, _: &Self) -> bool {
		true
	}
}

impl std::fmt::Debug for Origins {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("Origins(..)")
	}
}

/// What a Usage parse result asks the process to do.
#[non_exhaustive]
pub enum Answer {
	/// Someone asked a question. Print it to stdout and exit 0.
	Question(String),
	/// The command line was wrong. Print it to stderr and exit 2, as clap does.
	Failure(String),
}

impl Answer {
	/// The text to print.
	pub fn message(&self) -> &str {
		match self {
			Self::Question(text) | Self::Failure(text) => text,
		}
	}

	/// Whether this is a question rather than a failure.
	pub fn is_question(&self) -> bool {
		matches!(self, Self::Question(_))
	}

	/// Print to the right stream and exit with the matching status.
	pub fn exit(self) -> ! {
		match self {
			Self::Question(text) => {
				print!("{text}");
				std::process::exit(0)
			}
			Self::Failure(text) => {
				eprint!("{text}");
				std::process::exit(2)
			}
		}
	}
}

/// Render a Usage parse error into the output and exit status it asks for.
///
/// `root` is the command the spec is rooted at, which a help request needs in order
/// to render the page for the route the words actually took.
pub fn answer(
	spec: &usage_rs::argv::spec::Spec<'_>,
	root: &usage_rs::Command<'_>,
	argv: &[&OsStr],
	mut err: usage_rs::Error<'_, '_>,
) -> Answer {
	use usage_rs::help::{Page, Style};

	// Usage echoes a rejected value whole, and a URL that failed to parse never reached
	// `RedactedUrl`, so its credentials, query tokens, or path stream key would print.
	// The flag and reason say what was wrong; the user already has what they typed.
	// scan:allow(error-branch, api): usage's help and argument answers, which arrive as errors
	if let usage_rs::Error::InvalidValue(invalid) = &mut err {
		invalid.value = "[redacted]".into();
	}

	let page = |cmd, want, style| usage_rs::help::page(spec, root, argv, cmd, want, style).unwrap_or_default();

	// scan:allow(error-branch, api): usage's help and argument answers, which arrive as errors
	match err {
		usage_rs::Error::Help { cmd, long } => {
			let want = if long { Page::Long } else { Page::Short };
			Answer::Question(page(cmd, want, Style::auto()))
		}
		usage_rs::Error::HelpAll { cmd } => Answer::Question(page(cmd, Page::All, Style::auto())),
		// Not a request: `arg_required_else_help` found nothing to do. clap prints the
		// short page to stderr and exits 2, and so does this.
		usage_rs::Error::MissingArgsHelp { cmd } => Answer::Failure(page(cmd, Page::Short, Style::auto_stderr())),
		usage_rs::Error::Version { long } => {
			let bin = spec.bin.unwrap_or(spec.name);
			let version = if long {
				spec.long_version.or(spec.version)
			} else {
				spec.version.or(spec.long_version)
			}
			.unwrap_or_default();
			Answer::Question(format!("{bin} {version}\n"))
		}
		err => Answer::Failure(usage_rs::render_failure(spec, argv, &err)),
	}
}
