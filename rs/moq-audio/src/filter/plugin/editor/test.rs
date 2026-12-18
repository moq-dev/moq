use super::*;

/// Ask for editor `id` in `slot`, as [`Editor::request`] does, and return its phase.
fn request(slot: &mut Slot, id: u64) -> kio::Producer<Phase> {
	assert!(matches!(slot.window, Window::Free), "the window is taken");
	let phase = kio::Producer::new(Phase::Opening);
	slot.window = Window::Held(id, phase.clone());
	phase
}

fn phase(phase: &kio::Producer<Phase>) -> String {
	match &*phase.read() {
		Phase::Opening => "opening".into(),
		Phase::Refused(error) => format!("refused: {error}"),
		Phase::Open => "open".into(),
		Phase::Closed(Ok(())) => "closed".into(),
		Phase::Closed(Err(error)) => format!("closed: {error}"),
	}
}

/// Each request keeps how it ended, and what the host says of an earlier
/// editor never reaches a later one.
#[test]
fn each_request_keeps_its_own_ending() {
	let mut slot = Slot::default();
	let first = request(&mut slot, 0);
	slot.opened(0, None);
	assert_eq!(phase(&first), "open");
	slot.closed(0);
	assert_eq!(phase(&first), "closed");
	assert!(matches!(slot.window, Window::Free), "a closed editor holds the window");

	let second = request(&mut slot, 1);
	slot.opened(1, Some("no editor".into()));
	assert_eq!(phase(&second), "refused: no editor");
	assert!(matches!(slot.window, Window::Free), "a refused editor holds the window");

	let third = request(&mut slot, 2);
	// Late answers about earlier editors.
	slot.opened(0, None);
	slot.closed(0);
	slot.closed(1);
	assert_eq!(phase(&third), "opening");
	slot.opened(2, None);
	slot.closed(1);
	assert_eq!(phase(&third), "open");

	slot.stop(Some("gone".into()));
	assert_eq!(phase(&third), "closed: gone");
	assert_eq!(phase(&first), "closed");
	assert_eq!(phase(&second), "refused: no editor");
	assert!(matches!(&slot.window, Window::Stopped(reason) if reason == "gone"));
	// A later stop leaves the first reason.
	slot.stop(None);
	assert!(matches!(&slot.window, Window::Stopped(reason) if reason == "gone"));
}

/// An editor the host opens and closes before the chain looks still opened,
/// while one the host stops before answering never did.
#[test]
fn an_answer_decides_whether_it_opened() {
	let mut slot = Slot::default();
	let quick = request(&mut slot, 0);
	slot.opened(0, None);
	slot.closed(0);
	assert_eq!(phase(&quick), "closed");

	let opening = request(&mut slot, 1);
	slot.stop(None);
	assert_eq!(phase(&opening), "refused: the plugin host stopped");
	// Its answer, sent before the host stopped, comes too late to count.
	slot.opened(1, None);
	assert_eq!(phase(&opening), "refused: the plugin host stopped");
}
