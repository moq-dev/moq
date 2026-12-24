//! A screencast on a portal session the caller opened and owns.

use std::fmt;
use std::future::Future;
use std::os::fd::OwnedFd;
use std::panic::{AssertUnwindSafe, RefUnwindSafe, UnwindSafe};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};

use crate::capture::cursor::Shape;
use crate::capture::{Config, Cursor, Source};
use crate::{Error, encode};

/// How a portal session delivers the mouse cursor, fixed when its sources are selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CursorMode {
	/// Left out of the stream.
	Hidden,
	/// Drawn into each frame.
	Embedded,
	/// Left out of the frames and sent beside them as PipeWire metadata.
	Metadata,
}

impl CursorMode {
	/// Refuse a `cursor` the session's frames cannot show, since only the
	/// session's owner could have chosen another mode.
	pub(crate) fn check(self, cursor: Cursor) -> Result<(), Error> {
		let delivers = match cursor {
			Cursor::Drawn => self == Self::Embedded,
			Cursor::Hidden => self != Self::Embedded,
			Cursor::Separate => self == Self::Metadata,
		};
		if !delivers {
			return Err(Error::Unsupported(format!(
				"Cursor::{cursor:?} on a portal session started with the {self:?} cursor mode"
			)));
		}
		Ok(())
	}
}

/// One screencast stream, as the portal's `Start` response describes it.
///
/// `#[non_exhaustive]`: build it with [`Stream::new`] and set the properties
/// the portal sent, leaving the rest `None`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Stream {
	/// The PipeWire node to capture.
	pub node_id: u32,
	/// The cursor mode passed to `SelectSources`.
	pub cursor: CursorMode,
	/// Matches the stream to the libei region that controls it.
	pub mapping_id: Option<String>,
	/// The top-left corner in the compositor's coordinate space, which may not
	/// be pixels. The portal sends it for monitors only.
	pub position: Option<(i32, i32)>,
	/// The width and height in the compositor's coordinate space. The frames'
	/// pixel size is [`capture::Stream::width`](crate::capture::Stream::width)
	/// by [`height`](crate::capture::Stream::height), which may differ.
	pub size: Option<(i32, i32)>,
}

impl Stream {
	/// Describe a node, with no optional properties.
	pub fn new(node_id: u32, cursor: CursorMode) -> Self {
		Self {
			node_id,
			cursor,
			mapping_id: None,
			position: None,
			size: None,
		}
	}
}

/// Opens the PipeWire remote of a portal session, implemented by its owner.
pub trait Remote: Send + Sync + 'static {
	/// Call the portal's `OpenPipeWireRemote` and return its file descriptor.
	///
	/// Each open of the capture calls this, and the PipeWire connection consumes
	/// the descriptor, so return a new remote every time, not a duplicate of one.
	/// An error ends the capture and reaches its reader unchanged.
	fn open(&self) -> impl Future<Output = Result<OwnedFd, Error>> + Send;
}

/// [`Remote`] behind a pointer, so [`Session`] needs no type parameter.
///
/// Unwind safe although [`Remote`] need not be: a session changes nothing around
/// [`Remote::open`], so a panic there can leave only the caller's own remote inconsistent.
trait ErasedRemote: Send + Sync + UnwindSafe + RefUnwindSafe {
	fn open(&self) -> Pin<Box<dyn Future<Output = Result<OwnedFd, Error>> + Send + '_>>;
}

impl<R: Remote> ErasedRemote for AssertUnwindSafe<R> {
	fn open(&self) -> Pin<Box<dyn Future<Output = Result<OwnedFd, Error>> + Send + '_>> {
		Box::pin(self.0.open())
	}
}

/// What one open of a stream finds that a later open needs.
#[derive(Default)]
pub(crate) struct Carried {
	/// The PipeWire serial of the stream's node, set by the first open.
	pub node: OnceLock<u64>,
	/// The cursor image the compositor last sent, `None` while it shows nothing.
	/// GNOME sends one again only once it changes, reopened or not.
	pub shape: Mutex<Option<Arc<Shape>>>,
}

/// A stream on a started portal session that the caller holds, such as a
/// RemoteDesktop session that also controls the screen.
///
/// The caller owns the session: capture never closes it and never sees its
/// restore token. Once the session ends or the stream's source is gone, so is the
/// capture, with [`Error::SourceUnavailable`].
///
/// Reopen a stream with the same `Session` or a clone, not a new one: it knows the
/// stream's source and its last cursor image, which GNOME does not send again.
///
/// ```
/// use moq_video::capture::{Config, Source, portal};
/// use std::os::fd::OwnedFd;
/// # struct Portal;
/// # impl Portal {
/// #     async fn open_pipewire_remote(&self) -> std::io::Result<OwnedFd> { unimplemented!() }
/// # }
///
/// struct Remote(Portal); // your portal client and its session
///
/// impl portal::Remote for Remote {
///     async fn open(&self) -> Result<OwnedFd, moq_video::Error> {
///         let fd = self.0.open_pipewire_remote().await;
///         fd.map_err(|e| moq_video::Error::SourceUnavailable(e.to_string()))
///     }
/// }
///
/// # let (portal, node_id, mapping_id) = (Portal, 42, None);
/// // From the session's `Start` response, and the mode given to `SelectSources`.
/// let mut stream = portal::Stream::new(node_id, portal::CursorMode::Embedded);
/// stream.mapping_id = mapping_id;
///
/// let mut config = Config::default();
/// config.source = Source::PortalSession(portal::Session::new(stream, Remote(portal)));
/// ```
#[derive(Clone)]
pub struct Session {
	stream: Stream,
	remote: Arc<dyn ErasedRemote>,
	carried: Arc<Carried>,
}

// These were published unwind safe before a source could hold a caller's remote.
const _: () = {
	const fn check<T: UnwindSafe + RefUnwindSafe>() {}
	check::<Source>();
	check::<Config>();
	check::<encode::Capture>();
};

impl Session {
	/// Capture `stream` through the remotes `remote` opens.
	pub fn new(stream: Stream, remote: impl Remote) -> Self {
		Self {
			stream,
			remote: Arc::new(AssertUnwindSafe(remote)),
			carried: Arc::default(),
		}
	}

	/// The stream as the caller described it.
	pub fn stream(&self) -> &Stream {
		&self.stream
	}

	pub(crate) fn carried(&self) -> Arc<Carried> {
		self.carried.clone()
	}

	pub(crate) async fn open_remote(&self) -> Result<OwnedFd, Error> {
		self.remote.open().await
	}
}

impl fmt::Debug for Session {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Session")
			.field("stream", &self.stream)
			.finish_non_exhaustive()
	}
}

/// Sessions are equal when they describe the same stream and share one remote.
impl PartialEq for Session {
	fn eq(&self, other: &Self) -> bool {
		self.stream == other.stream && Arc::ptr_eq(&self.remote, &other.remote)
	}
}
impl Eq for Session {}

#[cfg(test)]
mod test;
