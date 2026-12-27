//! Exhaustively run the real [`Driver`] under an executor that polls it only once woken, with the
//! export's task shapes: a catalog watcher among the leads that starts a rendition's media watcher
//! through its own spawner, a rendition holding that watcher's [`Owner`] and a spawner, a
//! broadcaster holding the root spawner and the catalog watcher, and a recording cursor holding the
//! rendition.
//!
//! The resized media and the catalog reconfiguring for it are separate tracks, arriving in either
//! order. Whenever both are ready while the broadcaster lives, the catalog watcher retires the
//! rendition before its media watcher reads that group; a group arriving ahead of its catalog is
//! the media watcher's to hold until the retire hands it over, which
//! `a_resize_ahead_of_the_catalog_hands_over_in_every_order` checks through the real listing.
//! The driver never finishes while a cursor keeps a rendition's media flowing; and once every
//! owner drops, it finishes (`klaw::live`, weakly fair polls), so no task strands and no wakeup is
//! lost.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Wake, Waker};

use klaw::{Disabled, Fair, Fairness, Machine, Property};

use super::{Driver, Owner, Spawner};

/// What the publisher has sent: the catalog's version and the media.
#[derive(Clone, Copy, Debug, Default)]
struct Env {
	/// 0 before the catalog lists the rendition, 1 once it does, 2 once it reconfigures it.
	catalog: u8,
	/// The first group published under the reconfigure arrived.
	resized: bool,
	/// The media track ended.
	ended: bool,
}

/// A rendition: its media watcher's owner, the spawner its fanout holds, and what the watcher
/// shares with the catalog watcher.
struct Rendition {
	_owner: Owner,
	_spawner: Spawner,
	shared: Arc<Watch>,
}

#[derive(Default)]
struct Watch {
	/// The catalog version the rendition was built for.
	config: u8,
	/// The catalog watcher retired it.
	retired: AtomicBool,
	/// Its media ended.
	ended: AtomicBool,
}

/// What every task records for the checker.
#[derive(Default)]
struct Log {
	/// The tasks polled in this driver poll, in order: `true` for the catalog watcher.
	polled: Vec<bool>,
	/// The broadcaster dropped, ending the catalog watcher: a recording outliving it follows its
	/// track with no catalog to retire it.
	unfollowed: bool,
	/// The media watcher read a resized group ahead of the catalog listing its config.
	ahead: bool,
	broken: Option<&'static str>,
}

struct Waked(AtomicBool);

impl Wake for Waked {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::SeqCst);
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Op {
	/// The catalog lists the rendition.
	Catalog,
	/// The catalog reconfigures it.
	Reconfigure,
	/// The first group published under the reconfigure arrives, before or after the catalog
	/// does.
	Resized,
	/// The media track ends.
	End,
	/// A recording cursor takes the listed rendition.
	Record,
	/// The cursor drops.
	Unrecord,
	/// The broadcaster drops, releasing its spawner, the catalog watcher, and its rendition set.
	Drop,
	/// The executor polls the woken driver.
	Poll,
}

/// In the order the search takes ops between two polls: no task sees them until the next poll,
/// so their order there changes nothing: [`Op::Resized`] then [`Op::Reconfigure`] is both
/// arriving together.
const OPS: [Op; 8] = [
	Op::Catalog,
	Op::Resized,
	Op::Reconfigure,
	Op::End,
	Op::Record,
	Op::Unrecord,
	Op::Drop,
	Op::Poll,
];

/// The export, its driver, and the executor's waker.
struct World {
	driver: Driver,
	waked: Arc<Waked>,
	waiter: kio::Waiter,
	env: kio::Producer<Env>,
	log: Arc<Mutex<Log>>,
	/// The broadcaster's spawner, catalog watcher, and rendition set.
	broadcaster: Option<(Spawner, Owner)>,
	set: Arc<Mutex<Option<Arc<Rendition>>>>,
	cursor: Option<Arc<Rendition>>,
	/// A cursor took a rendition; one is enough.
	recorded: bool,
	ready: bool,
}

/// The catalog watcher: builds the rendition when the catalog lists it, starting its media
/// watcher, and retires it on a reconfigure.
fn catalog(
	spawner: Spawner,
	env: kio::Consumer<Env>,
	set: Arc<Mutex<Option<Arc<Rendition>>>>,
	log: Arc<Mutex<Log>>,
) -> impl kio::Task<Output = ()> + Send + 'static {
	let mut seen = 0;
	move |waiter: &kio::Waiter| {
		log.lock().unwrap().polled.push(true);
		let version = env.read().catalog;
		if version > seen {
			let mut listed = set.lock().unwrap();
			if seen == 1
				&& let Some(old) = listed.take()
			{
				old.shared.retired.store(true, Ordering::SeqCst);
			}
			if seen == 0 {
				// Built for whatever the catalog says by now.
				let shared = Arc::new(Watch {
					config: version,
					..Watch::default()
				});
				let owner = spawner.spawn(media(env.clone(), shared.clone(), log.clone()));
				*listed = Some(Arc::new(Rendition {
					_owner: owner,
					_spawner: spawner.clone(),
					shared,
				}));
			}
			seen = version;
		}
		let _ = env.poll(waiter, |_| Poll::<()>::Pending);
		Poll::Pending
	}
}

/// A rendition's media watcher: reads groups into its rendition until its track ends.
fn media(
	env: kio::Consumer<Env>,
	shared: Arc<Watch>,
	log: Arc<Mutex<Log>>,
) -> impl kio::Task<Output = ()> + Send + 'static {
	let mut read = false;
	move |waiter: &kio::Waiter| {
		let mut log = log.lock().unwrap();
		log.polled.push(false);
		let now = *env.read();
		if now.resized && !std::mem::replace(&mut read, true) {
			// A retired rendition leaves the groups published after its config to its successor;
			// one ahead of the catalog it holds, as the catalog watcher can't have retired it yet.
			if shared.config < 2 && !shared.retired.load(Ordering::SeqCst) && !log.unfollowed {
				match now.catalog < 2 {
					true => log.ahead = true,
					false => _ = log.broken.get_or_insert("RetireBeforeRead"),
				}
			}
		}
		if now.ended {
			shared.ended.store(true, Ordering::SeqCst);
			return Poll::Ready(());
		}
		let _ = env.poll(waiter, |_| Poll::<()>::Pending);
		Poll::Pending
	}
}

impl World {
	fn new() -> Self {
		let (spawner, driver) = Spawner::new();
		let waked = Arc::new(Waked(AtomicBool::new(true)));
		let waiter = kio::Waiter::new(Waker::from(waked.clone()));
		let env = kio::Producer::new(Env::default());
		let log = Arc::new(Mutex::new(Log::default()));
		let set = Arc::new(Mutex::new(None));
		let lead = spawner.lead(catalog(spawner.clone(), env.consume(), set.clone(), log.clone()));
		Self {
			driver,
			waked,
			waiter,
			env,
			log,
			broadcaster: Some((spawner, lead)),
			set,
			cursor: None,
			recorded: false,
			ready: false,
		}
	}

	fn publish(&self, f: impl FnOnce(&mut Env) -> bool) -> Result<(), Disabled> {
		let mut env = self.env.write().map_err(|_| Disabled)?;
		match f(&mut env) {
			true => Ok(()),
			false => Err(Disabled),
		}
	}

	fn apply(&mut self, op: Op) -> Result<(), Disabled> {
		match op {
			Op::Catalog => self.publish(|env| {
				let ok = env.catalog == 0;
				env.catalog = 1;
				ok
			})?,
			Op::Reconfigure => self.publish(|env| {
				let ok = env.catalog == 1;
				env.catalog = env.catalog.max(2);
				ok
			})?,
			Op::Resized => self.publish(|env| {
				let ok = env.catalog >= 1 && !env.resized && !env.ended;
				env.resized |= ok;
				ok
			})?,
			Op::End => self.publish(|env| !std::mem::replace(&mut env.ended, true))?,
			Op::Record => {
				let listed = self.set.lock().unwrap().clone();
				let rendition = listed.filter(|_| !self.recorded).ok_or(Disabled)?;
				self.recorded = true;
				self.cursor = Some(rendition);
			}
			Op::Unrecord => {
				self.cursor.take().ok_or(Disabled)?;
			}
			Op::Drop => {
				self.broadcaster.take().ok_or(Disabled)?;
				self.set.lock().unwrap().take();
				self.log.lock().unwrap().unfollowed = true;
			}
			Op::Poll => {
				if self.ready || !self.waked.0.swap(false, Ordering::SeqCst) {
					return Err(Disabled);
				}
				self.log.lock().unwrap().polled.clear();
				self.ready = self.driver.poll(&self.waiter).is_ready();
				let mut log = self.log.lock().unwrap();
				if log.polled.windows(2).any(|pair| !pair[0] && pair[1]) {
					log.broken.get_or_insert("LeadsFirst");
				}
				// A recording keeps its rendition's media flowing until its track ends.
				let flowing = (self.cursor.as_ref()).is_some_and(|r| !r.shared.ended.load(Ordering::SeqCst));
				if self.ready && flowing {
					log.broken.get_or_insert("CursorKeepsMediaFlowing");
				}
			}
		}
		Ok(())
	}
}

/// The ops so far, and what the export showed after them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Model {
	ops: Vec<Op>,
	/// Every owner dropped: the broadcaster and the cursor.
	released: bool,
	/// The driver finished.
	ready: bool,
	/// See [`Log::ahead`].
	ahead: bool,
	broken: Option<&'static str>,
}

impl Machine for Model {
	type Event = Op;

	fn step(&self, op: Op, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		let index = |op: &Op| OPS.iter().position(|o| o == op);
		if let Some(last) = self.ops.last()
			&& op != Op::Poll
			&& *last != Op::Poll
			&& index(&op) < index(last)
		{
			return Err(Disabled);
		}
		// Replayed from the start: the real driver and its tasks don't clone.
		let mut world = World::new();
		for op in &self.ops {
			world.apply(*op).expect("replayed ops were enabled");
		}
		world.apply(op)?;
		let next = cx.mutate();
		next.ops.push(op);
		next.released = world.broadcaster.is_none() && world.cursor.is_none();
		next.ready = world.ready;
		let log = world.log.lock().unwrap();
		next.ahead = log.ahead;
		next.broken = log.broken;
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		self.broken.map_or(Ok(()), Err)
	}

	fn events(&self, out: &mut Vec<Op>) {
		out.extend(OPS);
	}

	fn quiet(&self) -> Result<(), &'static str> {
		Ok(())
	}
}

impl Fair for Model {
	type Class = ();

	/// The executor polls a woken driver eventually; the publisher and the owners promise nothing.
	fn fairness(&self, op: &Op, _: &Self, out: &mut Vec<Fairness<()>>) {
		if *op == Op::Poll {
			out.push(Fairness::Weak(()));
		}
	}
}

fn drains() -> [Property<'static, Model>; 1] {
	[Property::leads_to(
		"Drains",
		|m: &Model| m.released,
		|m: &Model| m.ready,
	)]
}

#[test]
#[cfg_attr(miri, ignore = "exhaustive driver search")]
fn the_driver_drains_and_leads_first() {
	let stats = klaw::checker(Model::default()).live(&drains()).unwrap().stats;
	assert!(stats.distinct > 1_000, "{stats:?}");
}

/// The search reaches each case its rules are about.
#[test]
#[cfg_attr(miri, ignore = "exhaustive driver search")]
fn the_search_reaches_each_case() {
	let found = |name: &str, f: fn(&Model) -> bool| {
		let found = klaw::checker(Model::default()).find(f).unwrap();
		assert!(found.is_some(), "{name}");
	};
	// The second poll after the catalog runs the media watcher the first one started.
	fn started(m: &Model, c: usize, r: usize) -> bool {
		m.ops[c..r].iter().filter(|o| **o == Op::Poll).count() >= 2
	}
	// A reconfigure and its group, both ready in one poll after the media watcher started.
	found("reconfigure with its group", |m| {
		let at = |op| m.ops.iter().position(|o| *o == op);
		matches!((at(Op::Catalog), at(Op::Resized), at(Op::Reconfigure)), (Some(c), Some(g), Some(r))
			if started(m, c, g) && g + 1 == r && r + 2 == m.ops.len() && m.ops.last() == Some(&Op::Poll))
	});
	// The resized group read ahead of its catalog, which then retires the rendition, and the
	// driver drains.
	found("resized media ahead of the catalog", |m| {
		let at = |op| m.ops.iter().position(|o| *o == op);
		matches!((at(Op::Catalog), at(Op::Resized), at(Op::Reconfigure)), (Some(c), Some(g), Some(r))
			if g < r && started(m, c, g) && m.ops[g..r].contains(&Op::Poll))
			&& m.ahead
			&& m.ready
	});
	// The broadcaster dropped while a cursor kept recording, then the driver finished.
	found("recording outlives the broadcaster", |m| {
		let at = |op| m.ops.iter().position(|o| *o == op);
		matches!((at(Op::Record), at(Op::Drop), at(Op::Unrecord)), (Some(r), Some(d), Some(u)) if r < d && d < u)
			&& m.ready
	});
}
