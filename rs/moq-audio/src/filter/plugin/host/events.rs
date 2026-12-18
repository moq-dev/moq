//! The host's main-thread event loop and the windows an editor opens in.
//!
//! Each platform supplies the same few pieces: [`Events`], which runs the
//! platform's events while an editor is open and stops when woken; a
//! [`Waker`], which wakes it from any thread; and a [`Window`], a plain
//! top-level window a plugin's editor embeds into, which notices when the user
//! closes it.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::{Events, Waker, Window};

#[cfg(windows)]
mod win32;
#[cfg(windows)]
pub(crate) use win32::{Events, Waker, Window};

#[cfg(target_os = "linux")]
mod x11;
#[cfg(target_os = "linux")]
pub(crate) use x11::{Events, Fired, Interest, Registry, Waker, Window};

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
mod none;
#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
pub(crate) use none::{Events, Waker, Window};
