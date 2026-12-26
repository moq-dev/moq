//! The shaper's kernel sockets: sized like the relay's, and asked what they dropped.

use std::{io, net::SocketAddr};

use tokio::net::UdpSocket;

/// Bind `addr` with the relay's socket buffers.
pub async fn bind(addr: SocketAddr) -> io::Result<UdpSocket> {
	let socket = kuic_sock::bind::udp(kuic_sock::bind::Udp::new(addr))?;
	socket.set_nonblocking(true)?;
	UdpSocket::from_std(socket)
}

/// How many datagrams the kernel has dropped at `socket` (`sk_drops`), or `None` if it
/// does not say.
#[cfg(target_os = "linux")]
pub fn drops(socket: &UdpSocket) -> Option<u64> {
	use std::os::fd::AsRawFd;

	// `SO_MEMINFO` fills an array of these slots (linux/sock_diag.h).
	const SK_MEMINFO_DROPS: usize = 8;
	const SK_MEMINFO_VARS: usize = 9;

	let mut mem = [0u32; SK_MEMINFO_VARS];
	let mut len = size_of_val(&mem) as libc::socklen_t;
	// SAFETY: `socket` keeps the descriptor open, and `mem` is writable for `len` bytes,
	// which the kernel truncates to.
	let res = unsafe {
		libc::getsockopt(
			socket.as_raw_fd(),
			libc::SOL_SOCKET,
			libc::SO_MEMINFO,
			mem.as_mut_ptr().cast(),
			&mut len,
		)
	};
	(res == 0 && len as usize == size_of_val(&mem)).then(|| mem[SK_MEMINFO_DROPS].into())
}

#[cfg(not(target_os = "linux"))]
pub fn drops(_socket: &UdpSocket) -> Option<u64> {
	None
}
