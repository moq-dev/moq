//! Error type for the transcriber.

/// Errors returned by `moq-transcribe`.
#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// The source catalog has no audio rendition the transcriber can decode, local to the source
	/// broadcast.
	#[error("no decodable audio rendition in the source catalog")]
	NoSource,

	/// The Deepgram API key is empty.
	#[error("missing Deepgram API key")]
	MissingKey,

	/// The hosted backend refused the request or broke the stream.
	#[error("transcription backend: {0}")]
	Backend(String),

	/// The hosted backend sent a message this crate could not parse.
	#[error("transcription backend sent an invalid message: {0}")]
	Protocol(String),

	/// moq-net transport error.
	#[error(transparent)]
	Net(#[from] moq_net::Error),

	/// moq-mux container/catalog error.
	#[error(transparent)]
	Mux(#[from] moq_mux::Error),

	/// hang catalog/container error.
	#[error(transparent)]
	Hang(#[from] hang::Error),

	/// Audio decode error.
	#[error(transparent)]
	Audio(#[from] moq_audio::Error),

	/// Timestamp overflow converting between timescales.
	#[error(transparent)]
	TimeOverflow(#[from] moq_net::TimeOverflow),
}
