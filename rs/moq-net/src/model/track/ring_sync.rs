//! What [`super::ring`] is built from, so `bench/spike-loom` can swap in `loom`'s.

pub(super) use kio::{Waiter, WaiterList, wake};
pub(super) use std::{
	sync::{
		Arc, Mutex, OnceLock,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
	task::Waker,
	thread::ThreadId,
};

pub(super) fn thread_id() -> ThreadId {
	std::thread::current().id()
}
