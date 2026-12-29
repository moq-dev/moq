//! A link over a transport that splits writes and refuses oversized datagrams, as QUIC does and
//! the in-memory one does not.

use std::task::{Poll, ready};

use bytes::Bytes;
use kixel_net::{
	clock::Instant,
	link::{self, Accept, Driver, Error, Limits, Service},
	rate::Rate,
	transport::{
		Address, memory,
		poll::{SendOptions, SendStream, Session, Ungrouped},
	},
};

use crate::link::support::{World, edge, noop};

/// Bytes a session's streams may still write between them, `None` without limit.
type Credit = kio::Shared<Option<usize>>;

struct Strict {
	inner: memory::Session,
	credit: Credit,
}

impl Strict {
	fn stream(&self, inner: memory::SendStream) -> StrictSend {
		let credit = self.credit.clone();
		StrictSend { inner, credit }
	}
}

struct StrictSend {
	inner: memory::SendStream,
	credit: Credit,
}

impl Session for Strict {
	type SendStream = StrictSend;
	type RecvStream = memory::RecvStream;
	type Error = memory::Error;

	fn poll_accept_uni(&self, waiter: &kio::Waiter) -> Poll<Result<memory::RecvStream, memory::Error>> {
		self.inner.poll_accept_uni(waiter)
	}

	fn poll_accept_bi(&self, waiter: &kio::Waiter) -> Poll<Result<(StrictSend, memory::RecvStream), memory::Error>> {
		let (send, recv) = ready!(self.inner.poll_accept_bi(waiter))?;
		Poll::Ready(Ok((self.stream(send), recv)))
	}

	fn poll_open_uni(
		&self,
		waiter: &kio::Waiter,
		options: SendOptions<'_, Ungrouped>,
	) -> Poll<Result<StrictSend, memory::Error>> {
		let send = ready!(self.inner.poll_open_uni(waiter, options))?;
		Poll::Ready(Ok(self.stream(send)))
	}

	fn poll_open_bi(
		&self,
		waiter: &kio::Waiter,
		options: SendOptions<'_, Ungrouped>,
	) -> Poll<Result<(StrictSend, memory::RecvStream), memory::Error>> {
		let (send, recv) = ready!(self.inner.poll_open_bi(waiter, options))?;
		Poll::Ready(Ok((self.stream(send), recv)))
	}

	fn send_group(&self, priority: i64) -> Option<Ungrouped> {
		self.inner.send_group(priority)
	}

	fn send_datagram_buf(
		&self,
		payload: &mut dyn bytes::Buf,
		options: SendOptions<'_, Ungrouped>,
	) -> Result<(), memory::Error> {
		match payload.remaining() > self.max_datagram_size() {
			true => Err(memory::Error::Closed),
			false => self.inner.send_datagram_buf(payload, options),
		}
	}

	fn poll_recv_datagram(&self, waiter: &kio::Waiter) -> Poll<Result<Bytes, memory::Error>> {
		self.inner.poll_recv_datagram(waiter)
	}

	fn max_datagram_size(&self) -> usize {
		self.inner.max_datagram_size()
	}

	fn protocol(&self) -> Option<&str> {
		self.inner.protocol()
	}

	fn address(&self) -> Address {
		self.inner.address()
	}

	fn close(&self, code: u32, reason: &str) {
		self.inner.close(code, reason);
	}

	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<memory::Error> {
		self.inner.poll_closed(waiter)
	}
}

impl SendStream for StrictSend {
	type Error = memory::Error;
	type Group = Ungrouped;
	type Offset = u64;

	fn offset(&self) -> u64 {
		self.inner.offset()
	}

	fn poll_write(&mut self, waiter: &kio::Waiter, buf: &[u8]) -> Poll<Result<usize, memory::Error>> {
		let mut credit = ready!(self.credit.poll(waiter, |credit| match **credit {
			Some(0) => Poll::Pending,
			_ => Poll::Ready(()),
		}));
		let room = credit.map_or(buf.len(), |credit| credit.min(buf.len()));
		let written = ready!(self.inner.poll_write(waiter, &buf[..room]))?;
		if let Some(credit) = &mut *credit {
			*credit -= written;
		}
		Poll::Ready(Ok(written))
	}

	fn set_priority(&mut self, priority: i64) {
		self.inner.set_priority(priority);
	}

	fn set_group(&mut self, group: &Ungrouped) {
		self.inner.set_group(group);
	}

	fn finish(&mut self) -> Result<(), memory::Error> {
		self.inner.finish()
	}

	fn reset(&mut self, code: u32) {
		self.inner.reset(code);
	}

	fn reset_at(&mut self, offset: &u64, code: u32) {
		self.inner.reset_at(offset, code);
	}

	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<(), memory::Error>> {
		self.inner.poll_closed(waiter)
	}
}

/// Poll both ends until whatever one said has crossed.
fn settle(drivers: &mut [Driver<Strict>; 2], now: Instant) -> Result<(), Error> {
	for _ in 0..8 {
		for driver in drivers.iter_mut() {
			driver.poll(now, &noop())?;
		}
	}
	Ok(())
}

/// Neither a message cut short nor a datagram too large costs the link, even one that allows the
/// peer no further credentials.
#[test]
fn link_survives_partial_control_writes_and_strict_datagram_limits() {
	let mut world = World::new();
	let now = world.now();
	let mut limits = Limits::default();
	limits.credentials = 0;
	let [client, server] = [(); 2].map(|()| edge(&mut world, &[Service::Datagram]).with_limits(limits));
	let (near, far) = memory::pair(memory::Config::default());
	let credit = Credit::default();
	let strict = |inner| Strict {
		inner,
		credit: credit.clone(),
	};
	let (client, driver) = link::connect(strict(near), client, now).unwrap();
	let Poll::Ready(Ok(request)) = Accept::new(strict(far)).poll_request(&noop()) else {
		panic!("the SETUP arrived");
	};
	let (server, other) = request.ok(server, now).unwrap();
	let mut drivers = [driver, other];
	settle(&mut drivers, now).unwrap();

	// The type, the length, and no more.
	*credit.lock() = Some(2);
	client.probe(Some(Rate::from_bps(1_000_000)));
	settle(&mut drivers, now).unwrap();
	assert_eq!(*credit.read(), Some(0));
	client.probe(None);
	settle(&mut drivers, now).unwrap();
	*credit.lock() = None;
	settle(&mut drivers, now).unwrap();

	let [near, far] = [&client, &server].map(|link| link.service(Service::Datagram).unwrap());
	let most = near.max_datagram_size();
	near.send_datagram(Service::Datagram.id(), &vec![0; most + 1]).unwrap();
	near.send_datagram(Service::Datagram.id(), &vec![1; most]).unwrap();
	settle(&mut drivers, now).unwrap();
	let Poll::Ready(Ok((_, payload))) = far.poll_recv_datagram(&noop()) else {
		panic!("the one that fits arrives");
	};
	assert_eq!(payload, vec![1; most]);
	assert!(far.poll_recv_datagram(&noop()).is_pending());
}
