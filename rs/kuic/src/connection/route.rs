//! What a connection is compiled for: each [`Route`] is one compiled copy of [`Conn`](super::Conn).

use std::ops::{Index, IndexMut};

/// What a connection is compiled for; each implementor is one compiled copy
///
/// A route holds what only it needs, so another route's state costs it nothing. The crate
/// README says which extensions earn one.
pub(crate) trait Route {
	/// How a path is named inside this route
	type Path: Copy;
	/// One value per path the route can hold
	type Paths<T>: Index<Self::Path, Output = T> + IndexMut<Self::Path>;
}

/// A connection with one path
#[derive(Debug)]
pub(crate) struct One;

impl Route for One {
	type Path = OnlyPath;
	type Paths<T> = OnePath<T>;
}

/// The path of a [`One`] connection, a type with one value, so no other path can be named
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OnlyPath;

/// The value a [`One`] connection keeps for its path
#[derive(Debug)]
pub(crate) struct OnePath<T>(pub(crate) T);

impl<T> Index<OnlyPath> for OnePath<T> {
	type Output = T;

	fn index(&self, _: OnlyPath) -> &T {
		&self.0
	}
}

impl<T> IndexMut<OnlyPath> for OnePath<T> {
	fn index_mut(&mut self, _: OnlyPath) -> &mut T {
		&mut self.0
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
	/// connection (7,728 B in production). The path holds its 56 B `kongest::Delivery` counters,
	/// which moved out of BBR3's boxed state (1,344 B to 1,296 B), so a connection grew 8 B net.
	#[test]
	fn one_path_layout() {
		assert!(size_of::<Conn<One>>() <= 7744);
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
