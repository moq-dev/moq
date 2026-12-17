/// A boxed recursive value. Both representations use a single allocation.
#[cfg(feature = "unsafe")]
pub(crate) type SendBox<T> = Box<T>;
#[cfg(not(feature = "unsafe"))]
pub(crate) type SendBox<T> = SendCell<T>;

/// A value whose thread-safety proof is checked once at construction.
///
/// Recursive channel graphs otherwise repeat the entire auto-trait proof at every
/// caller. The private field keeps construction behind these bounds.
///
/// The include stays at item level: in statement position it fails to parse,
/// which would pass these tests for the wrong reason.
///
/// ```compile_fail,E0277
/// include!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/util/cell.rs"));
/// fn main() {
///     let _ = SendCell::new(std::rc::Rc::new(()));
/// }
/// ```
///
/// ```compile_fail,E0277
/// include!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/util/cell.rs"));
/// fn main() {
///     let _ = SendCell::new(std::cell::Cell::new(0));
/// }
/// ```
#[cfg_attr(feature = "unsafe", derive(Debug))]
pub(crate) struct SendCell<T>(
	#[cfg(feature = "unsafe")] T,
	// The object carries the auto-trait proof without recursing into T.
	#[cfg(not(feature = "unsafe"))] Box<dyn std::borrow::BorrowMut<T> + Send + Sync>,
);

impl<T: Send + Sync + 'static> SendCell<T> {
	pub fn new(value: T) -> Self {
		#[cfg(not(feature = "unsafe"))]
		let value = Box::new(value);
		Self(value)
	}
}

impl<T: Default + Send + Sync + 'static> Default for SendCell<T> {
	fn default() -> Self {
		Self::new(T::default())
	}
}

#[cfg(not(feature = "unsafe"))]
impl<T: std::fmt::Debug> std::fmt::Debug for SendCell<T> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_tuple("SendCell").field(&**self).finish()
	}
}

// SAFETY: both constructors require T: Send + Sync. The private
// field cannot be replaced with another type.
#[cfg(feature = "unsafe")]
unsafe impl<T> Send for SendCell<T> {}

// SAFETY: construction proves T: Sync before any shared reference can escape.
#[cfg(feature = "unsafe")]
unsafe impl<T> Sync for SendCell<T> {}

impl<T> std::ops::Deref for SendCell<T> {
	type Target = T;

	fn deref(&self) -> &T {
		#[cfg(feature = "unsafe")]
		{
			&self.0
		}
		#[cfg(not(feature = "unsafe"))]
		{
			self.0.as_ref().borrow()
		}
	}
}

// A `&mut` can swap in only another `T`, whose bounds construction already proved.
impl<T> std::ops::DerefMut for SendCell<T> {
	fn deref_mut(&mut self) -> &mut T {
		#[cfg(feature = "unsafe")]
		{
			&mut self.0
		}
		#[cfg(not(feature = "unsafe"))]
		{
			self.0.as_mut().borrow_mut()
		}
	}
}

// The erased value is exactly T. Preserve its unwind bounds across erasure.
#[cfg(not(feature = "unsafe"))]
impl<T: std::panic::RefUnwindSafe> std::panic::RefUnwindSafe for SendCell<T> {}
#[cfg(not(feature = "unsafe"))]
impl<T: std::panic::UnwindSafe> std::panic::UnwindSafe for SendCell<T> {}
