//! Protected broadcasts addressed by semantic track names.
//!
//! The application names tracks the way it would in plaintext (`catalog.json`, `video`). These
//! wrappers derive the physical name of each, so only physical names reach `moq-net` and the
//! relays behind it. Stream and datagram tracks are separate namespaces, as in `moq-net`: one
//! semantic name may be both, under one physical name and separate keys.

use std::task::{Poll, ready};

use crate::error::{Error, Result};
use crate::key::{Domain, Keys};
use crate::{Name, datagram, generation, track};

/// The publishing side of a protected broadcast.
///
/// Wraps the `moq-net` broadcast at [`Credential::path`](crate::Credential::path) of the
/// generation's [`broadcast`](generation::Producer::broadcast) name. Announce its route with the
/// generation's [`instance`](generation::Producer::instance) as its identity
/// ([`RouteOptions::with_identity`](moq_net::origin::RouteOptions::with_identity)) once the
/// tracks a subscriber needs first exist. This wrapper cannot see the route: one announced under
/// another identity leads subscribers to derive names the broadcast does not hold and keys that
/// do not open, so they find no track or fail authentication.
#[derive(Clone)]
pub struct Producer {
	inner: moq_net::broadcast::Producer,
	generation: generation::Producer,
}

impl Producer {
	/// Protect `inner` under `generation`.
	pub fn new(inner: moq_net::broadcast::Producer, generation: generation::Producer) -> Self {
		Self { inner, generation }
	}

	/// The generation this broadcast's tracks are protected under.
	pub fn generation(&self) -> &generation::Producer {
		&self.generation
	}

	/// Create the track for `semantic` under its physical name.
	///
	/// A name this generation already produced, even on another broadcast, resumes above
	/// every group start it allocated.
	///
	/// # Errors
	///
	/// [`Error::Identity`] if `semantic` exceeds 65535 bytes. `None` while the broadcast
	/// already holds it.
	pub fn create_track(
		&self,
		semantic: &str,
		info: impl Into<Option<moq_net::track::Info>>,
	) -> Result<Option<track::Producer>> {
		let name = self.generation.name(semantic)?;
		let Some(track) = self.inner.create_track(name.as_str(), info) else {
			return Ok(None);
		};
		self.generation.produce(track, semantic).map(Some)
	}

	/// Reserve the track for `semantic` under its physical name, to accept once it is wanted.
	///
	/// Subscribers wait on the name until the [`track::Request`] is accepted or rejected.
	/// A track served on demand is reserved this way, or answered through [`Self::requests`].
	///
	/// # Errors
	///
	/// Same as [`Self::create_track`].
	pub fn reserve_track(&self, semantic: &str) -> Result<Option<track::Request>> {
		let name = self.generation.name(semantic)?;
		let Some(request) = self.inner.reserve_track(name.as_str()) else {
			return Ok(None);
		};
		match self.generation.claim(semantic, Domain::Group) {
			Ok((keys, _)) => Ok(Some(track::Request::new(request, self.generation.clone(), keys))),
			Err(err) => {
				request.reject(moq_net::Error::Stream(moq_net::StreamError::Cancel));
				Err(err)
			}
		}
	}

	/// Create the datagram track for `semantic` under its physical name.
	///
	/// A name this generation already produced datagrams for, even on another broadcast,
	/// resumes above every datagram timestamp it wrote. A stream track of the same name is
	/// independent.
	///
	/// # Errors
	///
	/// [`Error::Identity`] if `semantic` exceeds 65535 bytes. `None` while the broadcast
	/// already holds a live datagram track of that name.
	pub fn create_datagrams(
		&self,
		semantic: &str,
		info: moq_net::datagram::Info,
	) -> Result<Option<datagram::Producer>> {
		let name = self.generation.name(semantic)?;
		let Some(track) = self.inner.create_datagrams(name.as_str(), info) else {
			return Ok(None);
		};
		self.generation.produce_datagrams(track, semantic).map(Some)
	}

	/// Create a handler for requests to tracks nobody created or reserved, named by their
	/// semantic names.
	pub fn requests(&self) -> Requests {
		Requests {
			inner: self.inner.requests(),
			generation: self.generation.clone(),
		}
	}
}

/// Handles on-demand track creation for a protected broadcast.
///
/// Yields each requested track under its semantic name, as
/// [`moq_net::broadcast::Requests`] does for a plaintext broadcast. A requested name that this
/// generation did not issue, such as one a relay forged or another instance's, is answered as
/// `moq_net::Error::Stream(StreamError::NotFound)` after at most one open, and keeps no state. A name it did issue
/// is claimed only when the handler accepts its request.
#[derive(Clone)]
pub struct Requests {
	inner: moq_net::broadcast::Requests,
	generation: generation::Producer,
}

impl Requests {
	/// The broadcast's static metadata, fixed when it was created.
	pub fn info(&self) -> &moq_net::broadcast::Info {
		self.inner.info()
	}

	/// The next track a consumer requests, as a [`track::Request`] to serve.
	///
	/// # Errors
	///
	/// [`moq_net::Error::Closed`] once the broadcast has ended.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_requested_track(&mut self, waiter: &kio::Waiter) -> Poll<Result<track::Request>> {
		loop {
			let request = ready!(self.inner.poll_requested_track(waiter))?;
			match open(&self.generation, request.name(), Domain::Group) {
				Ok(keys) => {
					let generation = self.generation.clone();
					return Poll::Ready(Ok(track::Request::new(request, generation, keys)));
				}
				Err(_) => request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound)),
			}
		}
	}

	/// Create a handler for requests to datagram tracks nobody created, named by their semantic
	/// names. See [`moq_net::broadcast::Requests::datagrams`].
	pub fn datagrams(&self) -> DatagramRequests {
		DatagramRequests {
			inner: self.inner.datagrams(),
			generation: self.generation.clone(),
		}
	}

	/// Create a consumer that can subscribe to tracks in this broadcast.
	pub fn consume(&self) -> Consumer {
		Consumer::new(self.inner.consume(), self.generation.consumer().clone())
	}

	/// Answer the broadcast's track listings under semantic names, for a handler that knows the
	/// tracks it would serve. See [`moq_net::broadcast::Lister`].
	///
	/// # Errors
	///
	/// [`moq_net::Error::Duplicate`] while another lister exists.
	pub fn lister(&self) -> Result<Lister> {
		Ok(Lister {
			inner: self.inner.lister()?,
			generation: self.generation.clone(),
		})
	}

	/// Resolves once the broadcast ends.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.inner.poll_closed(waiter)
	}

	/// Return true if this is the same broadcast instance.
	pub fn is_clone(&self, other: &Self) -> bool {
		self.inner.is_clone(&other.inner)
	}
}

/// Open a requested physical name to its semantic name's `domain` keys, claiming nothing: the
/// request claims the name only once the handler accepts it.
fn open(generation: &generation::Producer, name: &str, domain: Domain) -> Result<Keys> {
	// Syntax first, so a name that cannot be one costs no open.
	let name: Name = name.parse()?;
	let semantic = generation.open(&name)?;
	generation.keys(&semantic, domain)
}

/// Handles on-demand datagram tracks for a protected broadcast, as [`Requests`] does stream
/// tracks.
///
/// Created by [`Requests::datagrams`]. A requested name this generation did not issue is
/// answered as `moq_net::Error::Stream(StreamError::NotFound)` after at most one open, and keeps no state.
#[derive(Clone)]
pub struct DatagramRequests {
	inner: moq_net::broadcast::DatagramRequests,
	generation: generation::Producer,
}

impl DatagramRequests {
	/// The next datagram track a subscriber asks for, as a [`datagram::Request`] to accept or reject.
	///
	/// # Errors
	///
	/// [`moq_net::Error::Closed`] once the broadcast has ended.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_requested(&mut self, waiter: &kio::Waiter) -> Poll<Result<datagram::Request>> {
		loop {
			let request = ready!(self.inner.poll_requested(waiter))?;
			match open(&self.generation, request.name(), Domain::Datagram) {
				Ok(keys) => {
					let generation = self.generation.clone();
					return Poll::Ready(Ok(datagram::Request::new(request, generation, keys)));
				}
				Err(_) => request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound)),
			}
		}
	}
}

/// A handler's answer to a protected broadcast's listings, taking semantic names and listing
/// their physical names. See [`moq_net::broadcast::Lister`].
pub struct Lister {
	inner: moq_net::broadcast::Lister,
	generation: generation::Producer,
}

impl Lister {
	/// Ready once anyone lists the broadcast.
	///
	/// # Errors
	///
	/// [`moq_net::Error::Closed`] once the broadcast ended.
	pub fn poll_wanted(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		self.inner.poll_wanted(waiter).map_err(Error::Net)
	}

	/// Ready once nobody lists the broadcast.
	///
	/// # Errors
	///
	/// [`moq_net::Error::Closed`] once the broadcast ended.
	pub fn poll_unwanted(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		self.inner.poll_unwanted(waiter).map_err(Error::Net)
	}

	/// List the track for `semantic`, of the kind `info` is: a [`moq_net::track::Info`] or a
	/// [`moq_net::datagram::Info`].
	///
	/// # Errors
	///
	/// [`Error::Identity`] if `semantic` exceeds 65535 bytes, or [`moq_net::Error::Duplicate`]
	/// if this answer already lists that kind and name.
	pub fn add(&self, semantic: &str, info: impl Into<moq_net::broadcast::Listed>) -> Result<()> {
		let name = self.generation.name(semantic)?;
		Ok(self.inner.add(name.as_str(), info)?)
	}

	/// Stop listing the track of `kind` for `semantic`, which left unfinished.
	///
	/// # Errors
	///
	/// [`Error::Identity`] if `semantic` exceeds 65535 bytes, or `moq_net::Error::Stream(StreamError::NotFound)`
	/// if this answer does not list that kind and name.
	pub fn remove(&self, kind: moq_net::broadcast::Kind, semantic: &str) -> Result<()> {
		let name = self.generation.name(semantic)?;
		Ok(self.inner.remove(kind, name.as_str())?)
	}

	/// Stop listing the track of `kind` for `semantic`, which finished.
	///
	/// # Errors
	///
	/// Same as [`Self::remove`].
	pub fn finish(&self, kind: moq_net::broadcast::Kind, semantic: &str) -> Result<()> {
		let name = self.generation.name(semantic)?;
		Ok(self.inner.finish(kind, name.as_str())?)
	}

	/// The answer holds everything this hop knows now; later changes are live.
	pub fn synced(&self) {
		self.inner.synced();
	}

	/// Withdraw the answer: every track it listed, and its sync.
	pub fn clear(&self) {
		self.inner.clear();
	}

	/// End every current reader as if the broadcast ended, and withdraw the answer.
	pub fn end(&self) {
		self.inner.end();
	}

	/// Fail every current reader with `err` and withdraw the answer.
	pub fn abort(&self, err: moq_net::Error) {
		self.inner.abort(err);
	}
}

/// The subscribing side of a protected broadcast.
///
/// Wraps the `moq-net` broadcast found at [`Credential::path`](crate::Credential::path), read under
/// a generation bound to its semantic name and the identity of its route.
#[derive(Clone)]
pub struct Consumer {
	inner: moq_net::broadcast::Consumer,
	generation: generation::Consumer,
}

impl Consumer {
	/// Read `inner` under `generation`.
	pub fn new(inner: moq_net::broadcast::Consumer, generation: generation::Consumer) -> Self {
		Self { inner, generation }
	}

	/// The generation this broadcast's tracks are read under.
	pub fn generation(&self) -> &generation::Consumer {
		&self.generation
	}

	/// A lazy handle to the track for `semantic` under its physical name, as
	/// [`moq_net::broadcast::Consumer::track`] is.
	///
	/// # Errors
	///
	/// [`Error::Identity`] if `semantic` exceeds 65535 bytes, or a net error if the broadcast
	/// has ended or serves no such track, as for any missing track.
	pub fn track(&self, semantic: &str) -> Result<track::Consumer> {
		let name = self.generation.name(semantic)?;
		let track = self.inner.track(name.as_str())?;
		Ok(track::Consumer::new(
			track,
			self.generation.clone(),
			semantic.to_string(),
		))
	}

	/// Read the datagram track for `semantic` under its physical name, live from now.
	///
	/// # Errors
	///
	/// [`Error::Identity`] if `semantic` exceeds 65535 bytes, or a net error if the broadcast
	/// has ended or serves no such datagram track.
	pub fn datagrams(&self, semantic: &str) -> Result<datagram::Consumer> {
		let name = self.generation.name(semantic)?;
		let track = self.inner.datagrams(name.as_str())?;
		self.generation.consume_datagrams(track, semantic)
	}
}

impl std::fmt::Debug for Producer {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("broadcast::Producer")
			.field("generation", &self.generation)
			.finish()
	}
}

impl std::fmt::Debug for Requests {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("broadcast::Requests")
			.field("generation", &self.generation)
			.finish()
	}
}

impl std::fmt::Debug for DatagramRequests {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("broadcast::DatagramRequests")
			.field("generation", &self.generation)
			.finish()
	}
}

impl std::fmt::Debug for Lister {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("broadcast::Lister")
			.field("generation", &self.generation)
			.finish()
	}
}

impl std::fmt::Debug for Consumer {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("broadcast::Consumer")
			.field("generation", &self.generation)
			.finish()
	}
}
