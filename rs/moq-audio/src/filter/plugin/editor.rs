//! A plugin's editor window, open in its host process.

use std::sync::Arc;
use std::task::Poll;

use super::{Link, Request};
use crate::Error;

/// A plugin's editor window, open in its host process until this drops.
///
/// [`Chain::editor`](crate::filter::Chain::editor) opens one. The window also
/// closes when the user or the plugin closes it, when the chain replaces the
/// plugin, or when its host stops, and [`closed`](Self::closed) resolves then.
/// Edits made in it reach the plugin's audio at once, and
/// [`Chain::state`](crate::filter::Chain::state) reads them back.
#[must_use = "the editor window closes when this drops"]
pub struct Editor {
	link: Arc<Link>,
	id: u64,
	/// Where this editor's request is, which the host's answers move along.
	phase: kio::Producer<Phase>,
}

/// One editor request's life, from asking the host to the window closing.
enum Phase {
	/// The host has yet to answer whether it opened.
	Opening,
	/// It never opened, for this reason: the host could not open it, or
	/// stopped or was replaced first.
	Refused(String),
	Open,
	/// It opened and then closed, with why if its host failed.
	Closed(Result<(), String>),
}

/// The plugin's one editor window.
#[derive(Default)]
pub(super) struct Slot {
	/// The id the next editor gets.
	next: u64,
	window: Window,
}

/// Who holds the plugin's one editor window.
#[derive(Default)]
enum Window {
	#[default]
	Free,
	/// Editor `id`, opening or open, and where its phase goes.
	Held(u64, kio::Producer<Phase>),
	/// No editor opens anymore: the host stopped, for this reason.
	Stopped(String),
}

impl Slot {
	/// The host answered whether editor `id` opened, with why not if it did not.
	pub(super) fn opened(&mut self, id: u64, error: Option<String>) {
		let Some(phase) = self.current(id) else { return };
		let Ok(mut phase) = phase.write() else { return };
		if !matches!(*phase, Phase::Opening) {
			return;
		}
		let Some(error) = error else {
			*phase = Phase::Open;
			return;
		};
		*phase = Phase::Refused(error);
		drop(phase);
		self.window = Window::Free;
	}

	/// Editor `id` closed without the chain asking: the user or the plugin closed it.
	pub(super) fn closed(&mut self, id: u64) {
		if self.current(id).is_none() {
			return;
		}
		let Window::Held(_, phase) = std::mem::take(&mut self.window) else {
			return;
		};
		if let Ok(mut phase) = phase.write() {
			*phase = Phase::Closed(Ok(()));
		}
	}

	/// The host stopped, with `error` if it failed: close the window, refuse
	/// one still opening, and refuse any more.
	pub(super) fn stop(&mut self, error: Option<String>) {
		let reason = error.clone().unwrap_or_else(|| "the plugin host stopped".into());
		let phase = match std::mem::replace(&mut self.window, Window::Stopped(reason.clone())) {
			Window::Free => return,
			Window::Held(_, phase) => phase,
			// The first reason stands.
			stopped @ Window::Stopped(_) => {
				self.window = stopped;
				return;
			}
		};
		if let Ok(mut phase) = phase.write() {
			*phase = match *phase {
				Phase::Opening => Phase::Refused(reason),
				_ => Phase::Closed(error.map_or(Ok(()), Err)),
			};
		}
	}

	/// The phase of editor `id`, if it holds the window.
	fn current(&self, id: u64) -> Option<&kio::Producer<Phase>> {
		match &self.window {
			Window::Held(current, phase) if *current == id => Some(phase),
			_ => None,
		}
	}
}

impl Editor {
	/// Ask the host to open the plugin's editor, which holds its one window
	/// from now on, opening or open, until this drops.
	pub(super) fn request(link: Arc<Link>) -> Result<Self, Error> {
		let Ok(mut slot) = link.editor.write() else {
			unreachable!("a link holds its editor slot open");
		};
		// Checked under the slot's lock, which stopping the host takes too, so
		// an editor that opens here always learns when its host stops.
		match &slot.window {
			Window::Free => {}
			Window::Held(..) => return Err(Error::Busy("the plugin's editor is already open, or opening".into())),
			Window::Stopped(reason) => return Err(Error::Plugin(reason.clone())),
		}
		let id = slot.next;
		// Queued under the slot's lock, so an editor dropping meanwhile asks
		// its host to close it before this one opens.
		if !link.outbox.control(Request::OpenEditor { id }) {
			return Err(Error::Plugin("the plugin host stopped".into()));
		}
		slot.next += 1;
		let phase = kio::Producer::new(Phase::Opening);
		slot.window = Window::Held(id, phase.clone());
		drop(slot);
		Ok(Self { link, id, phase })
	}

	/// Wait for the host to open the window, which may have closed again by then.
	#[kio::wrapper]
	pub(super) fn poll_opened(&self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let opened = std::task::ready!(self.phase.poll_ref(waiter, |phase| match &**phase {
			Phase::Opening => Poll::Pending,
			Phase::Refused(error) => Poll::Ready(Err(error.clone())),
			Phase::Open | Phase::Closed(_) => Poll::Ready(Ok(())),
		}));
		let Ok(opened) = opened else {
			unreachable!("an editor holds its phase open");
		};
		Poll::Ready(opened.map_err(Error::Plugin))
	}

	/// Wait until the window closes.
	///
	/// Resolves to an error when its host stopped, and to `Ok` when the user
	/// or the plugin closed it, or the chain replaced the plugin.
	#[kio::wrapper]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let closed = std::task::ready!(self.phase.poll_ref(waiter, |phase| match &**phase {
			Phase::Opening | Phase::Open => Poll::Pending,
			Phase::Refused(error) => Poll::Ready(Err(error.clone())),
			Phase::Closed(closed) => Poll::Ready(closed.clone()),
		}));
		let Ok(closed) = closed else {
			unreachable!("an editor holds its phase open");
		};
		Poll::Ready(closed.map_err(Error::Plugin))
	}
}

impl Drop for Editor {
	fn drop(&mut self) {
		let Ok(mut slot) = self.link.editor.write() else { return };
		if slot.current(self.id).is_none() {
			return;
		}
		slot.window = Window::Free;
		// Also for a window still opening: the host opens it and then closes
		// it. A host that already stopped has no window to close.
		self.link.outbox.control(Request::CloseEditor { id: self.id });
	}
}

impl std::fmt::Debug for Editor {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Editor").field("id", &self.id).finish()
	}
}

#[cfg(test)]
mod test;
