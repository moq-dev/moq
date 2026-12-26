use super::*;
use crate::gpu::Health;

/// A UUID no other test uses, since records are process-wide.
fn identity(name: &[u8; 16]) -> Identity {
	Identity::Uuid(*name)
}

#[test]
fn sessions_count_while_open_and_per_device() {
	let here = identity(b"sessions-count-a");
	let there = identity(b"sessions-count-b");
	let encoder = Context::open(here).session(Role::Encoder);
	let decoders = [(); 2].map(|()| Context::open(here).session(Role::Decoder));
	let state = Record::of(here).read();
	assert_eq!((state.encoders, state.decoders), (1, 2));
	assert_eq!(Record::of(there).read(), State::default());

	drop(encoder);
	drop(decoders);
	assert_eq!(Record::of(here).read(), State::default());
}

#[test]
fn a_loss_outlives_the_session_that_saw_it() {
	let device = identity(b"loss-outlives-it");
	let session = Context::open(device).session(Role::Encoder);
	session.lost();
	drop(session);
	assert!(Record::of(device).read().is_lost());
}

#[test]
fn only_a_handle_opened_since_the_loss_shows_recovery() {
	let device = identity(b"recovery-is-shwn");
	let record = Record::of(device);
	let (failed, sibling) = (Context::open(device), Context::open(device));
	failed.lost();
	sibling.worked();
	assert!(record.read().is_lost(), "work from before the loss proves nothing");

	Context::open(device).worked();
	assert!(!record.read().is_lost());
	assert_eq!(record.read().recovered, 1);
}

#[test]
fn a_loss_reported_twice_does_not_undo_the_recovery() {
	let device = identity(b"loss-is-repeated");
	let record = Record::of(device);
	let (first, second) = (Context::open(device), Context::open(device));
	first.lost();
	let reopened = Context::open(device);
	reopened.worked();
	// A sibling drains the same failure late, as an encoder does when it drops.
	second.lost();
	first.lost();
	assert!(!record.read().is_lost());

	reopened.lost();
	assert!(record.read().is_lost(), "a new loss still counts");
}

#[test]
fn driver_events_lose_and_recover_the_device() {
	let record = Record::default();
	record.wedged(1);
	record.wedged(2);
	assert!(record.read().is_lost());
	record.reset(3);
	assert!(!record.read().is_lost());
	let recovered = record.read().recovered;
	record.reset(4);
	assert_ne!(
		record.read().recovered,
		recovered,
		"a reset nothing here noticed still shows"
	);
}

#[test]
fn every_monitor_hears_an_event_that_happened_once() {
	let record = Record::default();
	record.reset(7);
	record.reset(7);
	assert_eq!(record.read().recovered, 1);

	record.wedged(8);
	record.reset(9);
	record.wedged(8);
	assert!(!record.read().is_lost(), "a slow monitor drains an old wedge");
}

#[test]
fn a_codec_noticing_a_recovered_reset_late_does_not_lose_the_device() {
	let device = identity(b"reset-seen-later");
	let record = Record::of(device);
	let (idle, survivor) = (Context::open_at(record.clone(), 0), Context::open_at(record.clone(), 0));
	record.reset(1);
	idle.lost();
	assert!(!record.read().is_lost());

	// It works after the reset, so what it reports next is about the device now.
	survivor.clone().worked();
	survivor.lost();
	assert!(record.read().is_lost());
}

/// What happens to a device, in the order it happens.
#[derive(Clone, Copy, Debug)]
enum Step {
	/// The device fails and the kernel says nothing.
	Fail,
	/// The kernel resets it, then says so.
	Reset,
	/// The kernel gives it up, then says so. A handle opened later works once it is rebound.
	Wedge,
	Open,
	/// The newest handle finishes work.
	Work,
	/// The oldest handle that failed reports it, as each may do at any later time.
	Report,
	/// The newest handle reports that it failed.
	ReportNewest,
}

const STEPS: [Step; 7] = [
	Step::Fail,
	Step::Reset,
	Step::Wedge,
	Step::Open,
	Step::Work,
	Step::Report,
	Step::ReportNewest,
];

/// The device's health after `steps`, for a monitor that drains events after each step that
/// `drains` picks and takes its first snapshot at the end. `None` where the steps cannot happen.
fn run(steps: &[Step], drains: impl Fn(usize) -> bool) -> Option<Health> {
	let record = Arc::new(Record::default());
	let mut handles: Vec<(Context, bool)> = Vec::new();
	let mut pending = Vec::new();
	let mut sequence = 0;
	let drain = |pending: &mut Vec<(u64, bool)>| {
		for (sequence, reset) in pending.drain(..) {
			if reset {
				record.reset(sequence);
			} else {
				record.wedged(sequence);
			}
		}
	};
	for (index, step) in steps.iter().enumerate() {
		match step {
			Step::Open => handles.push((Context::open_at(record.clone(), sequence), true)),
			Step::Work => handles.last().filter(|(_, works)| *works)?.0.worked(),
			Step::Report => handles.iter().find(|(_, works)| !works)?.0.lost(),
			Step::ReportNewest => handles.last().filter(|(_, works)| !works)?.0.lost(),
			Step::Fail | Step::Reset | Step::Wedge => {
				handles.iter_mut().for_each(|(_, works)| *works = false);
				if !matches!(step, Step::Fail) {
					sequence += 1;
					pending.push((sequence, matches!(step, Step::Reset)));
				}
			}
		}
		if drains(index) {
			drain(&mut pending);
		}
	}
	drain(&mut pending);
	let state = record.read();
	Some(match (state.is_lost(), state.recovered > 0) {
		(true, _) => Health::Lost,
		(false, true) => Health::Reset,
		(false, false) => Health::Usable,
	})
}

/// A monitor drains events only when it takes a snapshot, by which time codecs may have failed
/// again or recovered. Every such delay must end where draining each event at once does.
#[test]
fn health_does_not_depend_on_when_events_are_drained() {
	const LENGTH: u32 = 6;
	let mut checked = 0;
	for code in 0..STEPS.len().pow(LENGTH) {
		let steps: Vec<_> = (0..LENGTH)
			.map(|place| STEPS[code / STEPS.len().pow(place) % STEPS.len()])
			.collect();
		let Some(expected) = run(&steps, |_| true) else {
			continue;
		};
		checked += 1;
		let failure = steps
			.iter()
			.rfind(|step| matches!(step, Step::Fail | Step::Reset | Step::Wedge));
		if matches!(failure, Some(Step::Reset)) || matches!(steps[..], [.., Step::Open, Step::Work]) {
			assert_ne!(expected, Health::Lost, "{steps:?} ends with a working device");
		}
		for drained in 0..1_u32 << (LENGTH - 1) {
			let late = run(&steps, |index| drained >> index & 1 == 1);
			assert_eq!(late, Some(expected), "{steps:?} drained at {drained:06b}");
		}
	}
	assert!(checked > 1_000, "only {checked} sequences can happen");
}
