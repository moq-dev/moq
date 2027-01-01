//! Whatever a relay does for a frame, or for a group that a subscription brings, it does without the lock of the origin, which all of
//! its sessions share.

mod net;

use moq_host::Got;
use net::Net;

#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_frame_needs_no_lock_of_the_origin() {
	let mut failed = Vec::new();
	for (up, down) in net::few(net::pairs()) {
		let locked = [false, true].map(|is_deflated| locked(up, down, is_deflated));
		if locked.concat().len() > 0 {
			failed.push((up, down, locked));
		}
	}
	assert!(failed.is_empty(), "from, to, and why: {failed:?}");
}

/// How often the relay and the viewer take it, once a subscription has begun.
fn locked(up: u64, down: u64, is_deflated: bool) -> Vec<&'static str> {
	let mut net = Net::new(3);
	net.link(0, 1, up, false);
	net.link(2, 1, down, false);
	net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
	let track = net.nodes[0].create("room", "cam", "video", is_deflated);
	net.run();
	let reader = net.nodes[2].subscribe("room", "video");
	net.run();
	let mut had = Vec::new();
	let mut before = [0, 0];
	// One after the other, so that nobody has to ask what is between them.
	for key in 0..8 {
		if key == 4 {
			before = [1, 2].map(|at| net.nodes[at].locked.len());
		}
		let mut deflater = net::Deflater::new();
		for index in 0..4 {
			let frame = [key as u8, index as u8];
			let (bytes, size) = if is_deflated { (deflater.next(&frame), Some(2)) } else { (frame.to_vec(), None) };
			net.nodes[0].append_at(track, key, index, key, &bytes, size);
			net.run();
		}
		net.nodes[0].end(track, key);
		net.run();
		loop {
			match net.nodes[2].poll(reader) {
				Got::Group { key, .. } => had.push((key, net.nodes[2].frames(reader, key).0.len())),
				Got::Pending => break,
				_ => {}
			}
		}
	}
	assert_eq!(had, (0..8).map(|key| (key, 4)).collect::<Vec<_>>(), "from {up} to {down}");
	let mut locked = net.nodes[1].locked.split_off(before[0]);
	locked.extend(net.nodes[2].locked.split_off(before[1]));
	net.nodes[2].unsubscribe(reader);
	net.run();
	for (at, node) in net.nodes.iter_mut().enumerate() {
		assert!(node.close(), "node {at} leaks");
	}
	locked
}
