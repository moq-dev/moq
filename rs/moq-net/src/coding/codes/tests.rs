use super::*;

/// The registry follows the negotiated protocol, not the other way around: a group
/// dropped for being old is a moq-lite code and an INTERNAL_ERROR on the IETF
/// wire, and the same number read back on each wire has to mean what that wire said.
#[test]
fn the_version_picks_the_registry() {
	let lite = crate::Version::lite(lite::Version::Lite05);
	let ietf = crate::Version::ietf(ietf::Version::Draft22);

	assert_eq!(lite.encode_stream_code(&StreamError::Old), StreamError::Old.to_code());
	assert_eq!(ietf.encode_stream_code(&StreamError::Old), ietf::error::INTERNAL_ERROR);

	// Both agree on a cancellation, which is the one code that has to be right.
	assert_eq!(lite.encode_stream_code(&StreamError::Cancel), ietf::error::CANCELLED);
	assert_eq!(ietf.encode_stream_code(&StreamError::Cancel), ietf::error::CANCELLED);

	assert_eq!(lite.decode_stream_code(0x4), StreamError::GoingAway);
	assert_eq!(ietf.decode_stream_code(0x4), StreamError::GoingAway);
}

/// A dropped [`Writer`](super::Writer) resets with a cancellation, and `Drop` cannot
/// carry the bound that would reach the negotiated registry. It does not need one only
/// while every registry we speak agrees on the value, so pin that.
#[test]
fn both_registries_agree_about_a_cancellation() {
	let versions = crate::Versions::default().iter().copied().collect::<Vec<_>>();

	for version in versions {
		assert_eq!(
			version.encode_stream_code(&StreamError::Cancel),
			StreamError::Cancel.to_code(),
			"{version:?} cancels with a different code than the Writer's Drop sends"
		);
	}
}

/// `Closed` also describes virtual streams, so it cannot claim that the transport's
/// connection closed. Native transport adapters supply that metadata themselves.
#[test]
fn a_virtual_stream_close_does_not_claim_the_connection_closed() {
	let version = ietf::Version::Draft18;
	assert!(matches!(version.transport_error(Error::Closed), Error::Transport(_)));
	assert!(matches!(
		version.transport_error(Error::IdleTimeout),
		Error::IdleTimeout
	));
}

/// A session close is not stream-scoped, so it keeps the session registry whichever
/// wire the stream is on.
#[test]
fn a_session_close_keeps_the_session_registry() {
	#[derive(Debug, thiserror::Error)]
	#[error("failed")]
	struct Failed {
		session: Option<u32>,
		stream: Option<u32>,
	}

	impl crate::transport::Error for Failed {
		fn session_error(&self) -> Option<(u32, String)> {
			self.session.map(|code| (code, "closed".to_string()))
		}
		fn stream_error(&self) -> Option<u32> {
			self.stream
		}
	}

	let version = ietf::Version::Draft22;

	// 0x0 ends a session cleanly, but fails a stream.
	assert!(matches!(
		version.transport_error(Failed {
			session: Some(0x0),
			stream: None
		}),
		Error::Session(crate::SessionError::Cancel)
	));
	assert!(matches!(
		version.transport_error(Failed {
			session: None,
			stream: Some(0x0)
		}),
		Error::Stream(StreamError::Internal)
	));

	// A session-level failure still needs the stream's negotiated protocol.
	assert!(matches!(
		version.transport_error(Failed {
			session: Some(0x30),
			stream: None
		}),
		Error::Session(crate::SessionError::Unknown(0x30))
	));
	assert!(matches!(
		lite::Version::Lite07.transport_error(Failed {
			session: Some(0x30),
			stream: None
		}),
		Error::Session(crate::SessionError::Unsupported)
	));

	// Neither: the transport itself failed.
	assert!(matches!(
		version.transport_error(Failed {
			session: None,
			stream: None
		}),
		Error::Transport(_)
	));
}
