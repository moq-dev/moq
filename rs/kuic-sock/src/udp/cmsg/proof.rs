use super::*;
use std::net::IpAddr;

fn header(buf: &mut Aligned<[u8; LEN]>, len: usize) -> libc::msghdr {
	// SAFETY: zero is valid for the unused fields of msghdr.
	let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
	hdr.msg_control = buf.0.as_mut_ptr().cast();
	hdr.msg_controllen = len;
	hdr
}

#[kani::proof]
#[kani::unwind(8)] // At most seven 16-byte headers in 120 bytes, plus the terminating check.
fn walk() {
	let mut buf = Aligned(kani::any());
	let len: usize = kani::any();
	kani::assume(len <= LEN);
	let hdr = header(&mut buf, len);
	let base = hdr.msg_control.cast::<u8>();
	let mut consumed = 0;
	// SAFETY: the aligned, initialized buffer stays alive throughout the walk.
	for msg in unsafe { Iter::new(&hdr) } {
		// SAFETY: both pointers are into the same control allocation.
		let offset = unsafe { msg.ptr.as_ptr().cast::<u8>().offset_from_unsigned(base) };
		assert!(offset >= consumed);
		assert!(offset % align_of::<libc::cmsghdr>() == 0);
		assert!(msg.len() >= size_of::<libc::cmsghdr>());
		consumed = offset + msg.len();
		assert!(consumed <= len);
		check::<u8>(&msg);
		check::<c_int>(&msg);
		check::<libc::in_pktinfo>(&msg);
		check::<libc::in6_pktinfo>(&msg);
		check::<libc::timespec>(&msg);
	}
}

fn check<T: Copy>(msg: &CMsg<'_, libc::cmsghdr>) {
	// SAFETY: all Linux receive payloads exercised here accept every bit pattern.
	let value = unsafe { msg.decode::<T>() };
	assert!(value.is_some() == (msg.len() >= size_of::<libc::cmsghdr>() + size_of::<T>()));
}

#[kani::proof]
fn encode() {
	let mut buf = Aligned([0; LEN]);
	let mut hdr = header(&mut buf, LEN);
	let ecn: Option<c_int> = kani::any();
	let (level, ty) = if kani::any() {
		(libc::IPPROTO_IP, libc::IP_TOS)
	} else {
		(libc::IPPROTO_IPV6, libc::IPV6_TCLASS)
	};
	let segment: Option<u16> = kani::any();
	let source: Option<IpAddr> = kani::any::<bool>().then(|| {
		if kani::any() {
			IpAddr::from(kani::any::<[u8; 4]>())
		} else {
			IpAddr::from(kani::any::<[u8; 16]>())
		}
	});

	// SAFETY: hdr borrows the entire aligned, writable buffer until finish.
	let mut encoder = unsafe { Encoder::new(&mut hdr) };
	if let Some(bits) = ecn {
		encoder.push(level, ty, bits);
	}
	if let Some(size) = segment {
		encoder.push(libc::SOL_UDP, libc::UDP_SEGMENT, size);
	}
	match source {
		Some(IpAddr::V4(ip)) => encoder.push(
			libc::IPPROTO_IP,
			libc::IP_PKTINFO,
			libc::in_pktinfo {
				ipi_ifindex: 0,
				ipi_spec_dst: libc::in_addr {
					s_addr: u32::from_ne_bytes(ip.octets()),
				},
				ipi_addr: libc::in_addr { s_addr: 0 },
			},
		),
		Some(IpAddr::V6(ip)) => encoder.push(
			libc::IPPROTO_IPV6,
			libc::IPV6_PKTINFO,
			libc::in6_pktinfo {
				ipi6_ifindex: 0,
				ipi6_addr: libc::in6_addr { s6_addr: ip.octets() },
			},
		),
		None => {}
	}
	encoder.finish();
	assert!(hdr.msg_controllen <= LEN);
	// SAFETY: the initialized control buffer remains live and unmodified.
	let mut iter = unsafe { Iter::new(&hdr) };
	if let Some(bits) = ecn {
		assert!(next::<c_int>(&mut iter, level, ty) == bits);
	}
	if let Some(size) = segment {
		assert!(next::<u16>(&mut iter, libc::SOL_UDP, libc::UDP_SEGMENT) == size);
	}
	match source {
		Some(IpAddr::V4(ip)) => {
			let info = next::<libc::in_pktinfo>(&mut iter, libc::IPPROTO_IP, libc::IP_PKTINFO);
			assert!(info.ipi_spec_dst.s_addr.to_ne_bytes() == ip.octets());
			assert!(info.ipi_ifindex == 0 && info.ipi_addr.s_addr == 0);
		}
		Some(IpAddr::V6(ip)) => {
			let info = next::<libc::in6_pktinfo>(&mut iter, libc::IPPROTO_IPV6, libc::IPV6_PKTINFO);
			assert!(info.ipi6_addr.s6_addr == ip.octets());
			assert!(info.ipi6_ifindex == 0);
		}
		None => {}
	}
	assert!(iter.next().is_none());
}

fn next<T: Copy>(iter: &mut Iter<'_, libc::msghdr>, level: c_int, ty: c_int) -> T {
	let msg = iter.next().unwrap();
	assert!(msg.cmsg_level == level && msg.cmsg_type == ty);
	assert!(msg.len() == size_of::<libc::cmsghdr>() + size_of::<T>());
	// SAFETY: the payload types above accept every bit pattern.
	unsafe { msg.decode::<T>() }.unwrap()
}
