use crate::{Lock, Mutex, Producer};

/// Set in the child process [`checked`] starts, which runs the case itself.
const CHILD: &str = "KIO_LOCK_ORDER_TEST_CHILD";

/// Run `case` in a child process with the checker on, and assert whether it reported a
/// cycle. In that child, run `case` and return.
///
/// Call it from the test's own thread, which libtest names after the test.
fn checked(edges: usize, case: fn()) {
	child(true, edges, case);
}

/// [`checked`], with the checker on only if `enabled`, whatever the test runner set.
fn child(enabled: bool, edges: usize, case: fn()) {
	if std::env::var_os(CHILD).is_some() {
		case();
		return;
	}
	let test = std::thread::current()
		.name()
		.expect("checked runs on the test's own thread")
		.to_owned();
	let mut command = std::process::Command::new(std::env::current_exe().unwrap());
	command.args([&test, "--exact", "--test-threads=1"]).env(CHILD, "1");
	match enabled {
		true => command.env("KIO_LOCK_ORDER", "1"),
		false => command.env_remove("KIO_LOCK_ORDER"),
	};
	let output = command.output().unwrap();
	let stdout = String::from_utf8_lossy(&output.stdout);
	let stderr = String::from_utf8_lossy(&output.stderr);
	assert!(stdout.contains("running 1 test"), "no test named {test}: {stdout}");
	let reported = stderr.contains("lock-order cycle");
	let code = if reported { 101 } else { 0 };
	assert_eq!(output.status.code(), Some(code), "{stdout}{stderr}");
	assert_eq!(reported, edges > 0, "{stdout}{stderr}");
	// Each acquisition, including the closing edge, must point outside the wrappers.
	let caller = concat!("taken at ", file!(), ":");
	assert_eq!(stderr.matches(caller).count(), edges, "{stderr}");
}

struct First;
struct Second;
struct Third;

#[test]
#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
fn an_inversion_on_one_thread_exits() {
	checked(2, || {
		let a = Lock::new(First);
		let b = Lock::new(Second);
		{
			let _a = a.lock();
			let _b = b.lock();
		}
		let _b = b.lock();
		let _a = a.lock();
	});
}

#[test]
#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
fn an_inversion_across_threads_and_instances_exits() {
	checked(3, || {
		// Each call makes fresh instances of the same three roles.
		fn roles() -> (Producer<First>, Producer<Second>, Producer<Third>) {
			(Producer::new(First), Producer::new(Second), Producer::new(Third))
		}
		let (a, b, c) = roles();
		// Taken on different threads, never at once.
		std::thread::scope(|scope| {
			scope.spawn(|| {
				let _a = a.read();
				let _b = b.read();
			});
		});
		std::thread::scope(|scope| {
			scope.spawn(|| {
				let _b = b.read();
				let _c = c.read();
			});
		});
		let (a, _, c) = roles();
		let _c = c.read();
		let _a = a.read();
	});
}

#[test]
#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
fn nesting_one_class_exits() {
	checked(1, || {
		// Made at one place, so one role.
		let [one, two] = [(); 2].map(|()| Producer::new(First));
		let _one = one.read();
		let _two = two.read();
	});
}

#[test]
#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
fn a_consistent_order_passes() {
	checked(0, || {
		let a = Lock::new(First);
		let b = Producer::new(Second);
		for _ in 0..3 {
			let _a = a.lock();
			let _b = b.read();
		}
		// Released out of order, then taken alone in the other order: nothing nests.
		let held_a = a.lock();
		let held_b = b.read();
		drop(held_a);
		drop(held_b);
		drop(b.read());
		drop(a.lock());
	});
}

#[test]
#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
fn one_type_made_at_two_sites_is_two_classes() {
	checked(0, || {
		let parent = Lock::new(First);
		let child = Lock::new(First);
		let _parent = parent.lock();
		let _child = child.lock();
	});
}

#[test]
#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
fn mutex_inversion_on_one_thread_exits() {
	checked(2, || {
		let a = Mutex::new(First);
		let b = Mutex::new(Second);
		{
			let _a = a.lock();
			let _b = b.lock();
		}
		let _b = b.lock();
		let _a = a.lock();
	});
}

#[test]
#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
fn mutex_nesting_one_class_exits() {
	checked(1, || {
		let [one, two] = [(); 2].map(|()| Mutex::new(First));
		let _one = one.lock();
		let _two = two.lock();
	});
}

#[test]
#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
fn mutex_one_type_made_at_two_sites_is_two_classes() {
	checked(0, || {
		let parent = Mutex::new(First);
		let child = Mutex::new(First);
		let _parent = parent.lock();
		let _child = child.lock();
	});
}

#[test]
#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
fn off_unless_enabled() {
	child(false, 0, || {
		let a = Lock::new(First);
		let b = Lock::new(Second);
		{
			let _a = a.lock();
			let _b = b.lock();
		}
		let _b = b.lock();
		let _a = a.lock();
	});
}
