//! Reading a running plugin's settings back from its host.

use std::collections::HashMap;
use std::sync::Arc;
use std::task::Poll;

use super::{Link, Request, State};
use crate::Error;

/// Reads of a plugin's settings that wait on its host.
#[derive(Default)]
pub(super) struct Saves {
	/// The id the next read gets.
	next: u64,
	/// Each read still waiting, by id, with the host's answer once it came.
	waiting: HashMap<u64, Option<Result<State, Error>>>,
	/// Why the host stopped answering, once it has.
	stopped: Option<Error>,
}

impl Saves {
	/// The host answered read `id`, which may since have been dropped. Once
	/// the host stopped, as when the chain replaced its plugin, a late answer
	/// is ignored: the read fails as documented.
	pub(super) fn answer(&mut self, id: u64, answer: Result<State, Error>) {
		if self.stopped.is_some() {
			return;
		}
		if let Some(slot) = self.waiting.get_mut(&id) {
			*slot = Some(answer);
		}
	}

	/// The host stopped: every read still waiting, and any after, fails with `error`.
	pub(super) fn stop(&mut self, error: Error) {
		self.stopped.get_or_insert(error);
	}
}

/// One read of a plugin's settings, which its host answers.
pub(super) struct Save {
	link: Arc<Link>,
	id: u64,
}

impl Save {
	/// Ask the host for the plugin's settings.
	pub(super) fn start(link: Arc<Link>) -> Result<Self, Error> {
		let Ok(mut saves) = link.saves.write() else {
			unreachable!("a link holds its saves open");
		};
		if let Some(error) = &saves.stopped {
			return Err(error.clone());
		}
		let id = saves.next;
		// Queued under the saves' lock, which the reader takes to answer, so
		// the answer cannot land before this read is waiting for it.
		if !link.outbox.control(Request::Save { id }) {
			return Err(Error::Plugin("the plugin host stopped".into()));
		}
		saves.next += 1;
		saves.waiting.insert(id, None);
		drop(saves);
		Ok(Self { link, id })
	}

	/// Wait for the host's answer.
	#[kio::wrapper]
	pub(super) fn poll_answer(&self, waiter: &kio::Waiter) -> Poll<Result<State, Error>> {
		let id = self.id;
		let answer = std::task::ready!(self.link.saves.poll_ref(waiter, |saves| {
			match (saves.waiting.get(&id), &saves.stopped) {
				(Some(Some(answer)), _) => Poll::Ready(answer.clone()),
				(_, Some(error)) => Poll::Ready(Err(error.clone())),
				_ => Poll::Pending,
			}
		}));
		let Ok(answer) = answer else {
			unreachable!("a link holds its saves open");
		};
		Poll::Ready(answer)
	}
}

impl Drop for Save {
	fn drop(&mut self) {
		if let Ok(mut saves) = self.link.saves.write() {
			saves.waiting.remove(&self.id);
		}
	}
}
