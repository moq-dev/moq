//! What a connection is compiled for: each [`Route`] is one compiled copy of [`Conn`](super::Conn).

use std::{
	fmt,
	net::IpAddr,
	ops::{Index, IndexMut},
};

use super::{
	Conn,
	multipath::{ManyPath, ManyState},
	paths::{PathMap, PathState},
	spaces::NumberSpaces,
};
use crate::path::{Id as PathId, Local};

/// What a connection is compiled for; each implementor is one compiled copy
///
/// A route holds what only it needs, so another route's state costs it nothing. The crate
/// README says which extensions earn one.
pub(crate) trait Route: Sized + 'static {
	/// How a path is named inside this route
	type Path: Copy + Eq + Default + fmt::Debug + fmt::Display;
	/// One value per path the route can hold
	type Paths<T>: Paths<Self::Path, T>;
	/// A path's packet number spaces
	type Spaces: NumberSpaces;
	/// What only this route keeps for each path
	type PathState: PathState;
	/// What only this route keeps for the whole connection
	type State: fmt::Debug;
	/// Path 0, the one the handshake runs on
	const ZERO: Self::Path;

	/// The path's ID on the wire
	fn id(path: Self::Path) -> PathId;

	/// The path `id` names, or `None` where this route cannot hold it: on the one-path route,
	/// any but path 0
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

	/// [`Self::State`] for a new connection
	fn state() -> Self::State;

	/// Where `path`'s packets leave from: the local IP address its packets arrive at, when the
	/// socket reports it, and the local end it was opened from, or `None` for the socket's default
	fn local(conn: &Conn<Self>, path: Self::Path) -> (Option<IpAddr>, Option<Local>);

	/// Note the local IP address `path`'s packets arrive at
	fn set_local_ip(conn: &mut Conn<Self>, path: Self::Path, ip: Option<IpAddr>);
}

/// One value per path a route can hold, and what the connection asks of them
pub(crate) trait Paths<P, T>: Index<P, Output = T> + IndexMut<P> {
	/// Path 0's value alone, as a connection starts
	fn new(value: T) -> Self;
	fn get(&self, path: P) -> Option<&T>;
	fn get_mut(&mut self, path: P) -> Option<&mut T>;
	fn contains(&self, path: P) -> bool;
	/// The lowest path held, which is the only one without multipath
	fn lowest(&self) -> P;
	fn len(&self) -> usize;
	/// Each path with its value, in path order
	fn iter<'a>(&'a self) -> impl Iterator<Item = (P, &'a T)>
	where
		T: 'a;
	/// [`Self::iter`], to change each value
	fn iter_mut<'a>(&'a mut self) -> impl Iterator<Item = (P, &'a mut T)>
	where
		T: 'a;
	fn values<'a>(&'a self) -> impl Iterator<Item = &'a T>
	where
		T: 'a;
	fn values_mut<'a>(&'a mut self) -> impl Iterator<Item = &'a mut T>
	where
		T: 'a;
	/// Fold every value, without building an iterator where one path is all there is
	fn fold<B>(&self, init: B, f: impl FnMut(B, &T) -> B) -> B;
	/// [`Self::fold`]'s counterpart that changes each value
	fn for_each_mut(&mut self, f: impl FnMut(&mut T));
	/// Each path held, in order
	fn ids(&self) -> impl Iterator<Item = P> + '_;
}

/// A connection with one path
#[derive(Debug)]
pub(crate) struct One;

impl Route for One {
	type Path = OnlyPath;
	type Paths<T> = OnePath<T>;
	type Spaces = [super::spaces::NumberSpace; 3];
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
	fn state() -> OneState {
		OneState { local_ip: None }
	}

	#[inline(always)]
	fn local(conn: &Conn<Self>, _: OnlyPath) -> (Option<IpAddr>, Option<Local>) {
		(conn.route.local_ip, None)
	}

	#[inline(always)]
	fn set_local_ip(conn: &mut Conn<Self>, _: OnlyPath, ip: Option<IpAddr>) {
		conn.route.local_ip = ip;
	}
}

/// What a one-path connection keeps beyond what every connection does
#[derive(Debug)]
pub(crate) struct OneState {
	/// The local IP address its path's packets arrive at, when the socket reports it
	pub(crate) local_ip: Option<IpAddr>,
}

/// A connection that negotiated multipath, on one path or several
#[derive(Debug)]
pub(crate) struct Many;

impl Route for Many {
	type Path = PathId;
	type Paths<T> = PathMap<T>;
	type Spaces = super::spaces::Spaces;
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

	#[inline(always)]
	fn choose_data_path(conn: &mut Conn<Self>) -> PathId {
		conn.choose_data_path()
	}

	fn state() -> ManyState {
		ManyState::new()
	}

	#[inline]
	fn local(conn: &Conn<Self>, path: PathId) -> (Option<IpAddr>, Option<Local>) {
		let p = &conn.paths[path].route;
		(p.local_ip, p.local)
	}

	fn set_local_ip(conn: &mut Conn<Self>, path: PathId, ip: Option<IpAddr>) {
		conn.paths[path].route.local_ip = ip;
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
	fn contains(&self, _: OnlyPath) -> bool {
		true
	}

	#[inline(always)]
	fn lowest(&self) -> OnlyPath {
		OnlyPath
	}

	#[inline(always)]
	fn len(&self) -> usize {
		1
	}

	fn iter<'a>(&'a self) -> impl Iterator<Item = (OnlyPath, &'a T)>
	where
		T: 'a,
	{
		std::iter::once((OnlyPath, &self.0))
	}

	fn iter_mut<'a>(&'a mut self) -> impl Iterator<Item = (OnlyPath, &'a mut T)>
	where
		T: 'a,
	{
		std::iter::once((OnlyPath, &mut self.0))
	}

	fn values<'a>(&'a self) -> impl Iterator<Item = &'a T>
	where
		T: 'a,
	{
		std::iter::once(&self.0)
	}

	fn values_mut<'a>(&'a mut self) -> impl Iterator<Item = &'a mut T>
	where
		T: 'a,
	{
		std::iter::once(&mut self.0)
	}

	#[inline(always)]
	fn fold<B>(&self, init: B, mut f: impl FnMut(B, &T) -> B) -> B {
		f(init, &self.0)
	}

	#[inline(always)]
	fn for_each_mut(&mut self, mut f: impl FnMut(&mut T)) {
		f(&mut self.0)
	}

	fn ids(&self) -> impl Iterator<Item = OnlyPath> + '_ {
		std::iter::once(OnlyPath)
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
	fn contains(&self, path: PathId) -> bool {
		PathMap::contains(self, path)
	}

	#[inline]
	fn lowest(&self) -> PathId {
		PathMap::lowest(self)
	}

	#[inline]
	fn len(&self) -> usize {
		PathMap::len(self)
	}

	fn iter<'a>(&'a self) -> impl Iterator<Item = (PathId, &'a T)>
	where
		T: 'a,
	{
		PathMap::iter(self)
	}

	fn iter_mut<'a>(&'a mut self) -> impl Iterator<Item = (PathId, &'a mut T)>
	where
		T: 'a,
	{
		PathMap::iter_mut(self)
	}

	fn values<'a>(&'a self) -> impl Iterator<Item = &'a T>
	where
		T: 'a,
	{
		PathMap::values(self)
	}

	fn values_mut<'a>(&'a mut self) -> impl Iterator<Item = &'a mut T>
	where
		T: 'a,
	{
		PathMap::values_mut(self)
	}

	#[inline]
	fn fold<B>(&self, init: B, f: impl FnMut(B, &T) -> B) -> B {
		PathMap::fold(self, init, f)
	}

	#[inline]
	fn for_each_mut(&mut self, f: impl FnMut(&mut T)) {
		PathMap::for_each_mut(self, f)
	}

	fn ids(&self) -> impl Iterator<Item = PathId> + '_ {
		PathMap::ids(self)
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
	/// decision. The ceilings are the test layout's, where `StreamsState::scans` adds 16 B to the
	/// connection (7,728 B in production).
	#[test]
	fn one_path_layout() {
		assert!(size_of::<Conn<One>>() <= 7744);
		assert!(size_of::<PathData>() <= 512);
		assert!(size_of::<SentPacket>() <= 128);
		assert!(size_of::<ConnectionMeta>() <= 168);
		// The drivers hold `Connection` by value, so it is no larger than its route.
		assert_eq!(size_of::<Connection>(), size_of::<Conn<One>>());
		// A one-path connection names its path with a one-value type, so its map holds just one.
		assert_eq!(size_of::<OnlyPath>(), 0);
		assert_eq!(size_of::<OnePath<PathData>>(), size_of::<PathData>());
	}
}
