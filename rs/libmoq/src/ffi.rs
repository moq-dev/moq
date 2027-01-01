use std::{
	cell::RefCell,
	ffi::{CString, c_char, c_void},
	sync::LazyLock,
};

use url::Url;

use crate::{Error, Id, moq_protocol_error, moq_retry};

/// A callback receiving a positive handle/value, zero on clean completion, or a negative error.
///
/// Runs on libmoq's runtime thread. The callback and `user_data` must be safe to use on that thread.
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
pub type moq_status_callback = Option<extern "C" fn(user_data: *mut c_void, code: i32)>;

/// A callback receiving each session lifecycle change; the `MOQ_CONNECTION_PHASE_CLOSED` one is terminal.
///
/// Runs on libmoq's runtime thread. The callback and `user_data` must be safe to use on that thread.
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
pub type moq_state_callback = Option<extern "C" fn(user_data: *mut c_void, state: *const crate::moq_connection_state)>;

/// Callback for [crate::moq_origin_follow]: each [crate::moq_follow_event] and its code.
///
/// `code` is the broadcast handle for `MOQ_FOLLOW_EVENT_ONLINE`, `0` for
/// `MOQ_FOLLOW_EVENT_OFFLINE`, and the terminal status for `MOQ_FOLLOW_EVENT_END`: `0`, or a
/// negative error whose reason [crate::moq_error] reports inside the callback.
///
/// Runs on libmoq's runtime thread. The callback and `user_data` must be safe to use on that thread.
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
pub type moq_follow_callback = Option<extern "C" fn(user_data: *mut c_void, event: crate::moq_follow_event, code: i32)>;

/// Callback for [crate::moq_consume_meta]: each frame's header or gap, then the terminal status.
///
/// Each arrives with `read` pointing at its [crate::moq_meta_read], valid only during the call,
/// and `code` `0`. The terminal call passes a NULL `read` and `0` (closed cleanly) or a negative
/// error whose reason [crate::moq_error] reports inside the callback.
///
/// Runs on libmoq's runtime thread. The callback and `user_data` must be safe to use on that thread.
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
pub type moq_meta_callback =
	Option<extern "C" fn(user_data: *mut c_void, read: *const crate::moq_meta_read, code: i32)>;

#[cfg(test)]
static HOST_TIME: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Select the real clock before a socket test starts the binding runtime.
#[cfg(test)]
pub(crate) fn start_host_clock() {
	kio::clock::host_time();
	assert!(*HOST_TIME.get_or_init(|| true), "run under nextest");
}

pub static RUNTIME: LazyLock<tokio::runtime::Handle> = LazyLock::new(|| {
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.unwrap();
	let handle = runtime.handle().clone();
	#[cfg(test)]
	if !*HOST_TIME.get_or_init(|| false) {
		kio::clock::Manual::new().install(&handle);
	}

	std::thread::Builder::new()
		.name("libmoq".into())
		.spawn(move || {
			runtime.block_on(std::future::pending::<()>());
		})
		.expect("failed to spawn runtime thread");

	handle
});

/// Runs the provided function in the runtime context.
/// Additionally, we convert the return code to a C-compatible return value.
///
/// Callers run concurrently: entering a handle only sets a thread-local, so
/// nothing here is shared between threads. Tokio's requirement that the guards
/// be dropped in LIFO order is per-thread too, and this one lives and dies in
/// this frame, so a nested call nests rather than crosses.
pub fn enter<C: ReturnCode, F: FnOnce() -> C>(f: F) -> i32 {
	let _guard = RUNTIME.enter();

	match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
		Ok(ret) => {
			record_error(&ret);
			ret.code()
		}
		Err(_) => {
			record_error(&Error::Panic);
			Error::Panic.code()
		}
	}
}

/// Run a background operation before its terminal callback and resource cleanup.
pub async fn run<T>(future: impl std::future::Future<Output = Result<T, Error>>) -> Result<T, Error> {
	moq_tokio::panic::isolate(future).await.unwrap_or(Err(Error::Panic))
}

/// Completion of an owned background task, shared by the object's host operations.
#[derive(Clone, Default)]
pub struct Background {
	result: Option<kio::Consumer<Option<Result<(), Error>>>>,
}

impl Background {
	/// Spawn an owned operation and retain its completion.
	pub fn new(future: impl std::future::Future<Output = Result<(), Error>> + Send + 'static) -> Self {
		let result = kio::Producer::new(None);
		let receiver = result.consume();
		RUNTIME.spawn(async move {
			let completed = run(future).await;
			*result
				.write()
				.unwrap_or_else(|_| unreachable!("only the background task closes its completion")) = Some(completed);
		});
		Self { result: Some(receiver) }
	}

	/// Own a model driver until its completion has been reported.
	pub fn driver(mut driver: impl moq_net::clock::Driver + Send + 'static) -> Self {
		let result = kio::Producer::new(None);
		let receiver = result.consume();
		RUNTIME.spawn(async move {
			// Keep the driver outside the unwind, so its channels close after panic publication.
			let completed = run(async {
				match moq_net::clock::run(Borrowed(&mut driver)).await {
					moq_net::Error::Closed => Ok(()),
					error => Err(error.into()),
				}
			})
			.await;
			if matches!(&completed, Err(Error::Panic)) {
				*result
					.write()
					.unwrap_or_else(|_| unreachable!("only the task closes its completion")) = Some(completed.clone());
			}
			let completed = run(async move {
				drop(driver);
				completed
			})
			.await;
			*result
				.write()
				.unwrap_or_else(|_| unreachable!("only the background task closes its completion")) = Some(completed);
		});
		Self { result: Some(receiver) }
	}

	/// Read the operation's completion, arming `waiter` while it runs. Every reader goes through
	/// here, so a synchronous check and an awaited one agree on each state.
	fn completion(&self, waiter: &kio::Waiter) -> Completion {
		let Some(result) = &self.result else {
			return Completion::Detached;
		};
		let completed = result.poll(waiter, |state| match &**state {
			Some(result) => std::task::Poll::Ready(result.clone()),
			None => std::task::Poll::Pending,
		});
		match completed {
			std::task::Poll::Pending => Completion::Running,
			std::task::Poll::Ready(Ok(result)) => Completion::Done(result),
			std::task::Poll::Ready(Err(_)) => Completion::Dropped,
		}
	}

	/// Return a completed background failure, if any.
	pub fn check(&self) -> Result<(), Error> {
		self.completion(&kio::Waiter::noop()).result().unwrap_or(Ok(()))
	}

	/// The background operation's result, once it finishes.
	#[kio::wrapper]
	pub fn poll_finished(&self, waiter: &kio::Waiter) -> std::task::Poll<Result<(), Error>> {
		match self.completion(waiter).result() {
			Some(result) => std::task::Poll::Ready(result),
			None => std::task::Poll::Pending,
		}
	}

	/// Fail an operation when its owned background task fails.
	pub async fn watch<T>(&self, future: impl std::future::Future<Output = Result<T, Error>>) -> Result<T, Error> {
		self.check()?;
		if self.result.is_none() {
			return future.await;
		}
		tokio::pin!(future);
		let result = tokio::select! {
			biased;
			result = self.finished() => { result?; future.await }
			result = &mut future => result,
		};
		self.check()?;
		result
	}
}

/// Where an owned operation stands, as its handle's calls report it.
enum Completion {
	/// The handle owns no operation, so nothing can fail it.
	Detached,
	Running,
	Done(Result<(), Error>),
	/// Released without a result, which only the runtime's teardown does.
	Dropped,
}

impl Completion {
	/// What the handle's calls report, or `None` while the operation runs.
	fn result(self) -> Option<Result<(), Error>> {
		match self {
			Self::Detached => Some(Ok(())),
			Self::Running => None,
			Self::Done(result) => Some(result),
			Self::Dropped => Some(Err(moq_net::Error::Stream(moq_net::StreamError::Cancel).into())),
		}
	}
}

#[cfg(test)]
pub(crate) fn panicking_origin() -> (moq_net::origin::Producer, Background, kio::Producer<bool>) {
	struct Driver {
		inner: moq_net::origin::Driver,
		failed: kio::Consumer<bool>,
	}
	impl moq_net::clock::Driver for Driver {
		fn poll(
			&mut self,
			now: moq_net::clock::Instant,
			waiter: &kio::Waiter,
		) -> Result<Option<moq_net::clock::Instant>, moq_net::Error> {
			let _ = self.failed.poll(waiter, |state| {
				assert!(!**state, "injected origin driver panic");
				std::task::Poll::<()>::Pending
			});
			self.inner.poll(now, waiter)
		}
	}
	let (origin, inner) = moq_net::origin::Producer::new(Default::default());
	let failed = kio::Producer::new(false);
	let driver = Background::driver(Driver {
		inner,
		failed: failed.consume(),
	});
	(origin, driver, failed)
}

struct Borrowed<'a, D>(&'a mut D);

impl<D: moq_net::clock::Driver> moq_net::clock::Driver for Borrowed<'_, D> {
	fn poll(
		&mut self,
		now: moq_net::clock::Instant,
		waiter: &kio::Waiter,
	) -> Result<Option<moq_net::clock::Instant>, moq_net::Error> {
		self.0.poll(now, waiter)
	}
}

/// Wrapper for C callback functions with user data.
///
/// Stores a function pointer and user data pointer to call C callbacks
/// from async Rust code.
#[derive(Clone, Copy)]
pub struct OnStatus {
	user_data: *mut c_void,
	on_status: extern "C" fn(user_data: *mut c_void, code: i32),
}

impl OnStatus {
	/// Create a new callback wrapper from a C function pointer.
	///
	/// # Safety
	/// - The caller must ensure user_data remains valid for the callback's lifetime.
	/// - The callback function pointer must be valid if provided.
	/// - The callback and `user_data` must be safe to use on libmoq's runtime thread.
	pub unsafe fn new(user_data: *mut c_void, on_status: moq_status_callback) -> Result<Self, Error> {
		Ok(Self {
			user_data,
			on_status: on_status.ok_or(Error::InvalidPointer)?,
		})
	}

	/// Invoke the callback with a result code.
	///
	/// We record the reason before invoking the callback (on the same thread)
	/// so a callback receiving a negative code can read `moq_error()` for it.
	pub fn call<C: ReturnCode>(&self, ret: C) {
		record_error(&ret);
		let code = ret.code();
		(self.on_status)(self.user_data, code);
	}
}

// SAFETY: The constructor requires the callback and user_data to remain valid and
// safe to use on libmoq's runtime thread for the callback's lifetime.
unsafe impl Send for OnStatus {}

/// A [moq_state_callback] and its user data.
#[derive(Clone, Copy)]
pub struct OnState {
	user_data: *mut c_void,
	on_state: extern "C" fn(user_data: *mut c_void, state: *const crate::moq_connection_state),
}

impl OnState {
	/// Wrap a C state callback.
	///
	/// # Safety
	/// - The caller must keep `user_data` valid until the terminal callback.
	/// - The callback and `user_data` must be safe to use on libmoq's runtime thread.
	pub unsafe fn new(user_data: *mut c_void, on_state: moq_state_callback) -> Result<Self, Error> {
		Ok(Self {
			user_data,
			on_state: on_state.ok_or(Error::InvalidPointer)?,
		})
	}

	/// Deliver one snapshot, recording its failure first so the callback can read `moq_error()`.
	pub fn call(&self, state: &crate::session::Lifecycle) {
		if let Some(failure) = state.failure() {
			record(failure);
		}
		let state = state.to_c();
		(self.on_state)(self.user_data, &state);
	}
}

// SAFETY: The constructor requires the callback and user_data to remain valid and
// safe to use on libmoq's runtime thread until the terminal callback.
unsafe impl Send for OnState {}

/// A [moq_follow_callback] and its user data.
#[derive(Clone, Copy)]
pub struct OnFollow {
	user_data: *mut c_void,
	on_follow: extern "C" fn(user_data: *mut c_void, event: crate::moq_follow_event, code: i32),
}

impl OnFollow {
	/// Wrap a C follow callback.
	///
	/// # Safety
	/// - The caller must keep `user_data` valid until the `MOQ_FOLLOW_EVENT_END` callback.
	/// - The callback and `user_data` must be safe to use on libmoq's runtime thread.
	pub unsafe fn new(user_data: *mut c_void, on_follow: moq_follow_callback) -> Result<Self, Error> {
		Ok(Self {
			user_data,
			on_follow: on_follow.ok_or(Error::InvalidPointer)?,
		})
	}

	/// Deliver a broadcast handle for an identity now serving the path.
	pub fn online(&self, broadcast: crate::Id) {
		(self.on_follow)(
			self.user_data,
			crate::moq_follow_event::MOQ_FOLLOW_EVENT_ONLINE,
			i32::from(broadcast),
		);
	}

	/// Report that the path went offline.
	pub fn offline(&self) {
		(self.on_follow)(self.user_data, crate::moq_follow_event::MOQ_FOLLOW_EVENT_OFFLINE, 0);
	}
}

/// A [moq_meta_callback] and its user data.
#[derive(Clone, Copy)]
pub struct OnMeta {
	user_data: *mut c_void,
	on_read: extern "C" fn(user_data: *mut c_void, read: *const crate::moq_meta_read, code: i32),
}

impl OnMeta {
	/// Wrap a C metadata callback.
	///
	/// # Safety
	/// - The caller must keep `user_data` valid until the terminal callback.
	/// - The callback and `user_data` must be safe to use on libmoq's runtime thread.
	pub unsafe fn new(user_data: *mut c_void, on_read: moq_meta_callback) -> Result<Self, Error> {
		Ok(Self {
			user_data,
			on_read: on_read.ok_or(Error::InvalidPointer)?,
		})
	}

	/// Deliver one header or gap, borrowed for the call.
	pub fn read(&self, read: &crate::moq_meta_read) {
		(self.on_read)(self.user_data, read, 0);
	}
}

impl crate::task::Terminal for OnMeta {
	/// Deliver the terminal status, recording its failure first so the callback can read
	/// `moq_error()`.
	fn terminal(&self, res: Result<(), Error>) {
		record_error(&res);
		(self.on_read)(self.user_data, std::ptr::null(), res.code());
	}
}

// SAFETY: The constructor requires the callback and user_data to remain valid and
// safe to use on libmoq's runtime thread until the terminal callback.
unsafe impl Send for OnMeta {}

impl crate::task::Terminal for OnFollow {
	/// Deliver the terminal status, recording its failure first so the callback can read
	/// `moq_error()`.
	fn terminal(&self, res: Result<(), Error>) {
		record_error(&res);
		(self.on_follow)(
			self.user_data,
			crate::moq_follow_event::MOQ_FOLLOW_EVENT_END,
			res.code(),
		);
	}
}

// SAFETY: The constructor requires the callback and user_data to remain valid and
// safe to use on libmoq's runtime thread until the terminal callback.
unsafe impl Send for OnFollow {}

/// Types that can be converted to C-compatible return codes.
pub trait ReturnCode {
	/// Convert to an i32 status code.
	fn code(&self) -> i32;

	/// The error this carries, if any, so the boundary can record its reason
	/// for `moq_error`. Defaults to none for non-fallible return types.
	fn error(&self) -> Option<&Error> {
		None
	}
}

impl ReturnCode for () {
	fn code(&self) -> i32 {
		0
	}
}

impl ReturnCode for i32 {
	fn code(&self) -> i32 {
		*self
	}
}

impl ReturnCode for Result<i32, Error> {
	fn code(&self) -> i32 {
		match self {
			Ok(code) if *code < 0 => Error::InvalidCode.code(),
			Ok(code) => *code,
			Err(e) => e.code(),
		}
	}

	fn error(&self) -> Option<&Error> {
		self.as_ref().err()
	}
}

impl ReturnCode for Result<usize, Error> {
	fn code(&self) -> i32 {
		match self {
			Ok(code) => i32::try_from(*code).unwrap_or_else(|_| Error::InvalidCode.code()),
			Err(e) => e.code(),
		}
	}

	fn error(&self) -> Option<&Error> {
		self.as_ref().err()
	}
}

impl ReturnCode for Result<Id, Error> {
	fn code(&self) -> i32 {
		match self {
			Ok(id) => i32::from(*id),
			Err(e) => e.code(),
		}
	}

	fn error(&self) -> Option<&Error> {
		self.as_ref().err()
	}
}

impl ReturnCode for Result<(), Error> {
	fn code(&self) -> i32 {
		match self {
			Ok(()) => 0,
			Err(e) => e.code(),
		}
	}

	fn error(&self) -> Option<&Error> {
		self.as_ref().err()
	}
}

impl ReturnCode for usize {
	fn code(&self) -> i32 {
		i32::try_from(*self).unwrap_or_else(|_| Error::InvalidCode.code())
	}
}

impl ReturnCode for Id {
	fn code(&self) -> i32 {
		i32::from(*self)
	}
}

struct LastError {
	message: CString,
	protocol: Option<moq_protocol_error>,
	retry: moq_retry,
}

thread_local! {
	/// Reason for the most recent error returned on this thread. FFI functions
	/// hand back only a numeric code, so we stash the human-readable message
	/// (and protocol details, when the failure is a session or stream code)
	/// here for `moq_error` / `moq_error_protocol` to retrieve.
	static LAST_ERROR: RefCell<Option<LastError>> = const { RefCell::new(None) };
}

/// Record the reason for an error return into this thread's `moq_error` slot.
///
/// Called at the FFI boundary (sync return and callback dispatch) right before
/// the numeric code is produced, so the conversion in `code()` stays pure.
fn record_error<C: ReturnCode>(ret: &C) {
	if let Some(err) = ret.error() {
		record(err);
	}
}

fn record(err: &Error) {
	// A message can quote peer input holding a NUL; escape it so the record always lands.
	let message = CString::new(err.to_string().replace('\0', "\\0")).expect("NULs escaped");
	LAST_ERROR.with(|cell| {
		*cell.borrow_mut() = Some(LastError {
			message,
			protocol: err.protocol(),
			retry: err.retry(),
		});
	});
}

/// Pointer to this thread's last error message, or null if none was recorded.
///
/// The pointer is valid until the next libmoq call on the same thread.
pub fn last_error_ptr() -> *const c_char {
	LAST_ERROR.with(|cell| {
		cell.borrow()
			.as_ref()
			.map_or(std::ptr::null(), |err| err.message.as_ptr())
	})
}

/// Copy this thread's last protocol error into `out`.
///
/// Returns true when the last error was a protocol failure and `out` was written.
pub fn last_protocol(out: &mut moq_protocol_error) -> bool {
	LAST_ERROR.with(|cell| match cell.borrow().as_ref().and_then(|err| err.protocol) {
		Some(protocol) => {
			*out = protocol;
			true
		}
		None => false,
	})
}

/// This thread's last error's retry verdict, or None if no error was recorded.
pub fn last_retry() -> Option<moq_retry> {
	LAST_ERROR.with(|cell| cell.borrow().as_ref().map(|err| err.retry))
}

/// Parse an i32 handle into an Id.
pub fn parse_id(id: u32) -> Result<Id, Error> {
	Id::try_from(id)
}

/// Parse an optional i32 handle (0 = None) into an Option<Id>.
pub fn parse_id_optional(id: u32) -> Result<Option<Id>, Error> {
	match id {
		0 => Ok(None),
		id => Ok(Some(parse_id(id)?)),
	}
}

/// Parse a C string pointer into a Url.
pub fn parse_url(url: *const c_char, url_len: usize) -> Result<Url, Error> {
	let url = unsafe { parse_str(url, url_len)? };
	Ok(Url::parse(url)?)
}

/// Parse a C string pointer into a &str.
///
/// Returns an empty string if the pointer is null.
///
/// # Safety
/// The caller must ensure that cstr is valid for 'a.
pub unsafe fn parse_str<'a>(cstr: *const c_char, cstr_len: usize) -> Result<&'a str, Error> {
	let slice = unsafe { parse_slice(cstr.cast::<u8>(), cstr_len)? };
	let string = std::str::from_utf8(slice)?;
	Ok(string)
}

/// Parse an optional C string, where a NULL or empty value means "unset".
///
/// Config setters use this so one function both sets and clears a knob, rather than
/// needing a paired `moq_client_clear_*` for every optional field.
///
/// # Safety
/// The caller must ensure that cstr is valid for 'a.
pub unsafe fn parse_str_optional<'a>(cstr: *const c_char, cstr_len: usize) -> Result<Option<&'a str>, Error> {
	if cstr.is_null() {
		return Ok(None);
	}

	let string = unsafe { parse_str(cstr, cstr_len)? };
	Ok((!string.is_empty()).then_some(string))
}

/// Parse a C array of [`crate::moq_string`] into owned strings.
///
/// A NULL array is only valid when `count` is zero, which yields an empty list.
///
/// # Safety
/// The caller must ensure that items is valid for count elements, and that each
/// element points to its own length in bytes.
pub unsafe fn parse_strings(items: *const crate::moq_string, count: usize) -> Result<Vec<String>, Error> {
	if count == 0 {
		return Ok(Vec::new());
	}
	if items.is_null() {
		return Err(Error::InvalidPointer);
	}
	let bytes = count
		.checked_mul(std::mem::size_of::<crate::moq_string>())
		.filter(|bytes| *bytes <= isize::MAX as usize)
		.ok_or(Error::InvalidPointer)?;
	if !(items as usize).is_multiple_of(std::mem::align_of::<crate::moq_string>())
		|| (items as usize).checked_add(bytes).is_none()
	{
		return Err(Error::InvalidPointer);
	}

	let items = unsafe { std::slice::from_raw_parts(items, count) };
	items
		.iter()
		.map(|item| Ok(unsafe { parse_str(item.data, item.len)? }.to_string()))
		.collect()
}

/// Parse a raw pointer and element count into a slice.
///
/// Returns an empty slice if both pointer and size are zero.
///
/// # Safety
/// The caller must ensure that data is valid for 'a.
pub unsafe fn parse_slice<'a, T>(data: *const T, size: usize) -> Result<&'a [T], Error> {
	if size == 0 {
		return Ok(&[]);
	}
	if data.is_null() {
		return Err(Error::InvalidPointer);
	}
	let bytes = size
		.checked_mul(std::mem::size_of::<T>())
		.filter(|bytes| *bytes <= isize::MAX as usize)
		.ok_or(Error::InvalidPointer)?;
	if !(data as usize).is_multiple_of(std::mem::align_of::<T>()) || (data as usize).checked_add(bytes).is_none() {
		return Err(Error::InvalidPointer);
	}

	let data = unsafe { std::slice::from_raw_parts(data, size) };
	Ok(data)
}

/// Validate an uninitialized C out-parameter without creating a reference to it.
pub unsafe fn out_ptr<T>(dst: *mut T) -> Result<*mut T, Error> {
	if dst.is_null()
		|| !(dst as usize).is_multiple_of(std::mem::align_of::<T>())
		|| (dst as usize).checked_add(std::mem::size_of::<T>()).is_none()
	{
		return Err(Error::InvalidPointer);
	}
	Ok(dst)
}

/// Validate a writable C array without creating a reference to uninitialized values.
pub unsafe fn out_array<T>(dst: *mut T, count: usize) -> Result<*mut T, Error> {
	if count == 0 {
		return Ok(dst);
	}
	let bytes = count
		.checked_mul(std::mem::size_of::<T>())
		.filter(|bytes| *bytes <= isize::MAX as usize)
		.ok_or(Error::InvalidPointer)?;
	let dst = unsafe { out_ptr(dst)? };
	if (dst as usize).checked_add(bytes).is_none() {
		return Err(Error::InvalidPointer);
	}
	Ok(dst)
}

/// Parse a required timestamp, refusing NULL with [Error::InvalidPointer].
///
/// # Safety
/// `timestamp` must be NULL or a valid pointer to a [crate::moq_timestamp].
pub unsafe fn parse_timestamp(timestamp: *const crate::moq_timestamp) -> Result<moq_net::Timestamp, Error> {
	let timestamp = *unsafe { timestamp.as_ref() }.ok_or(Error::InvalidPointer)?;
	Ok(timestamp.try_into()?)
}

#[cfg(test)]
mod tests {

	#[tokio::test]
	async fn a_driver_teardown_panic_reaches_its_owner() {
		struct Driver;
		impl moq_net::clock::Driver for Driver {
			fn poll(
				&mut self,
				_: moq_net::clock::Instant,
				_: &kio::Waiter,
			) -> Result<Option<moq_net::clock::Instant>, moq_net::Error> {
				Err(moq_net::Error::Closed)
			}
		}
		impl Drop for Driver {
			fn drop(&mut self) {
				panic!("injected driver teardown panic");
			}
		}
		let driver = crate::ffi::Background::driver(Driver);
		assert!(matches!(driver.finished().await, Err(Error::Panic)));
	}
	use super::*;

	#[tokio::test]
	async fn an_owned_driver_panic_wins_over_its_dropped_channels() {
		let driver = Background::new(async { panic!("injected origin driver panic") });
		assert!(matches!(
			driver.watch(std::future::pending::<Result<(), Error>>()).await,
			Err(Error::Panic)
		));
		assert!(matches!(
			driver
				.watch(async { Err::<(), _>(moq_net::Error::Stream(moq_net::StreamError::Cancel).into()) })
				.await,
			Err(Error::Panic)
		));
	}

	/// A background dropped before it reported reads as cancelled to a check and an await alike.
	#[tokio::test]
	async fn a_dropped_background_reads_cancelled_everywhere() {
		let result = kio::Producer::new(None);
		let background = Background {
			result: Some(result.consume()),
		};
		drop(result);
		let checked = background.check();
		let finished = background.finished().await;
		assert!(
			matches!(
				checked,
				Err(Error::Moq(moq_net::Error::Stream(moq_net::StreamError::Cancel)))
			) && matches!(
				finished,
				Err(Error::Moq(moq_net::Error::Stream(moq_net::StreamError::Cancel)))
			),
			"{checked:?} {finished:?}"
		);
	}

	struct PanickingDriver {
		dropped: Option<tokio::sync::oneshot::Sender<()>>,
		observed: std::sync::mpsc::Receiver<()>,
	}

	impl moq_net::clock::Driver for PanickingDriver {
		fn poll(
			&mut self,
			_: moq_net::clock::Instant,
			_: &kio::Waiter,
		) -> Result<Option<moq_net::clock::Instant>, moq_net::Error> {
			panic!("injected driver poll panic");
		}
	}

	impl Drop for PanickingDriver {
		fn drop(&mut self) {
			let _ = self.dropped.take().unwrap().send(());
			// Hold teardown until the foreign host has classified the dropped channel.
			let _ = self.observed.recv();
		}
	}

	#[tokio::test]
	async fn a_driver_panic_is_recorded_before_teardown_wakes_the_host() {
		let (dropped, closed) = tokio::sync::oneshot::channel();
		let (observed, ack) = std::sync::mpsc::channel();
		let driver = Background::driver(PanickingDriver {
			dropped: Some(dropped),
			observed: ack,
		});
		let result = driver
			.watch(async {
				let _ = closed.await;
				Err::<(), _>(moq_net::Error::Stream(moq_net::StreamError::Cancel).into())
			})
			.await;
		let _ = observed.send(());
		assert!(matches!(driver.finished().await, Err(Error::Panic)));
		assert!(
			matches!(result, Err(Error::Panic)),
			"host saw teardown before panic: {result:?}"
		);
	}

	#[test]
	fn empty_slices_ignore_dangling_and_unaligned_pointers() {
		let unaligned = std::ptr::dangling::<u8>().wrapping_add(1);
		assert_eq!(
			unsafe { parse_slice(unaligned.cast::<u32>(), 0) }.unwrap(),
			&[] as &[u32]
		);
		assert!(unsafe { parse_slice(unaligned.cast::<u32>(), 1) }.is_err());
		assert!(unsafe { parse_slice(std::ptr::NonNull::<u32>::dangling().as_ptr(), usize::MAX) }.is_err());
		assert!(unsafe { parse_strings(unaligned.cast(), 0) }.unwrap().is_empty());
	}

	#[test]
	fn writable_out_pointers_reject_null_and_misaligned_storage() {
		assert!(unsafe { out_ptr::<u64>(std::ptr::null_mut()) }.is_err());
		assert!(unsafe { out_ptr::<bool>(std::ptr::null_mut()) }.is_err());
		let unaligned = std::ptr::dangling::<u8>().wrapping_add(1).cast::<u64>();
		assert!(unsafe { out_ptr(unaligned.cast_mut()) }.is_err());
		assert!(unsafe { out_array::<u64>(std::ptr::null_mut(), 0) }.is_ok());
		assert!(unsafe { out_array::<u64>(std::ptr::null_mut(), usize::MAX) }.is_err());
	}

	#[test]
	fn out_pointer_writes_uninitialized_storage_only_after_validation() {
		let mut storage = std::mem::MaybeUninit::<u64>::uninit();
		let dst = unsafe { out_ptr(storage.as_mut_ptr()) }.unwrap();
		unsafe { dst.write(42) };
		assert_eq!(unsafe { storage.assume_init() }, 42);

		let mut present = std::mem::MaybeUninit::<bool>::uninit();
		let dst = unsafe { out_ptr(present.as_mut_ptr()) }.unwrap();
		unsafe { dst.write(true) };
		assert!(unsafe { present.assume_init() });
	}
}
