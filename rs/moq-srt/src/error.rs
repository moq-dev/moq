//! Errors for the SRT ingest gateway.

use std::sync::Arc;

/// Errors produced while ingesting SRT into MoQ.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// Error from the underlying moq-net transport (e.g. publishing into the origin).
	#[error("moq: {0}")]
	Moq(#[from] moq_net::Error),

	/// Error from the moq-mux muxer/demuxer (TS demux on ingest, TS mux on egress).
	#[error("mux: {0}")]
	Mux(#[from] moq_mux::Error),

	/// I/O error from the SRT listener or socket.
	#[error("io: {0}")]
	Io(Arc<std::io::Error>),

	/// The remote resource contains delimiters reserved by the SRT stream-id syntax, or makes a
	/// stream id longer than SRT's 512 bytes.
	#[error("invalid SRT resource: {0}")]
	InvalidResource(String),

	/// A passphrase of this many bytes, outside the 10 to 79 SRT takes.
	#[error("an SRT passphrase is 10 to 79 bytes, not {0}")]
	InvalidPassphrase(usize),

	/// The requested AES key size is not supported by this endpoint yet.
	#[deprecated(note = "listeners enforce every key size, so this is never returned, removed in 0.23")]
	#[error("SRT AES key size {0:?} is not supported")]
	UnsupportedKeySize(crate::KeySize),

	/// Both the deprecated and replacement encryption fields were set.
	#[error("SRT encryption cannot set both `encryption` and deprecated `passphrase`")]
	EncryptionConflict,

	/// The deprecated program selector conflicts with an explicit import mode.
	#[error("SRT import cannot set both `mode` and deprecated `program`")]
	ProgramModeConflict,

	/// Encryption must be selected before the handshake, not while serving it.
	#[error("SRT encryption must be configured during the handshake")]
	EncryptionOnServe,

	/// The caller encrypts, but was accepted without a passphrase, so it was refused.
	#[deprecated(note = "a handshake refusal is `Error::Refused(Refused::Encrypted)`")]
	#[error("the SRT caller encrypts, but no passphrase was given")]
	Encrypted,

	/// The SRT handshake refused the caller, before any media flowed.
	#[error("SRT handshake refused: {0}")]
	Refused(#[from] Refused),

	/// A capped publisher sent MPEG-TS past its [`Import::rate`](crate::Import::rate) cap plus
	/// burst, so the ingest closed the session. `cap` is the sustained rate it exceeded.
	#[error("MPEG-TS exceeded the {} bps cap plus burst", cap.as_bps())]
	#[non_exhaustive]
	RateLimited {
		/// The cap's sustained rate.
		cap: moq_net::bandwidth::Rate,
	},
}

/// Why the SRT handshake refused a caller accepted with a passphrase or without one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Refused {
	/// The caller encrypts with another passphrase.
	#[error("the caller's passphrase is wrong")]
	Passphrase,
	/// The caller sends no keys, but was accepted with a passphrase, or its AES key is shorter
	/// than the [`Encryption::key_size`](crate::Encryption::key_size) it was accepted with. SRT
	/// refuses both with one reason.
	#[error("the caller does not encrypt, or its AES key is shorter than the minimum")]
	Unencrypted,
	/// The caller encrypts, but was accepted without a passphrase.
	#[error("the caller encrypts, but no passphrase was given")]
	Encrypted,
	/// The caller's handshake is malformed or asks for a mode the listener refuses.
	#[error("the caller's handshake is invalid")]
	Invalid,
}

impl From<std::io::Error> for Error {
	fn from(err: std::io::Error) -> Self {
		Error::Io(Arc::new(err))
	}
}

/// Result alias for the SRT ingest gateway.
pub type Result<T> = std::result::Result<T, Error>;
