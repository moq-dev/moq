//! Platforms with no editor windows: plugins still process, but no editor opens.

use std::ffi::c_void;

pub(crate) struct Events;

#[derive(Clone)]
pub(crate) struct Waker;

impl Waker {
	pub(crate) fn wake(&self) {}
}

impl Events {
	pub(crate) fn new() -> Result<Self, String> {
		Ok(Self)
	}

	pub(crate) fn waker(&self) -> Waker {
		Waker
	}

	pub(crate) fn start(&mut self) -> Result<(), String> {
		Err("plugin editors are unsupported on this platform".into())
	}

	pub(crate) fn pump(&mut self) {}

	pub(crate) fn window(&mut self, _title: &str, _width: u32, _height: u32) -> Result<Window, String> {
		Err("plugin editors are unsupported on this platform".into())
	}
}

/// Never made.
pub(crate) enum Window {}

impl Window {
	pub(crate) fn parent(&self) -> *mut c_void {
		match *self {}
	}

	pub(crate) fn resize(&mut self, _width: u32, _height: u32) {
		match *self {}
	}

	pub(crate) fn closed(&self) -> bool {
		match *self {}
	}
}
