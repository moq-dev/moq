/// Errors returned by `moq-audio`.
///
/// `Clone` so a failure can be reported to more than one observer, matching
/// `hang::Error`, `moq_mux::Error`, and `moq_net::Error`.
#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// An audio consumer's decoder or output setup was refused before subscribing to its track.
	#[error("audio decoder setup refused: {0}")]
	UnsupportedConfig(String),

	/// The requested configuration is outside what the codec or device supports,
	/// e.g. a sample rate, channel count, or frame duration Opus can't encode, or a
	/// capture format the microphone can't deliver. The
	/// caller asked for something impossible; picking different settings fixes it.
	/// This also covers a playout delay beyond the subscribed track's retention;
	/// consumer decoder setup is tagged as [`Self::UnsupportedConfig`] instead.
	#[error("unsupported audio configuration: {0}")]
	Unsupported(String),

	/// No audio device matched the requested selector, or the machine has no
	/// default input. Retrying won't help until the device list changes;
	/// `capture::devices` reports what is available.
	#[error("audio device: {0}")]
	Device(String),

	/// The capture backend failed or delivered nothing: a denied permission, a
	/// device that stopped mid-stream, or a host API error. The configuration may
	/// be fine; the device or its permissions are not.
	#[error("audio capture: {0}")]
	Capture(String),

	/// The playback backend failed: the output device could not be opened, or the
	/// stream stopped and could not be restarted. The device or host API is at
	/// fault, not the configuration; `playback::devices` reports what is
	/// available.
	#[error("audio playback: {0}")]
	Playback(String),

	/// Exclusive audio processing state is already owned by another live
	/// capture or playback handle.
	#[error("audio resource already in use: {0}")]
	Busy(String),

	/// The codec library failed for a reason the configuration does not explain,
	/// such as an allocation or internal error. Other settings are no more likely
	/// to work; the codec itself is at fault.
	#[error("audio codec: {0}")]
	Codec(String),

	/// A packet could not be decoded: truncated, corrupt, or using a codec
	/// feature this build doesn't implement. Only [`decode::Decoder::decode`](crate::decode::Decoder::decode)
	/// returns it, and the decoder stays usable for the next packet;
	/// [`decode::Consumer`](crate::decode::Consumer) drops such a packet itself.
	#[error("audio decode: {0}")]
	Decode(String),

	/// The input buffer was not aligned to its sample or frame size.
	#[error("input buffer length {got} does not match expected {expected}")]
	Misaligned {
		/// The buffer length received, in the units the error's origin documents.
		got: usize,
		/// The buffer length the call accepts, in the units the error's origin documents.
		expected: usize,
	},

	/// A filter chain's plugin failed to load, crashed, or kept missing its
	/// deadline, which the chain bypasses while the audio keeps flowing and
	/// `filter::Status::Failed` carries to its observers. Also a request to a
	/// plugin that is not running or cannot answer it, such as reading its
	/// settings or opening its editor, which leaves the plugin as it was.
	#[error("audio plugin: {0}")]
	Plugin(String),

	/// The sample-rate converter could not be constructed.
	#[error("resample construction: {0}")]
	ResamplerConstruction(String),

	/// The sample-rate converter rejected an input buffer or ratio change.
	#[error("resample: {0}")]
	Resample(String),

	/// hang catalog error.
	#[error(transparent)]
	Hang(#[from] hang::Error),

	/// moq-mux container/transport error.
	#[error(transparent)]
	Mux(#[from] moq_mux::Error),

	/// moq-net transport error.
	#[error(transparent)]
	Net(#[from] moq_net::Error),

	/// Timestamp overflow.
	#[error(transparent)]
	TimeOverflow(#[from] moq_net::TimeOverflow),
}

impl Error {
	/// A subscription's failure, keeping a transport error as [`Error::Net`] as a direct
	/// subscription reports it.
	pub(crate) fn from_mux(err: moq_mux::Error) -> Self {
		match err {
			moq_mux::Error::Moq(err) => Self::Net(err),
			err => Self::Mux(err),
		}
	}
}
