use super::*;

const SD: Size = Size {
	width: 426,
	height: 240,
};
const HD: Size = Size {
	width: 1280,
	height: 720,
};
const KEY: SessionId = SessionId { connection: 1, id: 1 };

fn rendition(name: &str, size: Size) -> Rendition {
	Rendition {
		name: name.into(),
		width: size.width,
		height: size.height,
		bitrate: 1_000_000,
		framerate: 30,
	}
}

/// A stream with the demo's shape: an sd and an hd camera, and the
/// worker's sd and hd renditions.
fn state() -> (State, Arc<AtomicBool>, Arc<AtomicBool>) {
	let mut state = State {
		session: Some(Session {
			key: KEY,
			renditions: vec![rendition("sd", SD), rendition("hd", HD)],
		}),
		demand: 0,
		demand_pending: false,
		resync: 0,
		sources: Vec::new(),
		device: None,
		failed: None,
		target: None,
		generation: 0,
		latest: vec![None; 2],
	};
	let (sd, hd) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
	state.sources.push(Attached {
		id: 10,
		size: SD,
		wanted: sd.clone(),
	});
	state.sources.push(Attached {
		id: 20,
		size: HD,
		wanted: hd.clone(),
	});
	state.retarget();
	(state, sd, hd)
}

fn demand(state: &mut State, mask: u8) {
	state.resync |= mask & !state.demand;
	state.demand = mask;
	state.retarget();
}

fn planned(plan: &Plan) -> Vec<(usize, bool)> {
	plan.renditions
		.iter()
		.map(|planned| (planned.index, planned.keyframe))
		.collect()
}

#[test]
fn nothing_renders_without_demand() {
	let (mut state, sd, hd) = state();
	assert_eq!(state.target, None);
	assert!(!sd.load(Ordering::Acquire) && !hd.load(Ordering::Acquire));
	assert!(state.plan(10, state.generation, 1).is_none());
}

#[test]
fn renders_the_smallest_camera_covering_the_largest_demand() {
	let (mut state, sd, hd) = state();
	demand(&mut state, 0b01);
	assert_eq!(state.target, Some(10));
	assert!(sd.load(Ordering::Acquire) && !hd.load(Ordering::Acquire));

	// SD and HD together render once, from the HD camera.
	demand(&mut state, 0b11);
	assert_eq!(state.target, Some(20));
	assert!(!sd.load(Ordering::Acquire) && hd.load(Ordering::Acquire));
	let plan = state.plan(20, state.generation, 1).unwrap();
	assert_eq!(planned(&plan), vec![(0, true), (1, true)]);
}

#[test]
fn resuming_and_switching_force_idrs_once() {
	let (mut state, ..) = state();
	demand(&mut state, 0b01);
	let generation = state.generation;
	assert_eq!(planned(&state.plan(10, generation, 1).unwrap()), vec![(0, true)]);
	assert_eq!(planned(&state.plan(10, generation, 2).unwrap()), vec![(0, false)]);

	// Parking and resuming the same camera still starts at an IDR.
	demand(&mut state, 0);
	demand(&mut state, 0b01);
	assert_eq!(planned(&state.plan(10, state.generation, 3).unwrap()), vec![(0, true)]);

	// An explicit keyframe request.
	state.resync |= 0b01;
	assert_eq!(planned(&state.plan(10, state.generation, 4).unwrap()), vec![(0, true)]);
}

#[test]
fn pictures_from_before_a_switch_are_not_encoded() {
	let (mut state, ..) = state();
	demand(&mut state, 0b01);
	let before = state.generation;
	demand(&mut state, 0b11);
	// The SD camera's queued picture, and even an HD picture stamped before
	// the switch, are stale.
	assert!(state.plan(10, before, 1).is_none());
	assert!(state.plan(20, before, 1).is_none());
	assert!(state.plan(20, state.generation, 1).is_some());
}

#[test]
fn a_rendition_never_encodes_an_instant_twice() {
	let (mut state, ..) = state();
	demand(&mut state, 0b01);
	// The SD camera captured tick 5 and it was encoded.
	assert_eq!(planned(&state.plan(10, state.generation, 5).unwrap()), vec![(0, true)]);
	// HD demand arrives mid-tick; the HD camera's picture of the same tick
	// feeds only HD, and SD's IDR waits for the next tick.
	demand(&mut state, 0b11);
	let generation = state.generation;
	assert_eq!(planned(&state.plan(20, generation, 5).unwrap()), vec![(1, true)]);
	assert_eq!(
		planned(&state.plan(20, generation, 6).unwrap()),
		vec![(0, true), (1, false)]
	);
	// Nor does time run backwards.
	assert_eq!(planned(&state.plan(20, generation, 4).unwrap()), vec![]);
}

#[test]
fn losing_the_camera_falls_back_to_one_that_still_covers() {
	let (mut state, sd, hd) = state();
	demand(&mut state, 0b01);
	assert_eq!(state.target, Some(10));
	let generation = state.generation;
	state.sources.retain(|source| source.id != 10);
	state.retarget();
	// The HD camera covers SD too.
	assert_eq!(state.target, Some(20));
	assert!(hd.load(Ordering::Acquire));
	assert!(state.generation > generation);
	let _ = sd;

	// Nothing covers HD once its camera is gone.
	demand(&mut state, 0b10);
	state.sources.clear();
	state.retarget();
	assert_eq!(state.target, None);
}

#[test]
fn closing_the_session_parks_the_cameras() {
	let (mut state, sd, _) = state();
	demand(&mut state, 0b01);
	assert!(sd.load(Ordering::Acquire));
	state.session = None;
	state.demand = 0;
	state.retarget();
	assert!(!sd.load(Ordering::Acquire));
}

#[test]
fn a_lost_packet_drops_its_rendition_until_the_next_idr() {
	let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
	let output = Output::default();
	output.connect(KEY.connection, Arc::new(socket));
	let send = |gate: &mut Gate, number: u64, keyframe: bool| {
		assert!(gate.admit(0, keyframe));
		let sent = output.try_send(
			KEY.connection,
			protocol::Frame {
				id: KEY.id,
				rendition: 0,
				frame: number,
				timestamp_us: number,
				keyframe,
				payload: Bytes::new(),
			},
		);
		gate.sent(0, keyframe, &sent)
	};
	let mut gate = Gate::default();
	assert!(!send(&mut gate, 0, true));
	assert!(!send(&mut gate, 1, false));
	// The third frame overflows this rendition and requests an IDR.
	assert!(send(&mut gate, 2, false));
	assert!(!gate.admit(0, false));
	assert!(gate.admit(1, false));
	// A dropped IDR requests another. Only a queued one heals the chain.
	assert!(send(&mut gate, 3, true));
	assert!(matches!(output.next(KEY.connection), Some(Event::Frame(frame)) if frame.frame == 0));
	assert!(!gate.admit(0, false));
	assert!(!send(&mut gate, 4, true));
	assert!(gate.admit(0, false));
	// A departed worker neither breaks nor heals anything.
	assert!(!gate.sent(1, false, &Sent::Gone));
	assert!(gate.admit(1, false));
}

fn stream() -> (Stream, mpsc::Receiver<Work>) {
	let (work, rx) = mpsc::channel();
	let stream = Stream {
		name: "truck".into(),
		state: Mutex::new(state().0),
		work,
		thread: Mutex::new(None),
	};
	(stream, rx)
}

#[test]
fn a_failed_producer_rejects_open_without_a_probe() {
	let (stream, rx) = stream();
	let session = stream.state.lock().session.take().unwrap();
	stream.fail_producer(10, "copy failed");
	stream.open(session);
	assert!(matches!(rx.try_recv(), Ok(Work::Fail(KEY, message)) if message.contains("copy failed")));
	assert!(rx.try_recv().is_err());
}

#[test]
fn last_detach_releases_encoders_but_preserves_the_configured_session() {
	let (stream, rx) = stream();
	let device = Device {
		device_uuid: [1; 16],
		driver_uuid: [0; 16],
		render_node: None,
	};
	stream.state.lock().device = Some(device);
	stream.demand(KEY, 3).unwrap();
	assert!(matches!(rx.try_recv(), Ok(Work::Demand)));
	assert_eq!(stream.state.lock().take_demand(), Some((KEY, 3)));
	stream.plan(20, stream.generation(), 1).unwrap();

	stream.detach(10);
	assert!(rx.try_recv().is_err());
	stream.detach(20);
	assert!(matches!(rx.try_recv(), Ok(Work::Demand)));
	let (key, mask) = stream.state.lock().take_demand().unwrap();
	assert_eq!((key, mask), (KEY, 0));
	let mut encoders = [Some(()), Some(())];
	reconcile(&mut encoders, mask, |_| unreachable!()).unwrap();
	assert_eq!(encoders, [None, None]);

	// Demand changes while detached must not reopen encoders either.
	stream.demand(KEY, 2).unwrap();
	assert!(matches!(rx.try_recv(), Ok(Work::Demand)));
	assert_eq!(stream.state.lock().take_demand(), Some((KEY, 0)));
	stream.attach(30, device, HD, Arc::default()).unwrap();
	assert!(rx.try_recv().is_err(), "reattach must not send another Open or Config");
	let plan = stream.plan(30, stream.generation(), 2).unwrap();
	assert_eq!((plan.session, plan.demand), (KEY, 2));
	assert_eq!(planned(&plan), vec![(1, true)]);
}

#[test]
fn demand_wakes_the_encoder_thread_without_a_frame() {
	let (stream, rx) = stream();
	let live = Arc::new(());
	let mut encoders = [None, None];
	let mut opens = 0;
	for (mask, expected) in [(0, 0), (1, 1), (3, 2), (1, 2), (0, 2), (1, 3), (0, 3)] {
		stream.demand(KEY, mask).unwrap();
		if expected > 0 {
			assert!(matches!(rx.try_recv(), Ok(Work::Demand)));
		}
		let (key, demand) = stream.state.lock().take_demand().unwrap();
		assert_eq!((key, demand), (KEY, mask));
		reconcile(&mut encoders, demand, |_| {
			opens += 1;
			Ok(live.clone())
		})
		.unwrap();
		assert_eq!(opens, expected);
		assert_eq!(Arc::strong_count(&live) - 1, mask.count_ones() as usize);
	}
}
