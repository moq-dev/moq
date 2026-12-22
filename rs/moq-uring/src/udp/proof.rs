use super::*;

#[kani::proof]
#[kani::unwind(8)] // Seven minimum-sized headers and the terminating check.
fn receive() {
	let bytes: [u8; CONTROL_LEN] = kani::any();
	let len: usize = kani::any();
	kani::assume(len <= CONTROL_LEN);
	RecvMeta::parse(&bytes[..len]);
}

fn ip() -> IpAddr {
	if kani::any() {
		IpAddr::from(kani::any::<[u8; 4]>())
	} else {
		IpAddr::from(kani::any::<[u8; 16]>())
	}
}

#[kani::proof]
fn send() {
	let one = SendOne {
		to: SocketAddr::new(ip(), kani::any()),
		ecn: Ecn::from_bits(kani::any()),
		src_ip: kani::any::<bool>().then(ip),
		segment: kani::any(),
		resent: false,
		payload: Payload::Data,
	};
	let mut hdr = SendHdr::zeroed();
	encode_control(&mut hdr, &one);
	assert!(hdr.hdr.msg_controllen <= hdr.control.0.len());
	assert!(hdr.hdr.msg_control.is_null() == (hdr.hdr.msg_controllen == 0));
}
