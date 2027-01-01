//! What the host tells the newer sessions about their transport, and about the link that they are on.

mod net;

use std::collections::BTreeMap;

use moq_host::{End, Got, Out, Since};
use net::raw::Raw;
use net::{KIXEL, Net};

fn close(mut net: Net) {
	for (at, node) in net.nodes.iter_mut().enumerate() {
		assert!(node.close(), "node {at} leaks");
	}
}

/// A relay whose link lists no service with routes that say whether they reach is never told so. What it asks for without a way ends at
/// once, as it couldn't hear that there is one again.
#[test]
fn a_relay_that_lists_nothing_is_never_told_of_reach() {
	for lists in [false, true] {
		// A relay that has the broadcast and no way to it, one that asks it, another one behind that, and a viewer.
		let mut net = Net::new(4);
		net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
		net.lists_reach = lists;
		let link = net.link(2, 1, KIXEL, true);
		let mut raw = Raw::new(&mut net, 1, 0, KIXEL, true);
		net.link(3, 2, 8, false);
		net.told.insert(link, Vec::new());
		net.tapped.insert(link, Vec::new());
		net.run();
		let reader = net.nodes[3].subscribe("room", "video");
		net.run();
		raw.is_unroutable(&mut net);
		net.run();
		let reaches = net.told[&link].iter().filter(|it| **it == "Reach").count();
		assert_eq!(reaches > 0, lists, "{:?}", net.told[&link]);
		// The first one asks for the second one, and has to say how that went.
		let is_refused = net.tapped[&link].iter().any(|(node, out)| matches!(out, Out::Reset { .. } if *node == 2));
		assert_eq!(is_refused, !lists);
		net.nodes[3].unsubscribe(reader);
		net.run();
		close(net);
	}
}

/// A transport that leaves room for few streams at once gets no more than that, and all groups in the end.
#[test]
fn groups_wait_for_streams() {
	for version in [8, KIXEL] {
		if cfg!(miri) && version != 8 {
			continue;
		}
		let mut net = Net::new(3);
		net.link(0, 1, 7, false);
		let down = net.link(2, 1, version, false);
		net.tapped.insert(down, Vec::new());
		net.nodes[1].limit(down, 4);
		let track = net.nodes[0].publish("room", "cam", "video");
		net.run();
		let reader = net.nodes[2].subscribe_from("room", "video", Since::Live { max_delay: None }, End::None);
		net.run();
		// It starts with whatever comes first now.
		assert_eq!(net.nodes[2].poll(reader), Got::Pending);
		// Nothing of what is sent has got there yet.
		net.stalled.insert(down);
		for key in 0..5 {
			net.nodes[0].write(track, key, &[b"one"]);
			net.run();
		}
		let opened = |net: &Net| {
			let mut streams = BTreeMap::new();
			for (node, out) in &net.tapped[&down] {
				if let (2, Out::Write { stream, .. }) = (*node, out) {
					if stream % 4 == 2 {
						*streams.entry(*stream).or_insert(0) += 1;
					}
				}
			}
			streams.len()
		};
		let before = opened(&net);
		// Its setup and its announcements have one each for good.
		assert!((1..=3).contains(&before), "{before} streams of {version}");
		net.stalled.remove(&down);
		net.run();
		for _ in 0..5 {
			net.wait(1_000_000_000);
		}
		let mut had = Vec::new();
		loop {
			match net.nodes[2].poll(reader) {
				Got::Group { key, .. } => had.push(key),
				Got::Dropped { .. } => {}
				Got::Pending => break,
				got => panic!("{got:?}"),
			}
		}
		assert_eq!(had, [0, 1, 2, 3, 4], "version {version}");
		close(net);
	}
}
