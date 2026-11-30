//! ktmp session configs on kio's ambient clock, so simulated time drives the
//! timestamps a session stamps its own messages with, as it drives the rest of the gateway.

use std::sync::Arc;
use std::time::Duration;

use ktmp::sessions::{ClientSessionConfig, ServerSessionConfig};

/// kio's ambient clock, measured from when it was made.
struct Kio(kio::clock::Instant);

impl ktmp::time::Clock for Kio {
	fn now(&self) -> Duration {
		self.0.elapsed()
	}
}

fn kio() -> Arc<dyn ktmp::time::Clock> {
	Arc::new(Kio(kio::clock::now()))
}

/// A server session config on kio's clock.
pub(crate) fn server() -> ServerSessionConfig {
	ServerSessionConfig {
		clock: kio(),
		..ServerSessionConfig::new()
	}
}

/// A client session config on kio's clock.
pub(crate) fn client() -> ClientSessionConfig {
	ClientSessionConfig {
		clock: kio(),
		..ClientSessionConfig::new()
	}
}

#[cfg(test)]
mod tests {
	use ktmp::time::RtmpTimestamp;

	/// A session's own messages carry simulated time, not the host's.
	#[kio::test]
	async fn sessions_stamp_kio_time() {
		let (mut session, _) = ktmp::sessions::ServerSession::new(super::server()).unwrap();
		kio::clock::sleep(std::time::Duration::from_millis(12_345)).await;
		let (_, stamp) = session.send_ping_request().unwrap();
		assert_eq!(stamp, RtmpTimestamp::new(12_345));
		// RTMP timestamps wrap every 2^32 milliseconds.
		kio::clock::sleep(std::time::Duration::from_millis(1 << 32)).await;
		let (_, stamp) = session.send_ping_request().unwrap();
		assert_eq!(stamp, RtmpTimestamp::new(12_345));

		let (mut session, _) = ktmp::sessions::ClientSession::new(super::client()).unwrap();
		kio::clock::sleep(std::time::Duration::from_millis(1_000)).await;
		let (_, stamp) = session.send_ping_request().unwrap();
		assert_eq!(stamp, RtmpTimestamp::new(1_000));
	}
}
