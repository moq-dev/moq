use super::*;

#[test]
fn transport_error_kinds_preserve_stream_and_session_registries() {
	use moq_net::transport::{CloseKind, Error as _};
	let idle = Error::Connection(crate::quic::driver::connection::Error::TimedOut);
	assert_eq!(idle.close_kind(), CloseKind::IdleTimeout);
	assert_eq!(
		super::super::recv::Error::Session(idle.clone()).close_kind(),
		CloseKind::IdleTimeout
	);
	assert_eq!(
		super::super::send::Error::Session(idle).close_kind(),
		CloseKind::IdleTimeout
	);
	assert_eq!(super::super::recv::Error::Evicted.close_kind(), CloseKind::Evicted);
	let local = Error::Connection(crate::quic::driver::connection::Error::LocallyClosed {
		code: 7u32.into(),
		reason: String::new(),
	});
	assert_eq!(local.close_kind(), CloseKind::Closed);
	let session = Error::Closed(7, "session".into());
	assert_eq!(session.session_error(), Some((7, "session".into())));
	assert_eq!(session.stream_error(), None);
	let stream = super::super::recv::Error::Reset(7);
	assert_eq!(stream.session_error(), None);
	assert_eq!(stream.stream_error(), Some(7));
	let close = CloseReason::new(false);
	let header = Error::Write(crate::quic::driver::send::Error::Stopped(close.encode_stream_code(7)));
	assert_eq!(header.stream_error(), Some(7));
	let invalid = Error::Write(crate::quic::driver::send::Error::Stopped(7u32.into()));
	assert_eq!(invalid.stream_error(), None);
}

/// WebTransport keeps the HTTP/3 mapping in both directions, and a code outside its
/// range is not a WebTransport code.
#[test]
fn http3_stream_codes_stay_mapped() {
	let close = CloseReason::new(false);
	let mapped = close.encode_stream_code(5);
	assert_eq!(mapped.into_inner(), web_transport_proto::error_to_http3(5));
	assert_eq!(close.decode_stream_code(mapped), Some(5));
	assert_eq!(close.decode_stream_code(5u32.into()), None);
}

/// Raw QUIC sends the code as is and reads both the raw and the legacy mapped form.
#[test]
fn raw_stream_codes_pass_through() {
	let close = CloseReason::new(true);
	assert_eq!(close.encode_stream_code(5).into_inner(), 5);
	assert_eq!(close.decode_stream_code(5u32.into()), Some(5));
	assert_eq!(close.decode_stream_code(u32::MAX.into()), Some(u32::MAX));

	let legacy = crate::quic::driver::VarInt::try_from(web_transport_proto::error_to_http3(5)).unwrap();
	assert_eq!(close.decode_stream_code(legacy), Some(5));

	// Past u32 and outside the HTTP/3 range: neither form.
	let invalid = crate::quic::driver::VarInt::from_u64(1 << 40).unwrap();
	assert_eq!(close.decode_stream_code(invalid), None);
}

/// WT_SESSION_GONE waits for the session's close reason, and a closed session sends it.
#[test]
fn session_gone_waits_for_the_close() {
	let gone = crate::quic::driver::VarInt::from_u64(WT_SESSION_GONE).unwrap();
	let close = CloseReason::new(false);
	struct Flag(std::sync::atomic::AtomicBool);
	impl std::task::Wake for Flag {
		fn wake(self: std::sync::Arc<Self>) {
			self.0.store(true, std::sync::atomic::Ordering::SeqCst);
		}
	}
	let flag = std::sync::Arc::new(Flag(Default::default()));
	let waiter = kio::Waiter::new(flag.clone().into());
	assert!(matches!(close.poll_session_gone(&waiter, gone), Some(Poll::Pending)));
	assert!(close.poll_session_gone(&waiter, close.encode_stream_code(7)).is_none());

	close.set(Recorded::Peer(Error::Closed(7, "bye".into())));
	assert!(flag.0.load(std::sync::atomic::Ordering::SeqCst));
	assert!(matches!(
		close.poll_session_gone(&waiter, gone),
		Some(Poll::Ready(Error::Closed(7, reason))) if reason == "bye"
	));
	assert_eq!(close.encode_stream_code(7), gone);

	// Raw QUIC has no HTTP/3 code space, so the same number is an application code.
	assert!(CloseReason::new(true).poll_session_gone(&waiter, gone).is_none());
}

/// A peer close maps into WebTransport code space, or is HTTP/3's own failure when its
/// code names none, and raw QUIC passes the code through.
#[test]
fn a_peer_close_decodes_by_mode() {
	use moq_net::transport::Error as _;
	let closed = |code: u64| {
		Error::Connection(crate::quic::driver::connection::Error::ApplicationClosed(
			kuic::ApplicationClose {
				error_code: crate::quic::driver::VarInt::from_u64(code).unwrap(),
				reason: "bye".into(),
			},
		))
	};

	let web = CloseReason::new(false);
	let mapped = web.map(closed(web_transport_proto::error_to_http3(7)));
	assert_eq!(mapped.session_error(), Some((7, "bye".into())));
	let h3 = web.map(closed(0x100));
	assert!(
		matches!(&h3, Error::Http3 { code: 0x100, reason } if reason == "bye"),
		"got {h3:?}"
	);
	assert_eq!(h3.session_error(), None);

	let raw = CloseReason::new(true);
	assert_eq!(raw.map(closed(7)).session_error(), Some((7, "bye".into())));
}
