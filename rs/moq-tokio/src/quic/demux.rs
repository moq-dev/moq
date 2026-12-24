//! One UDP port shared by QUIC, the WebRTC media path, and SRT.
//!
//! A QUIC listener's socket classifies every datagram it reads with
//! [`kuic_sock::demux`]: QUIC stays on the endpoint, ICE, DTLS, and RTP
//! are diverted to a [`WebRtc`] feed that an embedder hands to its WebRTC stack,
//! and SRT handshakes and pinned SRT sessions to an [`Srt`] feed for its SRT listener.
//! Anything else is dropped and counted. The split runs inline in the endpoint's
//! receive, so a QUIC datagram is never copied or handed across tasks.

use std::{
	io::{self, IoSliceMut},
	net::SocketAddr,
	task::{Context, Poll},
};

use kuic_sock::{demux::Listener, udp::RecvMeta};

pub use kuic_sock::{
	demux::{Counters, Datagram, Demux, Discard, Pin, Srt, WebRtc},
	udp::Transmit,
};

use super::driver::{
	Payload, Slot,
	endpoint::{AsyncUdpSocket, Endpoint},
};

/// Run `listener`'s split on `socket`, leaving only QUIC for the endpoint that reads it.
pub(crate) fn wrap(listener: Listener, socket: Box<dyn AsyncUdpSocket>) -> Box<dyn AsyncUdpSocket> {
	Box::new(Split {
		inner: socket,
		listener,
	})
}

/// Answer through `endpoint`'s socket, one `listener` [`wrap`]ped.
///
/// Only its slot is kept, which the endpoint empties when it releases the port.
pub(crate) fn attach(listener: &Listener, endpoint: &Endpoint) {
	listener.attach(endpoint.inner.slot.clone(), endpoint.local_addr(), None);
}

impl kuic_sock::demux::Socket for Slot {
	fn poll_send(&self, waiter: &kio::Waiter, transmit: &Transmit<'_>) -> Poll<io::Result<()>> {
		self.poll_send(transmit, Payload::Data, &mut waiter.context())
	}

	fn is_released(&self) -> bool {
		self.is_released()
	}
}

/// A listening socket that runs its [`Listener`] on every receive.
#[derive(Debug)]
struct Split {
	inner: Box<dyn AsyncUdpSocket>,
	listener: Listener,
}

impl AsyncUdpSocket for Split {
	fn poll_recv(
		&self,
		cx: &mut Context<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> Poll<io::Result<usize>> {
		self.inner
			.poll_recv(cx, bufs, meta)
			.map_ok(|received| split(&self.listener, bufs, meta, received))
	}

	fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
		self.inner.try_send(transmit)
	}

	fn poll_writable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		self.inner.poll_writable(cx)
	}

	fn local_addr(&self) -> io::Result<SocketAddr> {
		self.inner.local_addr()
	}

	fn max_receive_segments(&self) -> usize {
		self.inner.max_receive_segments()
	}

	fn max_transmit_segments(&self) -> usize {
		self.inner.max_transmit_segments()
	}

	fn may_fragment(&self) -> bool {
		self.inner.may_fragment()
	}
}

/// Route the `received` batches in `bufs` and `metas`, keeping only QUIC.
///
/// QUIC segments are compacted to the front of each batch and the batches
/// emptied by the split are removed, so the endpoint reads the first
/// returned-count entries as usual. That count may be zero.
fn split(listener: &Listener, bufs: &mut [IoSliceMut<'_>], metas: &mut [RecvMeta], received: usize) -> usize {
	let mut kept = 0;
	for i in 0..received {
		let mut meta = metas[i];
		meta.len = split_batch(listener, &mut bufs[i][..meta.len], &meta);
		if meta.len == 0 {
			continue;
		}
		if kept != i {
			let (head, tail) = bufs.split_at_mut(i);
			head[kept][..meta.len].copy_from_slice(&tail[0][..meta.len]);
		}
		metas[kept] = meta;
		kept += 1;
	}
	kept
}

/// Route each `meta.stride` segment of one batch, returning the length of the
/// QUIC segments left at its front.
///
/// Only the last segment of a batch may be short, and the QUIC ones keep their
/// order, so the compacted batch keeps the same stride.
fn split_batch(listener: &Listener, buf: &mut [u8], meta: &RecvMeta) -> usize {
	let mut kept = 0;
	let mut start = 0;
	while start < buf.len() {
		let end = buf.len().min(start + meta.stride.max(1));
		if !listener.divert(meta.addr, meta.dst_ip, &buf[start..end]) {
			buf.copy_within(start..end, kept);
			kept += end - start;
		}
		start = end;
	}
	kept
}

#[cfg(test)]
mod test;
