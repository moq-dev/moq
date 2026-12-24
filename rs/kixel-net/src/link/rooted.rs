//! A service's place on its route node, in the paths the link's peer uses.

use std::{
	sync::Arc,
	task::{Poll, ready},
};

use super::{Error, violation};
use crate::{
	Path,
	path::Error as PathError,
	route::{
		self,
		node::{self, Broadcast, Change, Msg},
		relay::Edit,
	},
};

/// A [`node::Stream`] whose peer names every path from `root` down.
#[derive(Clone)]
pub(super) struct Rooted {
	stream: Arc<node::Stream>,
	root: Path,
}

impl Rooted {
	pub fn new(stream: Arc<node::Stream>, root: Path) -> Self {
		Self { stream, root }
	}

	/// Take in what the peer sent. The node refuses only what the draft forbids.
	pub fn recv(&self, msg: Msg) -> Result<(), Error> {
		let msg = self.enter(msg).map_err(too_deep)?;
		self.stream.recv(msg).map_err(refused)
	}

	/// See [`node::Stream::reshape`].
	pub fn reshape(&self, edit: Edit) -> Result<(), Error> {
		let edit = self.edit(edit, |path| self.root.join(&path)).map_err(too_deep)?;
		self.stream.reshape(edit).map_err(refused)
	}

	pub fn flush(&self) {
		self.stream.flush();
	}

	/// See [`node::Stream::poll_wire`].
	pub fn poll_wire(&self, waiter: &kio::Waiter) -> Poll<Msg> {
		loop {
			let msg = ready!(self.stream.poll_wire(waiter));
			// The node says nothing of a path the peer never asked for.
			if let Some(msg) = self.leave(msg) {
				return Poll::Ready(msg);
			}
		}
	}

	/// `msg` as the node hears it.
	fn enter(&self, msg: Msg) -> Result<Msg, PathError> {
		if self.root.is_empty() {
			return Ok(msg);
		}
		Ok(match msg {
			Msg::Ask(edit) => Msg::Ask(self.edit(edit, |path| self.root.join(&path))?),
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
		if self.root.is_empty() {
			return Some(msg);
		}
		Some(match msg {
			Msg::Ask(edit) => Msg::Ask(self.edit(edit, |path| path.strip_prefix(&self.root).ok_or(())).ok()?),
			Msg::Synced(path) => Msg::Synced(path.strip_prefix(&self.root)?),
			Msg::Announce { changes } => Msg::Announce {
				changes: (changes.into_iter())
					.filter_map(|(broadcast, change)| self.tell(broadcast, change))
					.collect(),
			},
			msg => msg,
		})
	}

	/// A claim as the peer hears it, which never stands above the root.
	fn tell(&self, (path, identity): Broadcast, change: Change) -> Option<(Broadcast, Change)> {
		let path = path.strip_prefix(&self.root)?;
		let change = match change {
			Change::Live(mut claim) => {
				claim.item.above = claim.item.above.min(path.parts().count() as u64);
				Change::Live(claim)
			}
			change => change,
		};
		Some(((path, identity), change))
	}

	fn edit<E>(&self, edit: Edit, path: impl Fn(Path) -> Result<Path, E>) -> Result<Edit, E> {
		Ok(Edit {
			remove: edit.remove.into_iter().map(&path).collect::<Result<_, E>>()?,
			add: edit.add.into_iter().map(&path).collect::<Result<_, E>>()?,
		})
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

fn too_deep(_: PathError) -> Error {
	violation("a path too long below the root")
}

fn refused(err: route::Error) -> Error {
	violation(format!("the route layer refused a message: {err}"))
}
