//! Session costs through the model-only relay over the shared in-memory scenarios.
#[path = "session/mod.rs"]
mod session;

use session::{
	Delivering, Fanout, Idle, IdleRoom, Model, RangeUpdates, Running, Span, delivering, fanning, idling, range_updates,
	round, tick,
	watches::{self, Watches},
};
use swole::bench;

session::benches!(Model);

/// Open a burst on an established session. Return the handles so teardown is untimed.
#[bench(args = watches::cases(), setup = watches::connect)]
fn session_watches(mut room: Running<Watches>) -> Running<Watches> {
	watches::open(&mut room);
	room
}

#[bench(
	args = session::delivery_meta(),
	setup = delivering::<Model>,
	before = tick::<Model>,
	bytes = session::Case::bytes
)]
fn session_delivery_meta(room: &mut Delivering<Model>) {
	round(room);
}

#[bench(
	args = session::spans(),
	setup = range_updates::<Model>,
	before = session::narrow::<Model>,
	items = |span: Span| span.requests
)]
fn session_range_updates(fixture: &mut Running<RangeUpdates<Model>>) {
	session::range_update(fixture);
}

#[bench(
	args = session::fanouts(),
	setup = fanning::<Model>,
	before = tick::<Model>,
	items = Fanout::groups
)]
fn session_fanout_threads(room: &mut Delivering<Model>) {
	round(room);
}

#[bench(args = session::idles(), setup = idling, items = |idle: Idle| idle.sessions)]
fn session_idle(room: &mut Running<IdleRoom>) {
	session::idle(room);
}

#[bench(
	args = session::group_open_cases(),
	setup = session::group_opening,
	items = session::GroupOpenCase::frames
)]
fn session_group_open(fixture: &mut Running<session::GroupOpen>) {
	session::group_open_round(fixture);
}

fn main() {
	swole::main();
}
