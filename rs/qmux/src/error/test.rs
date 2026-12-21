use super::*;

#[test]
fn adapter_error_keeps_its_message_and_source() {
	use std::error::Error as _;

	#[derive(Debug, thiserror::Error)]
	#[error("receive failed")]
	struct Adapter(#[source] std::io::Error);

	let failure = Adapter(std::io::Error::other("socket closed"));
	let error = Error::WebSocket(WebSocketError::new(failure));
	assert_eq!(error.to_string(), "receive failed");
	assert_eq!(error.clone().source().unwrap().to_string(), "socket closed");
}

#[cfg(feature = "native")]
mod native {
	use super::*;
	use tokio_tungstenite::tungstenite::{self, http};

	#[test]
	fn preserves_http_status() {
		let response = http::Response::builder()
			.status(http::StatusCode::UNAUTHORIZED)
			.body(None::<Vec<u8>>)
			.unwrap();
		let err = Error::websocket(tungstenite::Error::Http(Box::new(response)));
		assert!(matches!(err, Error::Http(401)));
	}

	#[test]
	fn non_http_preserves_source() {
		let err = Error::websocket(tungstenite::Error::ConnectionClosed);
		assert!(matches!(err, Error::WebSocket(_)));
	}
}
