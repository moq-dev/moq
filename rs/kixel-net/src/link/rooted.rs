//! A service's place on its route node, as the link's peer sees it.

use std::{
	collections::BTreeSet,
	sync::Arc,
	task::{Poll, ready},
};

use super::{Attach, Error, Takes, error::Fault, violation};
use crate::{
	Path,
	path::Error as PathError,
	route::{
		self,
		node::{self, Change, Msg},
		relay::Edit,
	},
};

/// A mount the peer sees, and what answers for it.
struct Mounted {
	/// Where the peer sees it.
	at: Path,
	/// Where the node holds what it shows.
	target: Path,
	/// It shows the target itself alone.
	exact: bool,
	source: Source,
}

/// One of the node's keys that answer the peer.
struct Source {
	stream: Arc<node::Stream>,
	/// Its part of the last edit has yet to take effect.
	editing: bool,
	/// How many claims broader than what it reads it tells.
	broader: usize,
}

impl Source {
	fn new(stream: Arc<node::Stream>) -> Self {
		Self {
			stream,
			editing: false,
			broader: 0,
		}
	}

	/// Its next message, held back once its part of an edit took effect until the rest does.
	fn poll(&mut self, held: bool, waiter: &kio::Waiter) -> Poll<Msg> {
		if held && !self.editing {
			return Poll::Pending;
		}
		let msg = ready!(self.stream.poll_wire(waiter));
		if matches!(msg, Msg::Edited) {
			self.editing = false;
		}
		Poll::Ready(msg)
	}
}

/// A service's streams on its node, whose peer names every path from the link's root down.
///
/// What the peer asks for is read from the session's own key, but for what lies beneath a mount,
/// which a key of the mount's reads at its target.
pub(super) struct Rooted {
	main: Source,
	root: Path,
	/// Where the peer is told nothing, in its own paths.
	excluded: BTreeSet<Path>,
	mounts: Vec<Mounted>,
	takes: Option<Arc<Takes>>,
	stats: Option<Arc<dyn route::Stats>>,
	/// An edit has yet to take effect everywhere.
	editing: bool,
}

impl Rooted {
	/// The peer's view of `stream`, as `attach` says.
	pub fn new(stream: Arc<node::Stream>, attach: &Attach) -> Result<Self, route::Error> {
		let root = attach.root.clone();
		// One that holds the root covers all the peer sees.
		let inside = |path: &Path| match root.strip_prefix(path) {
			Some(rest) => Some((Path::empty(), rest)),
			None => Some((path.strip_prefix(&root)?, Path::empty())),
		};
		let excluded: BTreeSet<Path> = (attach.excluded.iter())
			.filter_map(|path| Some(inside(path)?.0))
			.collect();
		let mut mounts = Vec::new();
		for mount in &attach.mounts {
			let Some((at, below)) = inside(&mount.at) else { continue };
			let hidden = route::within_any(&at, &excluded) || (mount.exact && !below.is_empty());
			let Ok(target) = mount.target.join(&below) else {
				continue;
			};
			if hidden {
				continue;
			}
			mounts.push(Mounted {
				at,
				target,
				exact: mount.exact,
				source: Source::new(Arc::new(stream.mount()?)),
			});
		}
		Ok(Self {
			main: Source::new(stream),
			root,
			excluded,
			mounts,
			takes: attach.takes.clone(),
			stats: attach.stats.clone(),
			editing: false,
		})
	}

	/// Whether to file a claim the peer makes at `path`: [`Attach::takes`] says so, and it is no
	/// deeper than any may be but for the root the peer does not know of.
	pub fn takes(&self, path: &Path) -> bool {
		(self.root.join(path)).is_ok_and(|path| self.takes.as_ref().is_none_or(|takes| takes(&path)))
	}

	/// Count a claim the peer made at `path` that is not filed.
	pub fn refuse(&self, path: &Path) {
		let Some(stats) = &self.stats else { return };
		match self.root.join(path) {
			Ok(_) => stats.refuse_scoped(1),
			Err(_) => stats.refuse_path(1),
		}
	}

	/// Count a claim the peer is told at `path`, until what this returns drops.
	pub fn announce(&self, path: &Path) -> Option<Box<dyn Send + Sync>> {
		let stats = self.stats.as_ref()?;
		stats.announce(&self.root.join(path).ok()?)
	}

	/// Count a [`Dead`](crate::wire::Route::Dead) sent to the peer, or `received` from it.
	pub fn dead(&self, received: bool) {
		if let Some(stats) = &self.stats {
			stats.withdrawal_dead(received);
		}
	}

	/// What to read so the peer hears of every claim within `reads` it may: each, unless a mount
	/// or nothing answers there, and every mount beneath.
	pub fn reads(&self, reads: BTreeSet<Path>) -> BTreeSet<Path> {
		if self.excluded.is_empty() && self.mounts.is_empty() {
			return reads;
		}
		let mut all = BTreeSet::new();
		for read in reads {
			if route::within_any(&read, &self.excluded) {
				continue;
			}
			match self.mount(&read) {
				Some(mount) => all.extend(mount.enter(&read).map(|_| read)),
				None => {
					let beneath = self.mounts.iter().map(|mount| &mount.at);
					all.extend(beneath.filter(|at| route::within(at, &read)).cloned());
					all.insert(read);
				}
			}
		}
		all
	}

	/// The mount that answers for `path`.
	fn mount(&self, path: &Path) -> Option<&Mounted> {
		self.mounts.iter().find(|mount| route::within(path, &mount.at))
	}

	/// Whether the session's own key answers for `path`.
	fn shown(&self, path: &Path) -> bool {
		!route::within_any(path, &self.excluded) && self.mount(path).is_none()
	}

	/// Take in what the peer sent. The node refuses only what the draft forbids.
	pub fn recv(&self, msg: Msg) -> Result<(), Fault> {
		let msg = self.enter(msg).map_err(too_deep)?;
		self.main.stream.recv(msg).map_err(refused)
	}

	/// Edit what the peer asks for, by what is [read](Self::reads) for it.
	pub fn ask(&mut self, edit: Edit) -> Result<(), Fault> {
		self.edit(edit, |stream, edit| stream.recv(Msg::Ask(edit)))
	}

	/// See [`node::Stream::reshape`].
	pub fn reshape(&mut self, edit: Edit) -> Result<(), Fault> {
		self.edit(edit, node::Stream::reshape)
	}

	fn edit(
		&mut self,
		mut edit: Edit,
		send: impl Fn(&node::Stream, Edit) -> Result<(), route::Error>,
	) -> Result<(), Fault> {
		for mount in &mut self.mounts {
			let take = |reads: &mut Vec<Path>| -> Vec<Path> {
				let (mine, rest) = std::mem::take(reads)
					.into_iter()
					.partition::<Vec<_>, _>(|read| route::within(read, &mount.at));
				*reads = rest;
				mine.iter().filter_map(|read| mount.enter(read)).collect()
			};
			let part = Edit {
				remove: take(&mut edit.remove),
				add: take(&mut edit.add),
			};
			if part != Edit::default() {
				mount.source.editing = true;
				send(&mount.source.stream, part).map_err(refused)?;
			}
		}
		let enter = |reads: Vec<Path>| reads.iter().map(|read| self.root.join(read)).collect::<Result<_, _>>();
		let edit = Edit {
			remove: enter(edit.remove).map_err(too_deep)?,
			add: enter(edit.add).map_err(too_deep)?,
		};
		(self.main.editing, self.editing) = (true, true);
		send(&self.main.stream, edit).map_err(refused)
	}

	pub fn flush(&self) {
		self.main.stream.flush();
	}

	/// How many claims broader than what is read for the peer it is told, once that changes. See
	/// [`node::Stream::poll_broader`].
	pub fn poll_broader(&mut self, waiter: &kio::Waiter) -> Poll<usize> {
		let mut changed = false;
		for source in std::iter::once(&mut self.main).chain(self.mounts.iter_mut().map(|mount| &mut mount.source)) {
			while let Poll::Ready(now) = source.stream.poll_broader(source.broader, waiter) {
				source.broader = now;
				changed = true;
			}
		}
		match changed {
			true => {
				Poll::Ready(self.main.broader + self.mounts.iter().map(|mount| mount.source.broader).sum::<usize>())
			}
			false => Poll::Pending,
		}
	}

	/// See [`node::Stream::poll_wire`]. An edit takes effect once it has everywhere, ahead of
	/// anything a read it added shows.
	pub fn poll_wire(&mut self, waiter: &kio::Waiter) -> Poll<Msg> {
		loop {
			let msg = match self.main.poll(self.editing, waiter) {
				Poll::Ready(msg) => self.leave(msg),
				Poll::Pending => ready!(self.poll_mounts(waiter)),
			};
			match msg {
				// The node says nothing of a path the peer never asked for.
				None => {}
				Some(Msg::Edited) => {
					self.editing = self.main.editing || self.mounts.iter().any(|mount| mount.source.editing);
					if !self.editing {
						return Poll::Ready(Msg::Edited);
					}
				}
				Some(msg) => return Poll::Ready(msg),
			}
		}
	}

	fn poll_mounts(&mut self, waiter: &kio::Waiter) -> Poll<Option<Msg>> {
		for mount in &mut self.mounts {
			if let Poll::Ready(msg) = mount.source.poll(self.editing, waiter) {
				return Poll::Ready(mount.leave(msg, &self.excluded));
			}
		}
		Poll::Pending
	}

	/// `msg` as the node hears it.
	fn enter(&self, msg: Msg) -> Result<Msg, PathError> {
		if self.root.is_empty() {
			return Ok(msg);
		}
		Ok(match msg {
			Msg::Synced(path) => Msg::Synced(self.root.join(&path)?),
			Msg::Announce { changes } => Msg::Announce {
				changes: (changes.into_iter())
					.map(|((path, identity), change)| Ok(((self.root.join(&path)?, identity), change)))
					.collect::<Result<_, PathError>>()?,
			},
			// Routes cover the whole tree, so only a link with no root carries them.
			msg => msg,
		})
	}

	/// `msg` as the peer hears it.
	fn leave(&self, msg: Msg) -> Option<Msg> {
		if self.root.is_empty() && self.excluded.is_empty() && self.mounts.is_empty() {
			return Some(msg);
		}
		let strip = |paths: Vec<Path>| {
			paths
				.iter()
				.map(|path| path.strip_prefix(&self.root))
				.collect::<Option<_>>()
		};
		Some(match msg {
			Msg::Ask(edit) => Msg::Ask(Edit {
				remove: strip(edit.remove)?,
				add: strip(edit.add)?,
			}),
			Msg::Synced(path) => Msg::Synced(path.strip_prefix(&self.root)?),
			Msg::Announce { changes } => Msg::Announce {
				changes: (changes.into_iter())
					.filter_map(|((path, identity), change)| {
						let path = path.strip_prefix(&self.root).filter(|path| self.shown(path))?;
						// It never stands above the root.
						let change = below(change, path.parts().count());
						Some(((path, identity), change))
					})
					.collect(),
			},
			msg => msg,
		})
	}
}

impl Mounted {
	/// Where the node holds what the peer names at `path`.
	fn enter(&self, path: &Path) -> Option<Path> {
		let rest = path.strip_prefix(&self.at)?;
		match self.exact && !rest.is_empty() {
			true => None,
			false => self.target.join(&rest).ok(),
		}
	}

	/// How the peer names what the node holds at `path`, and how far below the mount that is.
	fn name(&self, path: &Path) -> Option<(Path, usize)> {
		let rest = path.strip_prefix(&self.target)?;
		match self.exact && !rest.is_empty() {
			true => None,
			false => Some((self.at.join(&rest).ok()?, rest.parts().count())),
		}
	}

	/// `msg` as the peer hears it, which is told of nothing within `excluded`.
	fn leave(&self, msg: Msg, excluded: &BTreeSet<Path>) -> Option<Msg> {
		Some(match msg {
			Msg::Edited => Msg::Edited,
			Msg::Synced(path) => Msg::Synced(self.name(&path)?.0),
			Msg::Announce { changes } => Msg::Announce {
				changes: (changes.into_iter())
					.filter_map(|((path, identity), change)| {
						let (path, depth) = self
							.name(&path)
							.filter(|(path, _)| !route::within_any(path, excluded))?;
						// What covers the whole target covers no more than the mount.
						Some(((path, identity), below(change, depth)))
					})
					.collect(),
			},
			// The rest is the session's own key's to say.
			_ => return None,
		})
	}
}

/// `change`, whose claim stands at most `above` segments above its path.
fn below(change: Change, above: usize) -> Change {
	match change {
		Change::Live(mut claim) => {
			claim.item.above = claim.item.above.min(above as u64);
			Change::Live(claim)
		}
		change => change,
	}
}

/// `paths` as the node holds them.
pub(super) fn join<'a>(root: &Path, paths: impl IntoIterator<Item = &'a Path>) -> Result<Vec<Path>, Error> {
	(paths.into_iter())
		.map(|path| {
			root.join(path)
				.map_err(|_| Error::Invalid("a path too long below the root"))
		})
		.collect()
}

fn too_deep(_: PathError) -> Fault {
	Fault::malformed("a path too long below the root")
}

fn refused(err: route::Error) -> Fault {
	let reason = violation(format!("the route layer refused a message: {err}"));
	Fault::Route(err.into(), reason)
}
