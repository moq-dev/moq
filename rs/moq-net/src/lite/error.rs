//! moq-lite's session close boundary.

#[cfg(feature = "async")]
use crate::Error;
use crate::SessionError;

/// The code to close a moq-lite session with.
pub(crate) fn to_session_code(error: &SessionError) -> u32 {
	match error {
		// moq-lite's own range is assigned only by its tables; a code from elsewhere
		// must not pick up a meaning there.
		SessionError::Unknown(0x30..=0x3f) => SessionError::Internal.to_code(),
		error => error.to_code(),
	}
}

/// Close the session at the violation and return the same verdict to the task.
#[cfg(feature = "async")]
pub(super) fn protocol_violation(session: &crate::driver::Transport, reason: impl std::fmt::Display) -> Error {
	use crate::transport::poll::Session as _;
	tracing::warn!(%reason, "MoQ Lite protocol violation");
	session.close(SessionError::ProtocolViolation.to_code(), &reason.to_string());
	Error::ProtocolViolation
}

#[cfg(feature = "async")]
impl<T> crate::coding::Recv<T> {
	/// A truncated Announce Stream loses routing state and ends the session.
	pub(super) fn announce(self) -> Self {
		match self {
			Self::Truncated(_) => Self::Malformed(crate::DecodeError::Short),
			other => other,
		}
	}

	/// Outside Setup, Announce and Auth, a partial FIN cuts only this stream.
	pub(in crate::lite) fn optional(self, session: &crate::driver::Transport) -> Result<Option<T>, Error> {
		match self {
			Self::Message(msg) => Ok(Some(msg)),
			Self::Ended => Ok(None),
			Self::Reset(err, _) | Self::Truncated(err) => Err(err),
			Self::Malformed(err) => Err(protocol_violation(session, err)),
		}
	}

	/// A FIN before the required message ends only this request.
	pub(in crate::lite) fn required(self, session: &crate::driver::Transport) -> Result<T, Error> {
		self.optional(session)?.ok_or_else(|| crate::DecodeError::Short.into())
	}
}

#[cfg(test)]
mod tests;
