use std::future::Future;
use std::net::SocketAddr;
use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
};

#[cfg(target_os = "linux")]
use super::External;
use super::{Config, Socket};
use crate::{Error, Result, Server, abort::AbortOnDrop};

/// A bound group of QUIC workers sharing one port.
///
/// [`Workers::bind`] opens every socket, so a returned value is already
/// listening and a port conflict is an error here rather than a worker that
/// quietly died. Nothing is accepted until [`Workers::split`] hands the group
/// to the caller and each member is served from its own thread.
///
/// ```no_run
/// # async fn example(listen: moq_tokio::listen::Config) -> anyhow::Result<()> {
/// use moq_tokio::worker;
///
/// let mut server = moq_tokio::server::Config::default();
/// server.listen = listen;
/// let workers = worker::Workers::bind(server, worker::Config::new(std::num::NonZeroU16::new(8).unwrap()))?;
/// println!("listening on {}", workers.local_addr());
///
/// // The group owns the threads, so keep it alive as long as you want the
/// // port served.
/// let mut group = workers.split();
/// let mut tasks = Vec::new();
/// for member in group.members() {
///     tasks.push(member.serve(|server| async move {
///         let _ = server.listen().await;
///     }));
/// }
/// group.shutdown().await;
/// # Ok(())
/// # }
/// ```
///
/// `S` is what holds the port: the steered reuseport group this crate binds, or
#[cfg_attr(
	target_os = "linux",
	doc = "the sockets a caller bound ([`ExternalWorkers`](super::ExternalWorkers))."
)]
#[cfg_attr(not(target_os = "linux"), doc = "the sockets a caller bound, on Linux.")]
pub struct Workers<S = kuic_sock::shard::Bound> {
	workers: Vec<Worker>,
	metrics: Vec<crate::quic::Metrics>,
	certificates: crate::tls::Certificates,
	addr: SocketAddr,

	/// The sockets the workers serve. Held for the group's lifetime, so no member
	/// leaves the kernel's group while its siblings serve, and a steered group
	/// keeps the listen port from a second one.
	sockets: S,
}

impl<S> std::fmt::Debug for Workers<S> {
	/// Hand-written because the bound []s are opaque; the member count and
	/// the shared address is what identifies a group anyway.
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Workers")
			.field("workers", &self.workers.len())
			.field("addr", &self.addr)
			.finish()
	}
}

impl Workers {
	/// Bind one socket per worker, on the address `listen` describes.
	///
	/// Returns once every worker is listening. `listen`'s `tcp`/`unix` listeners
	/// are ignored: a group shares one UDP port, and a stream listener cannot be
	/// bound more than once. Serve those from a
	/// [`init_streams`](crate::listen::Config::init_streams) server on the
	/// caller's own runtime.
	///
	/// The group's shared certificate reloads run on the file watcher's thread; see
	/// [`Listen::load`](crate::tls::Listen::load).
	pub fn bind(mut server: crate::server::Config, config: Config) -> Result<Self> {
		// One resolution for the whole group. Each worker resolves its own config
		// otherwise, so a DNS answer that rotates between queries would hand
		// members different addresses and fail the bind on whichever member drew a
		// fresh one.
		let requested = materialize_bind(&mut server.listen)?;

		// The group owns everything a reuseport group has to get right: it takes
		// the port before the first member binds and holds it until the group is
		// dropped, refuses a size the steering filter could not address, and
		// binds one member per slot in the order the kernel numbers them by.
		let group = kuic_sock::shard::bind(requested, config.count).map_err(|err| group_error(err, requested))?;
		Self::from_group(server, group, config.pin)
	}

	/// Serve every member of a reuseport group the caller bound, or adopted from
	/// the process it replaces, one worker per member this process serves.
	///
	/// Like [`Self::bind`], with the group in place of [`Config::count`]: build
	/// one with [`kuic_sock::shard::Config`] or, on Linux, take a predecessor's with
	#[cfg_attr(target_os = "linux", doc = "[`kuic_sock::shard::Bound::adopt`].")]
	#[cfg_attr(not(target_os = "linux"), doc = "`kuic_sock::shard::Bound::adopt`.")]
	/// `server.listen.bind` is replaced with the group's address. The group stays
	/// reachable through [`Self::sockets`], to steer it or hand it on.
	///
	/// Fails if a member was already taken with [`kuic_sock::shard::Bound::member`].
	pub fn from_group(server: crate::server::Config, mut group: kuic_sock::shard::Bound, pin: bool) -> Result<Self> {
		let count = group.count();
		let mut members = Vec::with_capacity(count as usize);
		while let Some(member) = group.member().map_err(crate::quic::Error::BindSocket)? {
			members.push(Socket::Member(member));
		}
		// A member taken before this call has no worker here, yet the group still steers
		// its share of the port to it.
		if members.len() != usize::from(count) {
			return Err(crate::quic::Error::BindSocket(std::io::Error::new(
				std::io::ErrorKind::InvalidInput,
				format!(
					"{} of the group's {count} members were taken before it was served",
					usize::from(count) - members.len()
				),
			))
			.into());
		}
		let addr = group.addr();
		Self::spawn(server, members, addr, group, pin)
	}
}

#[cfg(target_os = "linux")]
impl Workers<External> {
	/// Serve sockets the caller bound, one worker per socket.
	///
	/// Like [`Workers::from_group`], without the steering: whoever bound them delivers each
	/// connection's packets to the worker whose generator issued its connection IDs.
	/// `server.listen.bind` is replaced with their address, and `server.listen.cids` must
	/// be unset, since the sockets come with their own generators.
	pub fn from_external(mut server: crate::server::Config, external: External, pin: bool) -> Result<Self> {
		if server.listen.cids.is_some() {
			return Err(Error::NoBackend(
				"listen.cids must be unset: external worker sockets carry their own generators",
			));
		}
		server.listen.cids = Some(external.cids().clone());
		let members = external
			.members()
			.map_err(crate::quic::Error::BindSocket)?
			.into_iter()
			.zip(0..)
			.map(|(socket, worker)| Socket::External { worker, socket })
			.collect();
		let addr = external.local_addr();
		Self::spawn(server, members, addr, external, pin)
	}
}

impl<S> Workers<S> {
	/// Start a worker on each of `members`, all bound to `addr`, keeping `sockets` for as
	/// long as they run.
	fn spawn(
		mut server: crate::server::Config,
		members: Vec<Socket>,
		addr: SocketAddr,
		sockets: S,
		pin: bool,
	) -> Result<Self> {
		server.listen.require_enabled()?;
		if server.udp.is_some() {
			return Err(Error::NoBackend(
				"server::Config::udp serves a single socket, not a worker group",
			));
		}

		// Loaded once, so every worker serves from the same live resolver.
		server.tls = Some(server.load_tls()?);
		server.listen.tls = Default::default();

		let cores = pin.then(cores).unwrap_or_default();

		// The requested address, with an ephemeral port resolved. A worker group
		// always opens QUIC, including when the source server config also names a
		// stream listener, so the bind is written back for every worker to build.
		server.listen.bind = Some(crate::listen::Bind::Addr(addr));

		let shared = Arc::new(Shared::default());

		let mut workers = Vec::with_capacity(members.len());
		let mut metrics = Vec::with_capacity(members.len());
		let mut certificates = None;

		for member in members {
			// The worker's position in this process, not its slot in the group: a
			// successor serving the second generation pins from the first core too.
			let index = member.worker();
			// `max(1)` because an empty core list means pinning is off, not that
			// there are no workers.
			let core = cores.get(index as usize % cores.len().max(1)).copied();

			let worker = Worker::spawn(server.worker(), member, core, shared.clone())?;

			let bound = worker.server.as_ref().ok_or(Error::NoBackend("no worker server"))?;
			certificates.get_or_insert_with(|| bound.certificates());
			metrics.push(
				bound
					.quic_metrics()
					.ok_or(Error::NoBackend("no QUIC listener configured"))?,
			);
			workers.push(worker);
		}

		tracing::info!(workers = workers.len(), pinned = !cores.is_empty(), %addr, "bound QUIC workers");

		Ok(Self {
			workers,
			metrics,
			// Every worker loads the same certificate files, so any one of them
			// answers for the fingerprint endpoint.
			certificates: certificates.expect("at least one worker"),
			addr,
			sockets,
		})
	}

	/// The sockets the workers serve: by default the reuseport group, to
	/// [steer](kuic_sock::shard::Bound::steer) or, on Linux, hand to a successor with
	#[cfg_attr(target_os = "linux", doc = "[`Bound::handoff`](kuic_sock::shard::Bound::handoff).")]
	#[cfg_attr(not(target_os = "linux"), doc = "`Bound::handoff`.")]
	pub fn sockets(&self) -> &S {
		&self.sockets
	}

	/// The address every worker is bound to.
	pub fn local_addr(&self) -> SocketAddr {
		self.addr
	}

	/// The certificates every worker serves from the same live resolver.
	pub fn certificates(&self) -> crate::tls::Certificates {
		self.certificates.clone()
	}

	/// Live QUIC endpoint counters in worker order.
	pub fn metrics(&self) -> &[crate::quic::Metrics] {
		&self.metrics
	}

	/// Dial from the group's port, on the first worker's socket; see
	/// [`crate::quic::Dialer`]. Its connections run on that worker, and the steering
	/// that brings a connection's packets to its worker brings a dial's replies back to it.
	pub fn dialer(&self) -> crate::quic::Dialer {
		let server = self.workers.first().and_then(|worker| worker.server.as_ref());
		let server = server.expect("a bound group holds every worker's server until split");
		server.dialer().expect("a worker always serves QUIC")
	}

	/// Each worker's runtime in worker order, for the relay to count their tasks.
	#[cfg(feature = "_relay")]
	pub fn runtimes(&self) -> Vec<tokio::runtime::Handle> {
		self.workers.iter().map(|worker| worker.handle.clone()).collect()
	}

	/// How many workers share the port.
	pub fn len(&self) -> usize {
		self.workers.len()
	}

	/// Always false: a bound group has at least one member.
	pub fn is_empty(&self) -> bool {
		self.workers.is_empty()
	}

	/// Hold the sockets as `map` makes them, so an owner can keep groups bound differently
	/// in one place.
	pub fn map_sockets<T>(self, map: impl FnOnce(S) -> T) -> Workers<T> {
		Workers {
			workers: self.workers,
			metrics: self.metrics,
			certificates: self.certificates,
			addr: self.addr,
			sockets: map(self.sockets),
		}
	}

	/// Hand the bound workers to an owning group that serves them together.
	///
	/// Consuming, so a worker serves one server: there is no second split that
	/// hands the same socket out twice. The returned group owns every thread
	/// and retains every socket until serving has stopped, so dropping a
	/// returned server or letting one member's future return cannot resize the
	/// reuseport array out from under its siblings. Serve each member with
	/// [`Member::serve`]: the first member to complete, fail, or cancel ends
	/// serving for the group.
	pub fn split(self) -> Group<S> {
		let shared = match self.workers.first() {
			Some(worker) => worker.shared.clone(),
			None => Arc::new(Shared::default()),
		};

		Group {
			workers: self.workers,
			metrics: self.metrics,
			certificates: self.certificates,
			addr: self.addr,
			sockets: self.sockets,
			shared,
		}
	}

	/// Stop every worker and wait for its threads, off the caller's runtime.
	///
	/// For a bound group that was never split: drops the servers with the
	/// group and releases the port. Prefer splitting and shutting down the
	/// [`Group`] once serving has started.
	pub async fn shutdown(mut self) {
		let threads = signal_workers(&mut self.workers);
		if threads.is_empty() {
			return;
		}

		// Joining blocks, so it goes to the pool that exists for that rather than
		// stalling whichever executor thread happened to run this.
		let _ = crate::runtime::scope(async move { tokio::task::spawn_blocking(move || join(threads)).await }).await;
	}
}

/// The worker-group error for a reuseport group that could not form on `requested`.
// scan:allow(error-branch, edge): maps a backend's or library's error to ours
fn group_error(err: kuic_sock::shard::Error, requested: SocketAddr) -> Error {
	match err {
		kuic_sock::shard::Error::Count { count, max } => Error::WorkerCount { count, max },
		kuic_sock::shard::Error::Overlap { .. } => Error::WorkerOverlap { addr: requested },
		kuic_sock::shard::Error::Resolve(err)
		| kuic_sock::shard::Error::Bind { source: err, .. }
		| kuic_sock::shard::Error::Steer(err) => crate::quic::Error::BindSocket(err).into(),
		err => crate::quic::Error::BindSocket(std::io::Error::other(err)).into(),
	}
}

/// Resolve the one QUIC address shared by every worker and write it back into
/// the per-worker config so a separately configured stream listener cannot
/// make [`Server::build`] treat the worker as stream-only.
fn materialize_bind(listen: &mut crate::listen::Config) -> Result<SocketAddr> {
	listen.require_enabled()?;
	let requested = match listen.bind.as_ref() {
		Some(bind) => bind.resolve().map_err(|err| Error::WorkerResolve(Arc::new(err)))?,
		None => crate::server::DEFAULT_BIND,
	};
	listen.bind = Some(crate::listen::Bind::Addr(requested));
	Ok(requested)
}

#[cfg(test)]
mod invariants;

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn headless_workers_cannot_bind_the_default_port() {
		let mut listen = crate::listen::Config {
			enabled: Some(false),
			..Default::default()
		};
		assert!(matches!(materialize_bind(&mut listen), Err(Error::NoBackend(_))));
	}

	#[test]
	fn stream_bind_does_not_suppress_worker_quic() {
		let mut listen = crate::listen::Config::default();
		listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());

		let requested = materialize_bind(&mut listen).unwrap();
		assert_eq!(requested, crate::server::DEFAULT_BIND);
		assert_eq!(listen.bind, Some(crate::listen::Bind::Addr(requested)));
	}
}

/// An owning group of bound QUIC workers, serving one port together.
///
/// Returned by [`Workers::split`], which consumes the bound workers so each
/// socket is handed out once. The group owns every worker thread and retains
/// every member socket until serving has stopped: dropping a [`Server`] handle
/// or letting one serving future return cannot take one socket out of the
/// reuseport group while its siblings keep serving.
///
/// Serve each member with [`Member::serve`]. The first member whose serving
/// future completes, panics, or is cancelled ends serving for the group: its
/// siblings are stopped and the group is ready to join. Join with
/// [`Group::shutdown`] (off the caller's runtime) or by dropping the group.
pub struct Group<S = kuic_sock::shard::Bound> {
	workers: Vec<Worker>,
	metrics: Vec<crate::quic::Metrics>,
	certificates: crate::tls::Certificates,
	addr: SocketAddr,
	shared: Arc<Shared>,

	/// The sockets the workers serve. Held for the group's lifetime, so no member
	/// leaves the kernel's group while its siblings serve, and a steered group
	/// keeps the listen port from a second one.
	sockets: S,
}

impl<S> std::fmt::Debug for Group<S> {
	/// Hand-written because the bound []s are opaque; the member count and
	/// the shared address is what identifies a group anyway.
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Group")
			.field("workers", &self.workers.len())
			.field("addr", &self.addr)
			.finish()
	}
}

impl<S> Group<S> {
	/// Live QUIC endpoint counters in worker order.
	pub fn metrics(&self) -> &[crate::quic::Metrics] {
		&self.metrics
	}

	/// The address every worker is bound to.
	pub fn local_addr(&self) -> SocketAddr {
		self.addr
	}

	/// The sockets the workers serve: by default the reuseport group, to
	/// [steer](kuic_sock::shard::Bound::steer) or, on Linux, hand to a successor with
	#[cfg_attr(target_os = "linux", doc = "[`Bound::handoff`](kuic_sock::shard::Bound::handoff).")]
	#[cfg_attr(not(target_os = "linux"), doc = "`Bound::handoff`.")]
	pub fn sockets(&self) -> &S {
		&self.sockets
	}

	/// The certificates the workers are serving, tracking hot reloads.
	///
	/// Every member resolves through this same live identity.
	pub fn certificates(&self) -> crate::tls::Certificates {
		self.certificates.clone()
	}

	/// How many workers share the port.
	pub fn len(&self) -> usize {
		self.workers.len()
	}

	/// Always false: a bound group has at least one member.
	pub fn is_empty(&self) -> bool {
		self.workers.is_empty()
	}

	/// Each worker's bound server paired with the thread that has to drive it.
	///
	/// Serve each member with [`Member::serve`], not [`Member::run`]: `serve`
	/// builds the future on the worker's thread from the server and ends the
	/// group when the first member finishes, while `run` is for auxiliary
	/// tasks that must not end serving. Empty after the first call, since a
	/// worker serves one server.
	///
	/// Dropping a returned member is safe but leaves its slot unserved: the
	/// group retains the socket, so the survivors keep their steering, but
	/// nothing accepts the dropped member's share until the group stops.
	pub fn members(&mut self) -> Vec<Member<'_>> {
		self.workers
			.iter_mut()
			.filter_map(|worker| {
				let server = worker.server.take()?;
				Some(Member {
					server,
					spawner: Spawner {
						index: worker.index,
						handle: &worker.handle,
						spawn: &worker.spawn,
						shared: &worker.shared,
					},
				})
			})
			.collect()
	}

	/// Resolve once any serving member has ended the group.
	///
	/// The output itself travels through the [`Member::serve`] handle that ran
	/// it; this is the owner's signal that serving is over and
	/// [`Group::shutdown`] will join cleanly. Pends forever while every member
	/// still serves.
	pub async fn finished(&self) {
		self.shared.stopped().await;
	}

	/// Stop every worker and wait for its threads, off the caller's runtime.
	///
	/// Dropping the group does the same thing, but joins on the calling thread,
	/// which inside an async task is a shared executor thread. Prefer this
	/// wherever there is a runtime to hand the joins to.
	pub async fn shutdown(mut self) {
		let threads = self.signal();
		if threads.is_empty() {
			return;
		}

		// Joining blocks, so it goes to the pool that exists for that rather than
		// stalling whichever executor thread happened to run this.
		let _ = crate::runtime::scope(async move { tokio::task::spawn_blocking(move || join(threads)).await }).await;
	}

	/// Tell every worker to stop and take its thread, leaving nothing for a later
	/// [`Self::shutdown`] or [`Drop`] to join twice.
	fn signal(&mut self) -> Vec<(u16, std::thread::JoinHandle<()>)> {
		signal_workers(&mut self.workers)
	}
}

impl<S> Drop for Group<S> {
	/// Stop every worker and wait for its thread, so the sockets are released
	/// before the group is gone.
	///
	/// Detaching instead would leave threads accepting into a cluster their owner
	/// has finished with, and a replacement group would join the same reuseport
	/// group as the orphans and lose a share of its traffic to them. A no-op after
	/// [`Self::shutdown`], which is the same teardown without the blocking join.
	///
	/// Never joins the calling thread: dropping the group from one of its own
	/// worker tasks detaches that thread instead of deadlocking on it.
	fn drop(&mut self) {
		join(self.signal());
	}
}

/// Tell every worker in `workers` to stop and take its thread.
///
/// Shared by the bound [`Workers`] (never served) and the serving [`Group`]:
/// both own the same threads, and a worker cannot exit while it still holds a
/// live stop sender, so every signal goes out before any join.
fn signal_workers(workers: &mut [Worker]) -> Vec<(u16, std::thread::JoinHandle<()>)> {
	if let Some(shared) = workers.first().map(|worker| worker.shared.clone()) {
		shared.cancel();
	}

	// Every signal first, then the joins: a worker cannot exit while it still
	// holds a live sender, so joining as we go would serialize the teardown.
	for worker in workers.iter_mut() {
		worker.stop.take();
	}

	workers
		.iter_mut()
		.filter_map(|worker| Some((worker.index, worker.thread.take()?)))
		.collect()
}

/// Wait for every worker thread, reporting the ones that panicked.
///
/// Skips the calling thread, which can only happen when the group is dropped
/// from one of its own worker tasks: joining it would deadlock, so it is
/// detached to exit on its own once the stop signal lands.
fn join(threads: Vec<(u16, std::thread::JoinHandle<()>)>) {
	let current = std::thread::current().id();
	for (index, thread) in threads {
		// A handle for the calling thread means this runs on a worker, so
		// drop it to detach instead of deadlocking on a self-join. Forgetting
		// the handle would leave a joinable thread's OS resources behind.
		if thread.thread().id() == current {
			tracing::warn!(index, "QUIC worker group dropped on its own thread; detaching it");
			continue;
		}
		if thread.join().is_err() {
			tracing::error!(index, "QUIC worker panicked");
		}
	}
}

/// What the workers share: the shutdown signal.
///
/// One per group, held by the group and borrowed by every spawner. Cancelling
/// it stops every worker thread.
#[derive(Debug, Default)]
struct Shared {
	shutdown: AtomicBool,
	notify: tokio::sync::Notify,
	/// Let the schedule checker interleave a cancel on either side of the load.
	#[cfg(test)]
	split_polls: bool,
}

impl Shared {
	/// Stop every worker watching this group. Idempotent: the first member to
	/// end serving and an explicit shutdown race here on every teardown.
	fn cancel(&self) {
		if !self.shutdown.swap(true, Ordering::SeqCst) {
			self.notify.notify_waiters();
		}
	}

	/// Resolve once [`cancel`](Self::cancel) has run, whenever that was.
	async fn stopped(&self) {
		loop {
			// Notified observes notify_waiters from creation, even before
			// its first poll. Reading the flag first would open a gap.
			let notified = self.notify.notified();
			#[cfg(test)]
			if self.split_polls {
				tokio::task::yield_now().await;
			}
			if self.shutdown.load(Ordering::SeqCst) {
				return;
			}
			#[cfg(test)]
			if self.split_polls {
				tokio::task::yield_now().await;
			}
			notified.await;
		}
	}
}

/// Cancels the shared group shutdown when the serving future ends.
///
/// Held inside the forwarding future [`Spawner::serve`] spawns, so every way
/// the member ends (return, panic, or abort) stops its siblings. Dropping the
/// outer handle without aborting leaves the task running, so it does not stop
/// the group on its own.
struct CancelOnDrop(Arc<Shared>);

impl Drop for CancelOnDrop {
	fn drop(&mut self) {
		self.0.cancel();
	}
}

/// Spawns onto one worker's thread, for as long as its group is alive.
///
/// The lifetime is the point: it ties what a caller runs to the [`Group`] that
/// owns the thread, so the group is still what starts and stops every member.
#[derive(Clone, Copy, Debug)]
pub struct Spawner<'a> {
	index: u16,
	handle: &'a tokio::runtime::Handle,
	spawn: &'a tokio::sync::mpsc::UnboundedSender<Spawn>,
	shared: &'a Arc<Shared>,
}

/// One bound server paired with the only worker thread that may drive it.
pub struct Member<'a> {
	server: Server,
	spawner: Spawner<'a>,
}

impl Member<'_> {
	/// This member's position in the reuseport group.
	pub fn index(&self) -> u16 {
		self.spawner.index()
	}

	/// Build and drive an auxiliary future on this member's worker thread.
	pub fn run<M, F>(&self, make: M) -> tokio::task::JoinHandle<F::Output>
	where
		M: FnOnce() -> F + Send + 'static,
		F: Future + 'static,
		F::Output: Send + 'static,
	{
		self.spawner.run(make)
	}

	/// Build and drive this member's serving future on its worker thread.
	pub fn serve<M, F>(self, make: M) -> tokio::task::JoinHandle<F::Output>
	where
		M: FnOnce(Server) -> F + Send + 'static,
		F: Future + 'static,
		F::Output: Send + 'static,
	{
		self.spawner.serve(self.server, make)
	}
}

impl Spawner<'_> {
	/// Serve this worker's server, ending the group when the future ends.
	///
	/// The factory crosses the thread boundary with the server, then creates
	/// the future inside the worker's local task set, so the future itself may
	/// be `!Send`. It is a builder rather than a hook: it runs once, to make
	/// the future, and nothing calls back into it afterwards.
	///
	/// Completion, panic, or cancellation of the future stops every sibling:
	/// the group owns termination, so a member that returns while its siblings
	/// serve is the end of serving, not a resized reuseport group. The returned
	/// handle reports what the future returned; dropping it without aborting
	/// leaves the task running.
	fn serve<M, F>(&self, server: Server, make: M) -> tokio::task::JoinHandle<F::Output>
	where
		M: FnOnce(Server) -> F + Send + 'static,
		F: Future + 'static,
		F::Output: Send + 'static,
	{
		let shared = self.shared.clone();
		let (task_tx, task_rx) = tokio::sync::oneshot::channel();
		let spawn = Box::new(move || {
			// The factory runs inside the task, not as the argument to the spawn:
			// panicking while building the future is then the task's panic, not the
			// worker thread's.
			let task = AbortOnDrop::new(tokio::task::spawn_local(async move { make(server).await }));
			// The guard travels with the handle, so every way of losing it from here
			// on (a failed send, a caller that aborts while it is still in flight,
			// the forwarding task below being cancelled) cancels the task instead of
			// detaching it onto the worker.
			let _ = task_tx.send(task);
		});
		let _ = self.spawn.send(spawn);

		// Ending for any reason ends the group. Captured (not created inside
		// the body) so an abort before the first poll still stops the
		// siblings: dropping an unpolled future drops its captures without
		// running any of the body that would have created the guard.
		let cancel = CancelOnDrop(shared.clone());
		self.handle.spawn(crate::runtime::boxed(async move {
			let _cancel = cancel;
			let mut task = task_rx.await.expect("worker stopped before spawning task");
			match (&mut *task).await {
				Ok(output) => output,
				Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
				Err(err) => panic!("worker-local task cancelled: {err}"),
			}
		}))
	}

	/// Build and drive a future on this worker's thread, where its QUIC driver lives.
	///
	/// The factory crosses the thread boundary, then creates the future inside
	/// the worker's local task set, so the future itself may be `!Send`. It is a
	/// builder rather than a hook: it runs once, to make the future, and nothing
	/// calls back into it afterwards.
	///
	/// Auxiliary tasks only: unlike [`Member::serve`] this does not own a
	/// server and ending it does not end the group. The returned handle reports
	/// what the future returned, so a caller can end the process on a worker
	/// that fails, and stands in for the worker-local task itself: a panic in
	/// the factory or the future surfaces through it, and
	/// [`abort`](tokio::task::JoinHandle::abort) cancels the task on the worker.
	/// Dropping the handle does *not* stop the future, since it runs on a thread
	/// of its own; stopping the group does.
	pub fn run<M, F>(&self, make: M) -> tokio::task::JoinHandle<F::Output>
	where
		M: FnOnce() -> F + Send + 'static,
		F: Future + 'static,
		F::Output: Send + 'static,
	{
		let (task_tx, task_rx) = tokio::sync::oneshot::channel();
		let spawn = Box::new(move || {
			// The factory runs inside the task, not as the argument to the spawn:
			// panicking while building the future is then the task's panic, not the
			// worker thread's.
			let task = AbortOnDrop::new(tokio::task::spawn_local(async move { make().await }));
			// The guard travels with the handle, so every way of losing it from here
			// on (a failed send, a caller that aborts while it is still in flight,
			// the forwarding task below being cancelled) cancels the task instead of
			// detaching it onto the worker.
			let _ = task_tx.send(task);
		});
		let _ = self.spawn.send(spawn);

		self.handle.spawn(crate::runtime::boxed(async move {
			let mut task = task_rx.await.expect("worker stopped before spawning task");
			match (&mut *task).await {
				Ok(output) => output,
				Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
				Err(err) => panic!("worker-local task cancelled: {err}"),
			}
		}))
	}

	/// This worker's position in the group, from zero.
	pub fn index(&self) -> u16 {
		self.index
	}
}

/// One worker: a bound [`Server`] and the thread that has to drive it.
///
/// Only ever reached through [`Group::members`], and never owned by the caller
/// alone: the group retains every socket, so a member that is dropped on its
/// own cannot renumber a survivor out from under its connection IDs.
struct Worker {
	server: Option<Server>,
	index: u16,
	handle: tokio::runtime::Handle,
	spawn: tokio::sync::mpsc::UnboundedSender<Spawn>,
	thread: Option<std::thread::JoinHandle<()>>,
	stop: Option<tokio::sync::oneshot::Sender<()>>,
	shared: Arc<Shared>,
}

impl Worker {
	/// Build this worker's server around its socket on the worker thread.
	fn spawn(server: crate::server::Config, member: Socket, core: Option<CoreId>, shared: Arc<Shared>) -> Result<Self> {
		let index = member.worker();
		let (ready_tx, ready_rx) = std::sync::mpsc::channel();
		let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
		let (spawn_tx, spawn_rx) = tokio::sync::mpsc::unbounded_channel();

		let thread = std::thread::Builder::new()
			.name(format!("kuic-{index}"))
			.spawn({
				let shared = shared.clone();
				move || run(member, core, server, ready_tx, stop_rx, spawn_rx, shared)
			})
			.map_err(|err| Error::WorkerStart {
				index,
				source: Arc::new(err),
			})?;

		// A worker that fails to build drops its sender, so report its concrete
		// error when it got far enough to send one.
		let ready = match ready_rx.recv() {
			Ok(ready) => ready,
			Err(_) => {
				let _ = thread.join();
				return Err(Error::WorkerStart {
					index,
					source: Arc::new(std::io::Error::other("worker exited before starting")),
				});
			}
		};

		let Ready { server, addr, handle } = match ready {
			Ok(ready) => ready,
			Err(err) => {
				// The thread is already unwinding to its end; join it so the failure
				// leaves nothing behind.
				let _ = thread.join();
				return Err(err);
			}
		};

		tracing::debug!(index, %addr, "QUIC worker listening");

		Ok(Self {
			server: Some(server),
			index,
			handle,
			spawn: spawn_tx,
			thread: Some(thread),
			stop: Some(stop_tx),
			shared,
		})
	}
}

impl Drop for Worker {
	/// Stop this member and wait for its thread, so it is fully gone before its
	/// owner moves on.
	///
	/// A whole group is torn down by [`Group`], which takes the threads first
	/// and leaves this a no-op. What this covers is partial construction: a
	/// [`Workers::bind`] that fails midway drops the members it already spawned,
	/// and without the join here its error would return while their sockets were
	/// still closing, so an immediate rebind of the same address could join the
	/// half-dead reuseport group and be renumbered when it finished dying.
	fn drop(&mut self) {
		self.stop.take();
		if let Some(thread) = self.thread.take()
			&& thread.join().is_err()
		{
			tracing::error!(index = self.index, "QUIC worker panicked");
		}
	}
}

/// What a worker reports back once it is listening.
struct Ready {
	server: Server,
	addr: SocketAddr,
	handle: tokio::runtime::Handle,
}

/// A future factory that is sent to and invoked by its worker thread.
type Spawn = Box<dyn FnOnce() + Send + 'static>;

/// One worker thread: pin, build the endpoint, report, then park until stopped.
///
/// The runtime is built and entered here, and the [`Server`] is constructed
/// inside it on purpose: the QUIC backend spawns its socket driver where it is
/// built, which is what keeps this worker's packets on this thread. The server
/// is handed back for the owner to build an accept loop from, which
/// [`Spawner::serve`] spawns onto this same runtime.
fn run(
	member: Socket,
	core: Option<CoreId>,
	server: crate::server::Config,
	ready: std::sync::mpsc::Sender<Result<Ready>>,
	stop: tokio::sync::oneshot::Receiver<()>,
	mut spawn: tokio::sync::mpsc::UnboundedReceiver<Spawn>,
	shared: Arc<Shared>,
) {
	let index = member.worker();
	if let Some(core) = core {
		pin(index, core);
	}

	let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
		Ok(runtime) => runtime,
		Err(err) => {
			let _ = ready.send(Err(Error::WorkerStart {
				index,
				source: Arc::new(err),
			}));
			return;
		}
	};

	let built = {
		let _guard = runtime.enter();
		Server::build(server, crate::server::Parts::Worker(member)).and_then(|server| {
			let addr = server
				.local_addr()
				.ok_or(crate::Error::NoBackend("no QUIC listener configured"))?;
			Ok((server, addr))
		})
	};

	let (server, addr) = match built {
		Ok(built) => built,
		Err(err) => {
			let _ = ready.send(Err(err));
			return;
		}
	};
	let closer = server.quic_closer();

	if ready
		.send(Ok(Ready {
			server,
			addr,
			handle: runtime.handle().clone(),
		}))
		.is_err()
	{
		return;
	}

	// Parked, not idle: the runtime has to keep turning for the endpoint driver
	// and whatever the owner spawned. `stop` resolves when its sender drops, and
	// the shared shutdown fires when any serving member ends the group.
	let local = tokio::task::LocalSet::new();
	local.block_on(&runtime, async move {
		tokio::pin!(stop);
		loop {
			tokio::select! {
				_ = &mut stop => break,
				_ = shared.stopped() => break,
				Some(spawn) = spawn.recv() => spawn(),
			}
		}

		// Dropping the runtime drops the endpoint driver with it, so every
		// connection's close has to be sent first. Otherwise a peer only learns
		// the session is gone at its idle timeout.
		if let Some(closer) = closer {
			closer.close().await;
		}
	});
	tracing::debug!(index, "QUIC worker stopped");
}

/// A core to pin a worker to.
type CoreId = kuic_sock::cpu::CoreId;

/// The cores workers may be pinned to; empty disables pinning with a warning.
fn cores() -> Vec<CoreId> {
	kuic_sock::cpu::cores()
}

/// Pin the calling thread to `core`, warning if the platform refuses.
fn pin(index: u16, core: CoreId) {
	if kuic_sock::cpu::pin(core) {
		tracing::debug!(index, core = core.id(), "pinned QUIC worker");
	} else {
		tracing::warn!(index, core = core.id(), "failed to pin QUIC worker");
	}
}
