use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::capture::{self, Config, Source};

/// A remote that records whether it was asked, and refuses.
struct Refuse(Arc<AtomicBool>);

impl Remote for Refuse {
	async fn open(&self) -> Result<OwnedFd, Error> {
		self.0.store(true, Ordering::Relaxed);
		Err(Error::SourceUnavailable("session closed".to_string()))
	}
}

fn config(mode: CursorMode, cursor: Cursor) -> (Config, Arc<AtomicBool>) {
	let asked = Arc::new(AtomicBool::new(false));
	let config = Config {
		source: Source::PortalSession(Session::new(Stream::new(7, mode), Refuse(asked.clone()))),
		cursor,
		..Default::default()
	};
	(config, asked)
}

/// A mode that cannot give the cursor asked for is refused before the caller's
/// session is touched, naming the mode.
#[tokio::test]
async fn a_cursor_the_session_cannot_give_is_unsupported() {
	for (mode, cursor) in [
		(CursorMode::Hidden, Cursor::Drawn),
		(CursorMode::Metadata, Cursor::Drawn),
		(CursorMode::Embedded, Cursor::Hidden),
		(CursorMode::Embedded, Cursor::Separate),
		(CursorMode::Hidden, Cursor::Separate),
	] {
		let (config, asked) = config(mode, cursor);
		match capture::open(&config).await.map(drop) {
			Err(Error::Unsupported(message)) => assert!(message.contains(&format!("{mode:?}")), "{message}"),
			other => panic!("{mode:?} with {cursor:?}: {other:?}"),
		}
		assert!(!asked.load(Ordering::Relaxed));
	}
}

/// Any other pairing reaches the caller's remote, whose own error comes back.
#[tokio::test]
async fn the_remotes_error_reaches_the_caller() {
	for (mode, cursor) in [
		(CursorMode::Embedded, Cursor::Drawn),
		(CursorMode::Hidden, Cursor::Hidden),
		(CursorMode::Metadata, Cursor::Hidden),
		(CursorMode::Metadata, Cursor::Separate),
	] {
		let (config, asked) = config(mode, cursor);
		match capture::open(&config).await.map(drop) {
			Err(Error::SourceUnavailable(message)) => assert_eq!(message, "session closed"),
			other => panic!("{mode:?} with {cursor:?}: {other:?}"),
		}
		assert!(asked.load(Ordering::Relaxed));
	}
}
