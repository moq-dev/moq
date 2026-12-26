use super::*;

const CHECK: &[u8] = &[
	0x00, 0x01, 0x00, 0x08, 0x21, 0x12, 0xa4, 0x42, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, // header
	0x00, 0x06, 0x00, 0x03, b'a', b':', b'b', 0, // USERNAME
];
const QUERY: &[u8] = &[
	0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
];

fn remote(port: u16) -> SocketAddr {
	SocketAddr::from(([192, 0, 2, 1], port))
}

/// Split `batches`, each one GRO batch of equal-stride segments from one source,
/// and return what the endpoint would read.
fn receive(listener: &Listener, batches: &[(SocketAddr, &[&[u8]])]) -> Vec<(SocketAddr, usize, Vec<u8>)> {
	let mut storage = vec![[0u8; 1024]; batches.len()];
	let mut metas = vec![RecvMeta::default(); batches.len()];
	for ((buf, meta), (addr, segments)) in storage.iter_mut().zip(&mut metas).zip(batches) {
		let stride = segments[0].len();
		let mut len = 0;
		for segment in *segments {
			buf[len..len + segment.len()].copy_from_slice(segment);
			len += stride;
		}
		len -= stride - segments.last().unwrap().len();
		meta.addr = *addr;
		meta.len = len;
		meta.stride = stride;
	}
	let mut bufs: Vec<_> = storage.iter_mut().map(|buf| IoSliceMut::new(buf)).collect();
	let kept = split(listener, &mut bufs, &mut metas, batches.len());
	metas[..kept]
		.iter()
		.zip(&bufs)
		.map(|(meta, buf)| (meta.addr, meta.stride, buf[..meta.len].to_vec()))
		.collect()
}

fn drain(feed: &WebRtc) -> Vec<(SocketAddr, Vec<u8>)> {
	std::iter::from_fn(|| match feed.poll_recv(&kio::Waiter::noop()) {
		Poll::Ready(Some(datagram)) => Some((datagram.remote, datagram.data.to_vec())),
		_ => None,
	})
	.collect()
}

#[test]
fn each_class_reaches_its_stack() {
	let demux = Demux::default();
	let feed = demux.webrtc();
	let kept = receive(
		&Listener::new(&demux),
		&[
			(remote(1), &[&[0x40, 1]]),
			(remote(2), &[CHECK]),
			(remote(3), &[&[0x16, 0xfe, 0xfd]]),
			(remote(4), &[&[0x80, 0x00]]),
			(remote(5), &[&[0xc0, 5]]),
			(remote(6), &[QUERY]),
			(remote(7), &[&[5]]),
		],
	);

	// QUIC compacts to the front; the diverted batches leave no gap.
	assert_eq!(kept, [(remote(1), 2, vec![0x40, 1]), (remote(5), 2, vec![0xc0, 5])]);
	assert_eq!(
		drain(&feed),
		[
			(remote(2), CHECK.to_vec()),
			(remote(3), vec![0x16, 0xfe, 0xfd]),
			(remote(4), vec![0x80, 0x00]),
		]
	);
	assert_eq!(demux.counters().get(Discard::Stun), 1);
	assert_eq!(demux.counters().get(Discard::Unknown), 1);
}

#[test]
fn a_mixed_batch_keeps_its_stride() {
	let demux = Demux::default();
	let feed = demux.webrtc();
	let kept = receive(
		&Listener::new(&demux),
		&[(remote(1), &[&[0x40, 1, 1], &[0x80, 2, 2], &[0x41, 3, 3], &[0x42, 4]])],
	);

	assert_eq!(kept, [(remote(1), 3, vec![0x40, 1, 1, 0x41, 3, 3, 0x42, 4])]);
	assert_eq!(drain(&feed), [(remote(1), vec![0x80, 2, 2])]);
}
