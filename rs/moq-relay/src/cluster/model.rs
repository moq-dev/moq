//! Replay two sessions under one signed root while a sibling tenant stays live.
//! Keep the handles out of the search key: a cloned guard would keep a route alive
//! on another branch.

#[cfg(feature = "test-support")]
mod handoff;

use super::{Cluster, Options};
use crate::{Size, auth, cache, session};
use futures_util::FutureExt;
use klaw::{Disabled, Explore, Machine};
use moq_auth::{Algorithm, Claims, Key, KeySet, Prefix, Prefixes, Request, Token, Transport, lease, serve};
use moq_net::frame::Frame;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Event {
	Open(usize),
	Close(usize),
}

use Event::*;

#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
struct Tenants(Vec<Event>);

impl Tenants {
	fn live(&self, i: usize) -> bool {
		self.0.contains(&Open(i)) && !self.0.contains(&Close(i))
	}

	fn replay(&self) {
		let key = Key::generate(Algorithm::HS256, Some("issuer".parse().unwrap())).unwrap();
		let mut policy = serve::Policy::default();
		policy.keys = Some(serve::Keys::Loaded(KeySet::new([key.clone()]).unwrap().into()));
		policy.limits.token = Some(1);
		policy.limits.remote = Some(1);
		policy.expires = Some(Duration::from_secs(60));
		policy.revalidate = Some(Duration::from_secs(1));
		let server = serve::Server::new(policy).unwrap();
		// Loaded keys and the session table answer synchronously.
		let answer = |request: &Request| server.answer(request).now_or_never().unwrap();
		let end = |mut request: Request| {
			request.event = moq_auth::Event::End {
				auth: None,
				reason: lease::Reason::Dropped,
				duration: Duration::ZERO,
				bytes: Default::default(),
			};
			assert!(answer(&request).unwrap().is_none());
		};
		let cache = cache::Config {
			capacity: Some(Size::from(1024)),
			headroom: Some(Size::NONE),
			pins: Some(Size::from(0)),
			..Default::default()
		}
		.init()
		.unwrap();
		let pool = cache.pool.clone();
		let mut options = Options::default().with_cache(cache);
		options.client.announces = 1;
		let (cluster, _driver) = Cluster::new(options).unwrap();
		let registry = session::Registry::new();
		let both = moq_auth::Grant::new(Prefixes::all(), Prefixes::all());
		let reader = |root| {
			cluster
				.subscriber(&auth::Granted::new(root, &both).unwrap())
				.unwrap()
				.consume()
		};
		let tenant = reader("room");
		let sibling = reader("room2");
		let other = cluster.publisher(&auth::Granted::new("room2", &both).unwrap()).unwrap();
		let _other = other.route("other", Default::default()).unwrap();
		let mut held = [None, None];
		for &event in &self.0 {
			match event {
				Open(i) => {
					let mut request = Request::new("relay", Transport::Quic, "/room");
					request.remote = Some(([192, 0, 2, i as u8 + 1], 1234).into());
					let claims = Claims::default()
						.with_root("room")
						.with_publish([Prefix::all()])
						.with_expires(kio::clock::wall() + Duration::from_secs(30 + i as u64));
					request.token = Some(Token::new(Token::OUT_OF_BAND, key.sign(&claims).unwrap()));
					let grant = answer(&request).unwrap().unwrap();
					assert_eq!(grant.expires, claims.expires);
					// Each refusal differs from the successful control in just one key.
					let mut probe = Request::new("relay", Transport::Quic, "/room");
					let fresh = Some(([192, 0, 2, 3], 1234).into());
					probe.remote = fresh;
					probe.token = request.token.clone();
					assert!(answer(&probe).is_err(), "reused token");
					let other = claims.with_expires(kio::clock::wall() + Duration::from_secs(40));
					probe.token = Some(Token::new(Token::OUT_OF_BAND, key.sign(&other).unwrap()));
					probe.remote = request.remote;
					assert!(answer(&probe).is_err(), "reused address");
					probe.remote = fresh;
					assert!(answer(&probe).unwrap().is_some());
					end(probe);
					let lease = auth::Lease::new(&request.path, lease::Consumer::fixed(grant)).unwrap();
					let admitted = cluster.scope_fixed(lease, &request).unwrap();
					assert!(admitted.subscriber.is_none());
					assert_eq!(admitted.limits.announces, 1);
					let route = admitted
						.publisher
						.as_ref()
						.unwrap()
						.route(i.to_string(), Default::default())
						.unwrap();
					let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
					let track = route.broadcast().create_track("media", info).unwrap();
					track
						.append_group(Frame::new(moq_net::Timestamp::ZERO, &[0u8; 1024][..]))
						.unwrap()
						.finish()
						.unwrap();
					let registration = registry.register(request.clone());
					held[i] = Some((request, registration, admitted, route, track));
				}
				Close(i) => {
					let (request, ..) = held[i].take().unwrap();
					end(request);
				}
			}
		}

		let visible = |origin: &moq_net::origin::Consumer| {
			let mut routes = origin.routes();
			let mut paths: Vec<_> = std::iter::from_fn(|| routes.try_next())
				.map(|e| e.announce.prefix.to_string())
				.collect();
			paths.sort();
			paths
		};
		let expected: Vec<_> = (0..2).filter(|&i| self.live(i)).map(|i| i.to_string()).collect();
		assert_eq!(visible(&tenant), expected);
		assert_eq!(visible(&sibling), ["other"]);
		assert_eq!(registry.list(&Default::default()).len(), expected.len());
		// A target is not a quota. Both live edges can be held at once.
		if expected.len() == 2 {
			assert!(pool.pinned() >= 2048);
			assert!(pool.used() > pool.capacity().unwrap());
		}
	}
}

impl Machine for Tenants {
	type Event = Event;
	type Output = ();

	fn step(&mut self, event: Event, _: &mut Vec<()>) -> Result<(), Disabled> {
		if self.0.contains(&event) || matches!(event, Close(i) if !self.live(i)) {
			return Err(Disabled);
		}
		self.0.push(event);
		self.replay();
		Ok(())
	}
}

impl Explore for Tenants {
	fn events(&self, out: &mut Vec<Event>) {
		out.extend([Open(0), Open(1), Close(0), Close(1)]);
	}

	fn quiet(&self) -> Result<(), &'static str> {
		(self.0.len() == 4).then_some(()).ok_or("session stranded")
	}
}

#[kio::test]
async fn session_limits_do_not_add_up_to_a_tenant_limit() {
	let check = || klaw::checker(Tenants::default()).exact();
	check().check().unwrap();
	assert!(check().find(|s, _| s.live(0) && s.live(1)).unwrap().is_some());
	assert!(check().find(|s, _| s.0.len() == 4).unwrap().is_some());
}
