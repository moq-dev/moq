//! A debug-build lock-order checker, switched on with `KIO_LOCK_ORDER=1`.
//!
//! Every [`Lock`](crate::Lock) and every channel behind a [`Producer`](crate::Producer),
//! [`Consumer`](crate::Consumer), or [`Shared`](crate::Shared) belongs to a class: the type
//! it guards and where it was made (the call to `Lock::new`, `Producer::new`, or
//! `Shared::new`). Taking a lock
//! of class `B` while holding one of class `A` records the edge `A -> B` in a process-wide
//! graph, and an edge that closes a cycle (`A -> B` once `B -> ... -> A` is known) exits
//! the process with both orders' backtraces. Two threads that take the same two locks in
//! opposite orders can deadlock, but only when their timing collides; this catches the
//! inversion on any run where both orders happen, even sequentially on one thread.
//!
//! Classes share one node per role, so the graph stays as small as the code's lock roles
//! however many instances run. Nesting two instances of one class is a cycle too: nothing
//! orders them, so two threads nesting them in opposite orders deadlock.
//!
//! Release builds compile none of it, and debug builds pay one load per lock while the
//! variable is unset.

#[cfg(debug_assertions)]
pub(crate) use checked::*;
#[cfg(not(debug_assertions))]
pub(crate) use unchecked::*;

#[cfg(not(debug_assertions))]
mod unchecked {
	/// Where a lock was made, which release builds don't record.
	#[derive(Clone)]
	pub(crate) struct Site;

	impl Site {
		#[inline(always)]
		pub(crate) fn caller(_ty: &'static str) -> Self {
			Self
		}
	}

	/// A held lock, which release builds don't track.
	pub(crate) struct Held;

	impl Held {
		#[inline(always)]
		pub(crate) fn release(&mut self) {}
	}

	#[inline(always)]
	pub(crate) fn acquire(_: &Site) -> Held {
		Held
	}
}

#[cfg(debug_assertions)]
mod checked {
	use std::{
		backtrace::Backtrace,
		cell::RefCell,
		collections::{HashMap, HashSet, VecDeque},
		hash::{BuildHasherDefault, Hasher},
		io::Write,
		panic::Location,
		sync::{Mutex, OnceLock, PoisonError},
	};

	/// The variable that turns the checker on, which the repository's test runner sets.
	const VAR: &str = "KIO_LOCK_ORDER";

	fn enabled() -> bool {
		static ENABLED: OnceLock<bool> = OnceLock::new();
		*ENABLED.get_or_init(|| match std::env::var_os(VAR) {
			None => false,
			Some(value) if value == "1" => true,
			Some(value) => panic!("{VAR} must be 1 or unset, not {value:?}"),
		})
	}

	/// Where a lock was made, part of its class: one role made at one place, so two unrelated
	/// locks of the same type made in different places stay apart. Caches the class once
	/// looked up, so a take hashes nothing.
	#[derive(Clone)]
	pub(crate) struct Site {
		ty: &'static str,
		at: &'static Location<'static>,
		class: OnceLock<Class>,
	}

	impl Site {
		#[track_caller]
		pub(crate) fn caller(ty: &'static str) -> Self {
			Self {
				ty,
				at: Location::caller(),
				class: OnceLock::new(),
			}
		}
	}

	/// A class's name: the guarded type and where a lock of it was made.
	#[derive(Clone, PartialEq, Eq, Hash)]
	struct Name {
		ty: &'static str,
		site: (&'static str, u32, u32),
	}

	impl std::fmt::Display for Name {
		fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
			let (file, line, column) = self.site;
			write!(f, "{} made at {file}:{line}:{column}", self.ty)
		}
	}

	type Class = u32;

	#[derive(Default)]
	struct Graph {
		classes: HashMap<Name, Class>,
		names: Vec<Name>,
		/// Each class's successors: locks taken while holding it.
		next: Vec<Vec<Class>>,
		/// Where each edge was first taken.
		taken: HashMap<(Class, Class), Backtrace>,
	}

	impl Graph {
		fn class(&mut self, name: Name) -> Class {
			if let Some(&class) = self.classes.get(&name) {
				return class;
			}
			let class = Class::try_from(self.names.len()).expect("lock classes fit in u32");
			self.classes.insert(name.clone(), class);
			self.names.push(name);
			self.next.push(Vec::new());
			class
		}

		/// The shortest path of edges from `from` to `to`, if one exists.
		fn path(&self, from: Class, to: Class) -> Option<Vec<Class>> {
			let mut parent: HashMap<Class, Class> = HashMap::new();
			let mut queue = VecDeque::from([from]);
			while let Some(at) = queue.pop_front() {
				for &next in &self.next[at as usize] {
					if next == from || parent.contains_key(&next) {
						continue;
					}
					parent.insert(next, at);
					if next == to {
						let mut path = vec![to];
						while let Some(&prev) = parent.get(path.last().unwrap()) {
							path.push(prev);
						}
						path.reverse();
						return Some(path);
					}
					queue.push_back(next);
				}
			}
			None
		}

		fn report(&self, held: Class, taking: Class, back: &[Class]) -> String {
			let mut report = format!(
				"kio: lock-order cycle, which {VAR}=1 denies.\n\
				 Taking {} while holding {}, but the opposite order was taken before",
				self.names[taking as usize], self.names[held as usize]
			);
			if held == taking {
				report.push_str(
					": two locks of one class nest, which nothing orders. \
					 Release the first before taking the second.",
				);
			}
			for pair in back.windows(2) {
				let (from, to) = (pair[0], pair[1]);
				report.push_str(&format!(
					"\n\n{} was taken while holding {} at:\n{}",
					self.names[to as usize],
					self.names[from as usize],
					self.taken[&(from, to)]
				));
			}
			report.push_str(&format!(
				"\n\nand now {} is taken while holding {} at:\n{}",
				self.names[taking as usize],
				self.names[held as usize],
				Backtrace::force_capture()
			));
			report
		}
	}

	static GRAPH: Mutex<Option<Graph>> = Mutex::new(None);

	/// This thread's view: the locks it holds, and what it already looked up.
	#[derive(Default)]
	struct Local {
		/// The held locks' classes and tokens, in the order taken.
		held: Vec<(Class, u64)>,
		next_token: u64,
		/// Edges already in the graph, as `held << 32 | taken`.
		edges: HashSet<u64, BuildHasherDefault<Mix>>,
	}

	thread_local! {
		static LOCAL: RefCell<Local> = RefCell::new(Local::default());
	}

	/// A held lock's place in its thread's stack, released on drop.
	pub(crate) struct Held(Option<u64>);

	impl Held {
		/// Take the lock off this thread's stack, once it was released before its guard drops.
		pub(crate) fn release(&mut self) {
			let Some(token) = self.0.take() else { return };
			// Gone once the thread is tearing down its locals, and the stack with them.
			let _ = LOCAL.try_with(|local| {
				let mut local = local.borrow_mut();
				if let Some(index) = local.held.iter().rposition(|&(_, t)| t == token) {
					local.held.remove(index);
				}
			});
		}
	}

	impl Drop for Held {
		fn drop(&mut self) {
			self.release();
		}
	}

	/// One multiply per edge key, in place of SipHash: the keys are this process's own.
	#[derive(Default)]
	struct Mix(u64);

	impl Hasher for Mix {
		fn write(&mut self, bytes: &[u8]) {
			for &byte in bytes {
				self.write_u64(u64::from(byte));
			}
		}

		fn write_u64(&mut self, value: u64) {
			self.0 = (self.0 ^ value).wrapping_mul(0x9e37_79b9_7f4a_7c15);
		}

		fn finish(&self) -> u64 {
			self.0
		}
	}

	/// Record taking the lock made at `site`, before blocking on it.
	pub(crate) fn acquire(site: &Site) -> Held {
		if !enabled() {
			return Held(None);
		}
		let class = *site.class.get_or_init(|| {
			graph(|graph| {
				graph.class(Name {
					ty: site.ty,
					site: (site.at.file(), site.at.line(), site.at.column()),
				})
			})
		});
		let token = LOCAL.try_with(|local| {
			let mut local = local.borrow_mut();
			let local = &mut *local;
			for index in 0..local.held.len() {
				let held = local.held[index].0;
				let edge = u64::from(held) << 32 | u64::from(class);
				if local.edges.insert(edge) {
					graph(|graph| record(graph, held, class));
				}
			}

			local.next_token += 1;
			let token = local.next_token;
			local.held.push((class, token));
			token
		});
		Held(token.ok())
	}

	fn graph<R>(f: impl FnOnce(&mut Graph) -> R) -> R {
		let mut graph = GRAPH.lock().unwrap_or_else(PoisonError::into_inner);
		f(graph.get_or_insert_with(Graph::default))
	}

	/// Add the edge `held -> taking`, exiting if the graph already orders them the other way.
	fn record(graph: &mut Graph, held: Class, taking: Class) {
		if graph.taken.contains_key(&(held, taking)) {
			return;
		}
		let back = if held == taking {
			Some(vec![])
		} else {
			graph.path(taking, held)
		};
		if let Some(back) = back {
			let report = graph.report(held, taking, &back);
			// Exit rather than panic: a panic in a spawned task never reaches the test, and
			// one in a `Drop` that locks aborts. Exit rather than abort: an abort hands the
			// host's crash reporter a core dump. Written to the handle, since libtest's
			// capture of `eprintln!` dies with the process.
			let _ = writeln!(std::io::stderr(), "{report}");
			// libtest's exit code for a failed run.
			std::process::exit(101);
		}
		graph.next[held as usize].push(taking);
		graph.taken.insert((held, taking), Backtrace::force_capture());
	}
}

#[cfg(all(test, debug_assertions))]
mod tests {
	use crate::{Lock, Producer};

	/// Set in the child process [`checked`] starts, which runs the case itself.
	const CHILD: &str = "KIO_LOCK_ORDER_TEST_CHILD";

	/// Run `case` in a child process with the checker on, and assert whether it reported a
	/// cycle. In that child, run `case` and return.
	///
	/// Call it from the test's own thread, which libtest names after the test.
	fn checked(cycle: bool, case: fn()) {
		child(true, cycle, case);
	}

	/// [`checked`], with the checker on only if `enabled`, whatever the test runner set.
	fn child(enabled: bool, cycle: bool, case: fn()) {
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
		assert_eq!(reported, cycle, "{stdout}{stderr}");
	}

	struct First;
	struct Second;
	struct Third;

	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn an_inversion_on_one_thread_exits() {
		checked(true, || {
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
		checked(true, || {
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
		checked(true, || {
			// Made at one place, so one role.
			let [one, two] = [(); 2].map(|()| Producer::new(First));
			let _one = one.read();
			let _two = two.read();
		});
	}

	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn a_consistent_order_passes() {
		checked(false, || {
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
		checked(false, || {
			let parent = Lock::new(First);
			let child = Lock::new(First);
			let _parent = parent.lock();
			let _child = child.lock();
		});
	}

	#[test]
	#[cfg_attr(miri, ignore = "spawns a child process, which Miri cannot")]
	fn off_unless_enabled() {
		child(false, false, || {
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
}
