/// Why a TS import or export stopped.
///
/// A packet lost or flagged by the transport error indicator is not one: the importer counts
/// the unit it breaks in its [`stats`](super::stats) and carries on. An intact packet, header,
/// or unit that does not parse is one: [`Error::Malformed`].
#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// A PAT listed more than one program, and the import was not told which one to take.
	///
	/// Importing them all onto one broadcast would put unrelated clocks on one timeline, so the
	/// import stops instead. Pick one with [`Import::with_program`](super::Import::with_program), or
	/// import each as its own broadcast with [`Programs`](super::Programs).
	#[error("transport stream carries {} programs ({})", .programs.len(), list(.programs))]
	MultiplePrograms {
		/// The program numbers the PAT lists, in PAT order.
		programs: Vec<u16>,
	},

	/// The PAT does not list the program the import was told to take.
	#[error("transport stream has no program {program}; its PAT lists {}", list(.programs))]
	MissingProgram {
		/// The selected program number.
		program: u16,
		/// The program numbers the PAT lists, in PAT order.
		programs: Vec<u16>,
	},

	/// The source's clock stepped onto another timeline, or its PAT named another program, so
	/// what follows is another broadcast. [`Republish`](super::Republish) carries on into a new
	/// identity instead.
	#[error("the source {0}; what follows is a new broadcast")]
	Restarted(super::Step),

	/// The input ended before it declared anything to publish.
	#[error("input ended before {0}")]
	Empty(&'static str),

	/// The input breaks the MPEG-TS or a codec's rules past what the import or export recovers
	/// from: a TS byte stream for an import, a broadcast's catalog and frames for an export.
	#[error("{0}")]
	Malformed(String),

	/// The input is well-formed but needs what this import or export does not carry, such as a
	/// codec, a layout change, or more buffer or rate than its configuration allows.
	#[error("{0}")]
	Unsupported(String),

	/// A passthrough's catalog extension carries no `mpegts` section to list its track in.
	#[error("a passthrough lists its track in the `mpegts` section, which the catalog extension does not carry")]
	NoMpegtsSection,

	/// A passthrough was fed packets other than 188 bytes.
	///
	/// A 192-byte source (BDAV M2TS, a four-byte timestamp before each packet) or a 204-byte one
	/// (Reed-Solomon parity after each) is refused rather than reframed, since dropping those bytes
	/// would break the byte identity passthrough exists for.
	#[error("transport stream uses {0}-byte packets; passthrough carries 188-byte packets only")]
	PacketSize(usize),

	/// A passthrough object did not contain whole TS packets on the sync-byte grid.
	#[error("MPEG-TS object must contain whole 188-byte packets starting with sync bytes")]
	InvalidObject,

	/// The clock PID carried no PCR across more bytes than a group may hold.
	///
	/// Those bytes cannot be timed, and holding them for a PCR that may never come is unbounded.
	#[error("no PCR on PID {pid} for {bytes} bytes")]
	PcrGap {
		/// The clock PID.
		pid: u16,
		/// The bytes waiting on a PCR.
		bytes: u64,
	},

	/// Parsing the media or publishing it failed.
	#[error(transparent)]
	Mux(Box<crate::Error>),
}

/// A result whose failure is a TS [`Error`].
pub(super) type Result<T, E = Error> = std::result::Result<T, E>;

fn list(programs: &[u16]) -> String {
	programs.iter().map(u16::to_string).collect::<Vec<_>>().join(", ")
}

impl From<crate::Error> for Error {
	/// A TS error that crossed into [`crate::Error`] comes back out as itself.
	fn from(err: crate::Error) -> Self {
		match err {
			crate::Error::Ts(err) => err,
			err => Self::Mux(Box::new(err)),
		}
	}
}

/// Every error of the schedule is about what the multiplex or a receiver has room for.
pub(super) fn unscheduled(err: kodecs_mpegts::schedule::Error) -> Error {
	Error::Unsupported(err.to_string())
}

/// Translate diagnostics privately. The engine's types never appear in the public API.
pub(super) fn engine(err: kodecs_mpegts::Error) -> Error {
	use kodecs_mpegts::{Error as E, LimitKind, VideoTimingKind};
	match err {
		E::Malformed(message) => Error::Malformed(message),
		E::MultiplePrograms { programs } => Error::MultiplePrograms { programs },
		E::MissingProgram { program, programs } => Error::MissingProgram { program, programs },
		E::InvalidObject => Error::InvalidObject,
		E::PacketSize(size) => Error::PacketSize(size),
		E::MissingClock { when } => Error::Unsupported(format!(
			"{when} without a PAT and PMT naming the MPEG-TS PCR PID, and the catalog declares no `pcrPid`; import with `--pcr-pid` to declare it"
		)),
		E::VideoTiming {
			kind: VideoTimingKind::UnsupportedMultilayer,
			..
		}
		| E::Limit(LimitKind::ReleaseClockBuffer) => Error::Unsupported(err.to_string()),
		E::VideoTiming { .. } | E::MissingTimestampAnchor | E::Limit(_) => Error::Malformed(err.to_string()),
		err => Error::Unsupported(err.to_string()),
	}
}

// Remove this shipped conversion and the dependency in 0.23.
impl From<mpeg2ts::Error> for Error {
	fn from(err: mpeg2ts::Error) -> Self {
		Self::Malformed(crate::error::message(err))
	}
}

/// Every error a TS function's `?` meets on its way to [`Error::Mux`].
macro_rules! mux_errors {
	($($ty:ty),* $(,)?) => {
		$(
			impl From<$ty> for Error {
				fn from(err: $ty) -> Self {
					crate::Error::from(err).into()
				}
			}
		)*
	};
}

mux_errors!(
	moq_net::Error,
	moq_net::TimeOverflow,
	hang::Error,
	crate::codec::aac::Error,
	crate::codec::aac::adts::Error,
	crate::codec::annexb::Error,
	crate::codec::h264::Error,
	crate::codec::h265::Error,
	crate::codec::legacy::Error,
	crate::codec::opus::Error,
	crate::container::MissingKeyframe,
	crate::container::TimestampRewind,
	crate::jitter::Error,
);

/// [`Error::Malformed`], formatted.
macro_rules! malformed {
	($($arg:tt)*) => {
		$crate::container::ts::Error::Malformed(format!($($arg)*))
	};
}

/// [`Error::Unsupported`], formatted.
macro_rules! unsupported {
	($($arg:tt)*) => {
		$crate::container::ts::Error::Unsupported(format!($($arg)*))
	};
}

/// Return [`Error::Malformed`], formatted.
macro_rules! bail {
	($($arg:tt)*) => {
		return Err($crate::container::ts::error::malformed!($($arg)*).into())
	};
}

/// Return [`Error::Malformed`], formatted, unless `cond` holds.
macro_rules! ensure {
	($cond:expr, $($arg:tt)*) => {
		if !$cond {
			$crate::container::ts::error::bail!($($arg)*);
		}
	};
}

/// Return [`Error::Unsupported`], formatted.
macro_rules! bail_unsupported {
	($($arg:tt)*) => {
		return Err($crate::container::ts::error::unsupported!($($arg)*).into())
	};
}

/// Return [`Error::Unsupported`], formatted, unless `cond` holds.
macro_rules! ensure_supported {
	($cond:expr, $($arg:tt)*) => {
		if !$cond {
			$crate::container::ts::error::bail_unsupported!($($arg)*);
		}
	};
}

pub(super) use {bail, bail_unsupported, ensure, ensure_supported, malformed, unsupported};

/// A missing value as [`Error::Malformed`].
pub(super) trait Context<T> {
	/// `msg` when the value is missing.
	fn context(self, msg: &str) -> Result<T>;
}

impl<T> Context<T> for Option<T> {
	fn context(self, msg: &str) -> Result<T> {
		self.ok_or_else(|| Error::Malformed(msg.to_string()))
	}
}
