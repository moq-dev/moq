//! What this process's own codecs know of each GPU: the sessions they hold open on it,
//! and whether it stopped working under them.
//!
//! One [`Record`] per device outlives every session and monitor, so a monitor created
//! after a failure still sees it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(test)]
mod test;

/// How a codec API names the device it opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Identity {
	/// The Vulkan device UUID, all CUDA is sure to know.
	Uuid([u8; 16]),
	/// The render node's `dev_t`, all VA-API knows. Vulkan Video uses it too wherever there is
	/// one, so that each sees the device lost or working under the other.
	RenderNode(u64),
}

/// What a [`Session`] does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
	Encoder,
	#[cfg_attr(
		not(any(test, feature = "nvidia", feature = "vaapi")),
		expect(dead_code, reason = "Vulkan Video only encodes")
	)]
	Decoder,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct State {
	pub encoders: usize,
	pub decoders: usize,
	/// Times the device was lost, including for a reset it recovered from at once.
	losses: u64,
	/// The last of those losses it is known to have recovered from.
	pub recovered: u64,
	/// The kernel's number for the last event accounted for: recorded, which every monitor
	/// hears but happened once, or from before a loss that a codec has reported.
	event: u64,
	/// The kernel event the latest loss is known by, if any. A handle opened since then has
	/// outlived that loss, even if the event was drained after it opened.
	cause: Option<u64>,
	/// The last kernel event the device is known to have worked since.
	worked: u64,
}

impl State {
	pub(crate) fn is_lost(&self) -> bool {
		self.recovered != self.losses
	}

	/// Record the kernel event numbered `sequence`, unless it is accounted for, as a loss that
	/// the device has `recovered` from or not.
	///
	/// A monitor may drain it long after it happened, once codecs have failed or worked since.
	fn happened(&mut self, sequence: u64, recovered: bool) {
		if sequence <= self.event {
			return;
		}
		self.event = sequence;
		self.cause = Some(sequence);
		// Even one that is lost already: it takes the handles opened since then too.
		self.losses += 1;
		if recovered || sequence <= self.worked {
			self.recovered = self.losses;
		}
	}

	fn sessions(&mut self, role: Role) -> &mut usize {
		match role {
			Role::Encoder => &mut self.encoders,
			Role::Decoder => &mut self.decoders,
		}
	}
}

/// One device's state, shared by everything in the process that uses it.
#[derive(Debug, Default)]
pub(crate) struct Record(Mutex<State>);

impl Record {
	/// The record of `identity`, created on first use and kept for the life of the
	/// process, so there are at most two per GPU.
	pub(crate) fn of(identity: Identity) -> Arc<Self> {
		static RECORDS: Mutex<Option<HashMap<Identity, Arc<Record>>>> = Mutex::new(None);
		RECORDS
			.lock()
			.unwrap()
			.get_or_insert_default()
			.entry(identity)
			.or_default()
			.clone()
	}

	pub(crate) fn read(&self) -> State {
		*self.0.lock().unwrap()
	}

	/// The kernel event numbered `sequence` says the device stopped working.
	pub(crate) fn wedged(&self, sequence: u64) {
		self.0.lock().unwrap().happened(sequence, false);
	}

	/// The kernel event numbered `sequence` says the device was reset and works again.
	///
	/// That is a loss even if no codec here has noticed it, so one that notices later does
	/// not report another.
	pub(crate) fn reset(&self, sequence: u64) {
		self.0.lock().unwrap().happened(sequence, true);
	}
}

/// A codec API's handle on a device, which can see that device fail or work.
#[derive(Clone, Debug)]
pub(crate) struct Context {
	record: Arc<Record>,
	/// The losses this handle is known to have outlived: those before it opened, or before
	/// it last worked. A lost handle never works again, so one that has not outlived the
	/// latest loss says nothing about the device now. Used only under the record's lock.
	outlived: Arc<AtomicU64>,
	/// The number of the last kernel event before this handle opened.
	opened: u64,
}

impl Context {
	pub(crate) fn open(identity: Identity) -> Self {
		// Read first, so that an event in between counts as after.
		let opened = super::uevent::sequence();
		Self::open_at(Record::of(identity), opened)
	}

	/// Open after the kernel event numbered `opened`.
	fn open_at(record: Arc<Record>, opened: u64) -> Self {
		let outlived = Arc::new(record.read().losses.into());
		Self {
			record,
			outlived,
			opened,
		}
	}

	/// Whether this handle is known to have outlived every loss in `state`.
	fn is_current(&self, state: &State) -> bool {
		state.losses == self.outlived.load(Ordering::Relaxed) || state.cause.is_some_and(|event| event <= self.opened)
	}

	/// The API returned its device-lost error.
	#[cfg(any(test, feature = "nvidia", feature = "vulkan-video"))]
	pub(crate) fn lost(&self) {
		let mut state = self.record.0.lock().unwrap();
		if self.is_current(&state) {
			state.losses += 1;
			state.cause = None;
		}
		if state.is_lost() {
			// This loss followed every event from before the handle opened, so a reset among
			// them that is drained later is no recovery from it.
			state.event = state.event.max(self.opened);
		}
	}

	/// The device finished work for this handle, which shows it works.
	pub(crate) fn worked(&self) {
		let mut state = self.record.0.lock().unwrap();
		state.worked = state.worked.max(self.opened);
		if self.is_current(&state) {
			state.recovered = state.losses;
		} else if !state.is_lost() {
			// A reset need not take every handle with it.
			self.outlived.store(state.losses, Ordering::Relaxed);
		}
	}

	/// Count a codec session until the returned guard drops.
	pub(crate) fn session(self, role: Role) -> Session {
		*self.record.0.lock().unwrap().sessions(role) += 1;
		Session { context: self, role }
	}
}

/// One open hardware codec session.
#[derive(Debug)]
pub(crate) struct Session {
	context: Context,
	role: Role,
}

impl std::ops::Deref for Session {
	type Target = Context;

	fn deref(&self) -> &Context {
		&self.context
	}
}

impl Drop for Session {
	fn drop(&mut self) {
		*self.context.record.0.lock().unwrap().sessions(self.role) -= 1;
	}
}
