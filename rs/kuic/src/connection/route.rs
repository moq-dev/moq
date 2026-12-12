//! What a connection is compiled for: each [`Route`] is one compiled copy of [`Conn`].

use std::{
	fmt,
	net::IpAddr,
	ops::{Index, IndexMut},
};

use super::{
	Conn,
	multipath::{ManyPath, ManyState},
	paths::{PathMap, PathState},
	spaces::{NumberSpace, NumberSpaces, Spaces},
	timer::Timer,
};
use crate::{
	Instant,
	path::{Id as PathId, Local},
};

/// What a connection is compiled for; each implementor is one compiled copy
///
/// A route holds what only it needs, so another route's state costs it nothing. The crate
/// README says which extensions earn one.
pub(crate) trait Route: Sized + 'static {
	/// How a path is named inside this route
	type Path: Copy + Eq + Ord + Default + fmt::Debug + fmt::Display;
	/// One value per path the route can hold
	type Paths<T>: Paths<Self::Path, T>;
	/// How a path keeps its packet number spaces
	type Spaces: NumberSpaces;
	/// What only this route keeps for each path
	type PathState: PathState;
	/// What only this route keeps for the whole connection
	type State: fmt::Debug;
	/// Path 0, the one the handshake runs on
	const ZERO: Self::Path;

	/// The path's ID on the wire
	fn id(path: Self::Path) -> PathId;

	/// The path `id` names, or `None` where this route cannot hold it: on the one-path route, any
	/// but path 0
	fn path(id: PathId) -> Option<Self::Path>;

	/// The connection as the many-path route, which only that route is, so what this returns
	/// guards code the one-path route compiles out
	fn many(conn: &mut Conn<Self>) -> Option<&mut Conn<Many>>;

	/// [`Self::many`] to read
	fn many_ref(conn: &Conn<Self>) -> Option<&Conn<Many>>;

	/// The path carrying data
	fn data_path(conn: &Conn<Self>) -> Self::Path;

	/// Choose the path to carry data now, moving it there if that changed
	fn choose_data_path(conn: &mut Conn<Self>) -> Self::Path;

	/// Whether a path besides the data path may owe frames of its own (`ManyState::others_owe`):
	/// never on the one-path route
	fn others_may_owe(conn: &Conn<Self>) -> bool;

	/// [`Self::State`] for a new connection
	fn state() -> Self::State;

	/// The local IP address `path`'s packets arrive at, when the socket reports it, or `None`
	/// for the socket's default
	fn local(conn: &Conn<Self>, path: Self::Path) -> Option<IpAddr>;

	/// Note the local IP address `path`'s packets arrive at
	fn set_local_ip(conn: &mut Conn<Self>, path: Self::Path, ip: Option<IpAddr>);

	/// The local end `path` leaves from, which the driver maps to a socket and an interface, or
	/// `None` for the socket's default: always, but for a path this end opened
	fn local_handle(conn: &Conn<Self>, path: Self::Path) -> Option<Local>;

	/// The first packet number `path` received in the current key phase, while the previous
	/// phase's keys are kept; packet numbers order packets within one path alone
	fn phase_start(conn: &Conn<Self>, path: Self::Path) -> Option<u64>;

	/// The connection was lost: wake who waits on what only this route reports
	fn lost(conn: &mut Conn<Self>);

	/// Hold `path`'s sends until `at`, or release them with `None`: each path keeps its own
	/// deadline, so one path's send never moves another's
	fn set_pacing(conn: &mut Conn<Self>, path: Self::Path, at: Option<Instant>);
}

/// One value per path a route can hold, and what the connection asks of them
pub(crate) trait Paths<P, T>: Index<P, Output = T> + IndexMut<P> {
	/// Path 0's value alone, as a connection starts
	fn new(value: T) -> Self;
	/// `path`'s value, unless it holds none
	fn get(&self, path: P) -> Option<&T>;
	/// [`Self::get`] to change
	fn get_mut(&mut self, path: P) -> Option<&mut T>;
	/// How many paths it holds
	fn len(&self) -> usize;
	/// The lowest path held, which is the only one without multipath
	fn lowest(&self) -> P;
	/// The lowest path held above `path`, which need not be held itself, so a caller can visit
	/// each path while what it does to one opens or closes another
	fn after(&self, path: P) -> Option<P>;
	/// The lowest path above `above`, or of all without it, whose value `f` picks
	fn find(&self, above: Option<P>, f: impl FnMut(P, &T) -> bool) -> Option<P>;
	/// Fold every value, without building an iterator where one path is all there is
	fn fold<B>(&self, init: B, f: impl FnMut(B, &T) -> B) -> B;
	/// [`Self::fold`]'s counterpart that changes each value
	fn for_each_mut(&mut self, f: impl FnMut(&mut T));
	/// Each path with its value to change, in path order
	fn iter_mut<'a>(&'a mut self) -> impl Iterator<Item = (P, &'a mut T)>
	where
		T: 'a;
}

/// A connection with one path
#[derive(Debug)]
pub(crate) struct One;

impl Route for One {
	type Path = OnlyPath;
	type Paths<T> = OnePath<T>;
	type Spaces = [NumberSpace; 3];
	type PathState = ();
	type State = OneState;
	const ZERO: OnlyPath = OnlyPath;

	#[inline(always)]
	fn id(_: OnlyPath) -> PathId {
		PathId::ZERO
	}

	#[inline(always)]
	fn path(id: PathId) -> Option<OnlyPath> {
		(id == PathId::ZERO).then_some(OnlyPath)
	}

	#[inline(always)]
	fn many(_: &mut Conn<Self>) -> Option<&mut Conn<Many>> {
		None
	}

	#[inline(always)]
	fn many_ref(_: &Conn<Self>) -> Option<&Conn<Many>> {
		None
	}

	#[inline(always)]
	fn data_path(_: &Conn<Self>) -> OnlyPath {
		OnlyPath
	}

	#[inline(always)]
	fn choose_data_path(_: &mut Conn<Self>) -> OnlyPath {
		OnlyPath
	}

	#[inline(always)]
	fn others_may_owe(_: &Conn<Self>) -> bool {
		false
	}

	#[inline(always)]
	fn state() -> OneState {
		OneState { local_ip: None }
	}

	#[inline(always)]
	fn local(conn: &Conn<Self>, _: OnlyPath) -> Option<IpAddr> {
		conn.route.local_ip
	}

	#[inline(always)]
	fn set_local_ip(conn: &mut Conn<Self>, _: OnlyPath, ip: Option<IpAddr>) {
		conn.route.local_ip = ip;
	}

	#[inline(always)]
	fn local_handle(_: &Conn<Self>, _: OnlyPath) -> Option<Local> {
		None
	}

	#[inline(always)]
	fn phase_start(_: &Conn<Self>, _: OnlyPath) -> Option<u64> {
		None
	}

	#[inline(always)]
	fn lost(_: &mut Conn<Self>) {}

	/// The one path's deadline is the connection's pacing timer
	#[inline(always)]
	fn set_pacing(conn: &mut Conn<Self>, _: OnlyPath, at: Option<Instant>) {
		match at {
			Some(at) => conn.timers.set(Timer::Pacing, at),
			None => conn.timers.stop(Timer::Pacing),
		}
	}
}

/// What a one-path connection keeps beyond what every connection does
#[derive(Debug)]
pub(crate) struct OneState {
	/// The local IP address its path's packets arrive at, when the socket reports it
	pub(crate) local_ip: Option<IpAddr>,
}

/// A connection that negotiated multipath, which may run several paths
#[derive(Debug)]
pub(crate) struct Many;

impl Route for Many {
	type Path = PathId;
	type Paths<T> = PathMap<T>;
	type Spaces = Spaces;
	type PathState = ManyPath;
	type State = ManyState;
	const ZERO: PathId = PathId::ZERO;

	#[inline(always)]
	fn id(path: PathId) -> PathId {
		path
	}

	#[inline(always)]
	fn path(id: PathId) -> Option<PathId> {
		Some(id)
	}

	#[inline(always)]
	fn many(conn: &mut Conn<Self>) -> Option<&mut Conn<Many>> {
		Some(conn)
	}

	#[inline(always)]
	fn many_ref(conn: &Conn<Self>) -> Option<&Conn<Many>> {
		Some(conn)
	}

	#[inline(always)]
	fn data_path(conn: &Conn<Self>) -> PathId {
		conn.route.data_path
	}

	/// The current one, which moves only when it closes ([`Conn::move_data_path`]) until failover
	/// ranks the paths (`quest/m3/quic-multipath/failover-and-api.md`)
	#[inline(always)]
	fn choose_data_path(conn: &mut Conn<Self>) -> PathId {
		conn.route.data_path
	}

	#[inline(always)]
	fn others_may_owe(conn: &Conn<Self>) -> bool {
		conn.route.others_owe
	}

	fn state() -> ManyState {
		ManyState::default()
	}

	#[inline]
	fn local(conn: &Conn<Self>, path: PathId) -> Option<IpAddr> {
		conn.paths[path].route.local_ip
	}

	fn set_local_ip(conn: &mut Conn<Self>, path: PathId, ip: Option<IpAddr>) {
		conn.paths[path].route.local_ip = ip;
	}

	#[inline]
	fn local_handle(conn: &Conn<Self>, path: PathId) -> Option<Local> {
		// A lone path is the one asked for, which needs no lookup by ID
		match conn.paths.len() == 1 {
			true => conn.paths.first().route.local,
			false => conn.paths.get(path)?.route.local,
		}
	}

	#[inline]
	fn phase_start(conn: &Conn<Self>, path: PathId) -> Option<u64> {
		conn.paths.get(path)?.route.phase_start
	}

	fn lost(conn: &mut Conn<Self>) {
		conn.route.path_waiters.wake();
	}

	#[inline]
	fn set_pacing(conn: &mut Conn<Self>, path: PathId, at: Option<Instant>) {
		if let Some(p) = conn.paths.get_mut(path) {
			p.route.pacing = at;
		}
	}
}

/// The path of a [`One`] connection, a type with one value, so no other path can be named
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct OnlyPath;

impl fmt::Display for OnlyPath {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		fmt::Display::fmt(&PathId::ZERO, f)
	}
}

/// The value a [`One`] connection keeps for its path
#[derive(Debug)]
pub(crate) struct OnePath<T>(pub(crate) T);

impl<T> Index<OnlyPath> for OnePath<T> {
	type Output = T;

	#[inline(always)]
	fn index(&self, _: OnlyPath) -> &T {
		&self.0
	}
}

impl<T> IndexMut<OnlyPath> for OnePath<T> {
	#[inline(always)]
	fn index_mut(&mut self, _: OnlyPath) -> &mut T {
		&mut self.0
	}
}

impl<T> Paths<OnlyPath, T> for OnePath<T> {
	#[inline(always)]
	fn new(value: T) -> Self {
		Self(value)
	}

	#[inline(always)]
	fn get(&self, _: OnlyPath) -> Option<&T> {
		Some(&self.0)
	}

	#[inline(always)]
	fn get_mut(&mut self, _: OnlyPath) -> Option<&mut T> {
		Some(&mut self.0)
	}

	#[inline(always)]
	fn len(&self) -> usize {
		1
	}

	#[inline(always)]
	fn lowest(&self) -> OnlyPath {
		OnlyPath
	}

	#[inline(always)]
	fn after(&self, _: OnlyPath) -> Option<OnlyPath> {
		None
	}

	#[inline(always)]
	fn find(&self, above: Option<OnlyPath>, mut f: impl FnMut(OnlyPath, &T) -> bool) -> Option<OnlyPath> {
		(above.is_none() && f(OnlyPath, &self.0)).then_some(OnlyPath)
	}

	#[inline(always)]
	fn fold<B>(&self, init: B, mut f: impl FnMut(B, &T) -> B) -> B {
		f(init, &self.0)
	}

	#[inline(always)]
	fn for_each_mut(&mut self, mut f: impl FnMut(&mut T)) {
		f(&mut self.0)
	}

	#[inline(always)]
	fn iter_mut<'a>(&'a mut self) -> impl Iterator<Item = (OnlyPath, &'a mut T)>
	where
		T: 'a,
	{
		std::iter::once((OnlyPath, &mut self.0))
	}
}

impl<T> Paths<PathId, T> for PathMap<T> {
	#[inline]
	fn new(value: T) -> Self {
		PathMap::new(PathId::ZERO, value)
	}

	#[inline]
	fn get(&self, path: PathId) -> Option<&T> {
		PathMap::get(self, path)
	}

	#[inline]
	fn get_mut(&mut self, path: PathId) -> Option<&mut T> {
		PathMap::get_mut(self, path)
	}

	#[inline]
	fn len(&self) -> usize {
		PathMap::len(self)
	}

	#[inline]
	fn lowest(&self) -> PathId {
		PathMap::lowest(self)
	}

	#[inline]
	fn after(&self, path: PathId) -> Option<PathId> {
		PathMap::after(self, path)
	}

	#[inline]
	fn find(&self, above: Option<PathId>, f: impl FnMut(PathId, &T) -> bool) -> Option<PathId> {
		PathMap::find(self, above, f)
	}

	#[inline]
	fn fold<B>(&self, init: B, f: impl FnMut(B, &T) -> B) -> B {
		PathMap::fold(self, init, f)
	}

	#[inline]
	fn for_each_mut(&mut self, f: impl FnMut(&mut T)) {
		PathMap::for_each_mut(self, f)
	}

	fn iter_mut<'a>(&'a mut self) -> impl Iterator<Item = (PathId, &'a mut T)>
	where
		T: 'a,
	{
		PathMap::iter_mut(self)
	}
}

#[cfg(all(test, target_pointer_width = "64"))]
mod tests {
	use super::*;
	use crate::{
		connection::{Conn, Connection, paths::PathData, spaces::SentPacket},
		endpoint::ConnectionMeta,
	};

	/// The one-path route's records stay within the budgets they had before routes, so a route
	/// added later cannot grow what every connection holds unnoticed: raising one is a measured
	/// decision. The ceilings are the test layout's, where `StreamsState::scans` adds 16 B that
	/// padding may hide: a connection is 7,664 B here and in a production build, which this test
	/// cannot see and `tests/layout.rs` holds, so a field added to the connection is measured in
	/// both. The path holds its 56 B `kongest::Delivery` counters, which moved out of BBR3's boxed
	/// state (1,344 B to 1,296 B).
	#[test]
	fn one_path_layout() {
		assert!(size_of::<Conn<One>>() <= 7664);
		assert!(size_of::<PathData>() <= 568);
		assert!(size_of::<SentPacket>() <= 128);
		assert!(size_of::<ConnectionMeta>() <= 168);
		// The drivers hold `Connection` by value, so it is no larger than its route.
		assert_eq!(size_of::<Connection>(), size_of::<Conn<One>>());
		// A one-path connection names its path with a one-value type, so its map holds just one.
		assert_eq!(size_of::<OnlyPath>(), 0);
		assert_eq!(size_of::<OnePath<PathData>>(), size_of::<PathData>());
	}
}
