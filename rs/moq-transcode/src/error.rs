//! Error type for the transcoder.

/// Errors returned by `moq-transcode`.
#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// Linger and a session budget use incompatible lifecycle policies.
	#[error("config.linger and config.sessions cannot both be set")]
	LingerWithSessions,

	/// Warm encoders hold sessions a budget keeps for viewers.
	#[error("config.encoder.warm and config.sessions cannot both be set")]
	WarmWithSessions,

	/// The source ended before offering usable media.
	#[error("no transcodable rendition in the source catalog")]
	NoSource,

	/// The chosen source rendition doesn't declare coded dimensions, so rungs
	/// can't be sized or gated against it.
	#[error("source rendition {0:?} is missing codedWidth/codedHeight")]
	SourceDimensions(String),

	/// moq-net transport error.
	#[error(transparent)]
	Net(#[from] moq_net::Error),

	/// moq-mux container/catalog error.
	#[error(transparent)]
	Mux(#[from] moq_mux::Error),

	/// hang catalog/container error.
	#[error(transparent)]
	Hang(#[from] hang::Error),

	/// Video decode/encode error.
	#[error(transparent)]
	Video(#[from] moq_video::Error),

	/// The source catalog declared an invalid frame rate.
	#[error(transparent)]
	Framerate(#[from] moq_video::FrameRateError),

	/// Timestamp overflow converting to the moq microsecond timescale.
	#[error(transparent)]
	TimeOverflow(#[from] moq_net::TimeOverflow),

	/// Frame scaling failure.
	#[error("scale failed: {0}")]
	Scale(String),

	/// Audio decoding, sample conversion or encoding failed.
	#[error(transparent)]
	Audio(#[from] moq_audio::Error),
}
