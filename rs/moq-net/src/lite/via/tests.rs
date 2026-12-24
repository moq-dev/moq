use super::*;
use crate::lite::Setup;

fn relays(ids: impl IntoIterator<Item = u64>) -> crate::model::via::Relays {
	ids.into_iter().map(|id| NodeId::new(id).unwrap()).collect()
}

/// Relay 9's ear for what the peer it may be, relay 1, says of `told`.
fn hear(node: Option<u64>, told: &Told) -> Hear {
	Hear {
		node: node.map(|id| NodeId::new(id).unwrap()),
		peer: PeerSetup::new(false, crate::transport::Address::Setup),
		stream: told.stream(),
		pending: None,
	}
}

fn declare(hear: &Hear, node: Option<u64>) {
	let node = node.map(|id| NodeName::new(NodeId::new(id).unwrap()));
	let setup = Setup {
		node,
		..Default::default()
	};
	hear.peer.set(setup).unwrap();
}

fn judge(node: Option<u64>, peer: Option<u64>, path: impl IntoIterator<Item = u64>) -> (&'static str, Option<usize>) {
	let told = Told::default();
	let mut hear = hear(node, &told);
	declare(&hear, peer);
	hear.path(RelayPath(relays(path)));
	let verdict = match hear.poll(&kio::Waiter::noop()) {
		Poll::Pending => "pending",
		Poll::Ready(Ok(Ok(()))) => "taken",
		Poll::Ready(Ok(Err(Looped))) => "looped",
		Poll::Ready(Err(_)) => "violation",
	};
	let said = Via::copy(told).read(&kio::Waiter::noop());
	(verdict, said.map(|relays| relays.len()))
}

#[test]
fn a_path_is_judged_by_both_ends() {
	let hops = MAX_HOPS as u64;
	// Long enough to leave this relay no room, and one short of it, ending with relay 1.
	let full = || (100..99 + hops).chain([1]);
	let short = || (100..98 + hops).chain([1]);
	assert_eq!(judge(Some(9), Some(1), [1]), ("taken", Some(1)));
	assert_eq!(judge(Some(9), Some(1), short()), ("taken", Some(MAX_HOPS - 1)));
	assert_eq!(judge(Some(9), Some(1), full()), ("looped", None));
	assert_eq!(judge(Some(9), Some(1), [9, 1]), ("looped", None));
	assert_eq!(
		judge(Some(9), Some(1), [1, 2]),
		("violation", None),
		"not from its sender"
	);
	assert_eq!(judge(Some(9), None, [1]), ("violation", None), "its sender is no relay");
	assert_eq!(judge(None, Some(1), [1]), ("violation", None), "its reader is no relay");
}

/// A stream may answer before its peer's SETUP lands.
#[test]
fn a_path_waits_for_its_senders_setup() {
	let told = Told::default();
	let mut hear = hear(Some(9), &told);
	hear.path(RelayPath(relays([1])));
	assert!(hear.poll(&kio::Waiter::noop()).is_pending());
	declare(&hear, Some(1));
	assert!(matches!(hear.poll(&kio::Waiter::noop()), Poll::Ready(Ok(Ok(())))));
	assert_eq!(told_now(&told), Some(relays([1])));
}

fn told_now(told: &Told) -> Option<crate::model::via::Relays> {
	Via::copy(told.clone()).read(&kio::Waiter::noop())
}

/// Each stream speaks for the copy until it ends, the last to speak first.
#[test]
fn a_copy_comes_through_what_its_last_stream_said() {
	let told = Told::default();
	let [a, b] = [told.stream(), told.stream()];
	assert_eq!(told_now(&told), None);
	a.say(relays([1]));
	b.say(relays([2, 1]));
	assert_eq!(told_now(&told), Some(relays([2, 1])));
	a.say(relays([3, 1]));
	assert_eq!(told_now(&told), Some(relays([3, 1])));
	drop(a);
	assert_eq!(told_now(&told), Some(relays([2, 1])));
	drop(b);
	assert_eq!(told_now(&told), None);
}
