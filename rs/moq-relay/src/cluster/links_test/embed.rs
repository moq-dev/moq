//! What an application embedding a relay opens and takes for itself, by [`Cluster::kixel`].

use moq_net::{
	link::push::{self, Offer, Tune},
	track,
};

use super::*;
use crate::kixel::{Flows, Kixel, Push, Tunnels};

/// The same calls over each of the three services.
trait Service {
	type Claimed;
	type Opened;
	type Taken;

	/// Claim `prefix` as `identity`, or say why not.
	fn claim(&self, prefix: &str, identity: &str) -> Result<Self::Claimed, String>;

	/// Open one to `at`, whose own metadata is `inside`.
	async fn open(&self, at: &str, inside: Metadata, said: Option<Metadata>) -> Result<Self::Opened, Failure>;

	/// Take the next, with the path it was opened to and what is said of who did.
	async fn take(claimed: &Self::Claimed) -> (Self::Taken, Path, Metadata);

	/// Whether the acceptor took it, once it answers.
	async fn answer(opened: &mut Self::Opened) -> Result<(), Failure>;

	/// How one that was taken ended, once it does, at the end that opened it.
	async fn ended(opened: Self::Opened) -> Failure;
}

#[derive(Debug, PartialEq, Eq)]
enum Failure {
	Refused(u32),
	Reset,
	Invalid,
}

const UNROUTABLE: Failure = Failure::Refused(RefuseCode::UNROUTABLE.0);
const NO_CAPACITY: Failure = Failure::Refused(RefuseCode::NO_CAPACITY.0);
const REFUSED: Failure = Failure::Refused(RefuseCode::REFUSED.0);

impl From<Error> for Failure {
	fn from(err: Error) -> Self {
		match err {
			Error::Refused(code) => Self::Refused(code.0),
			Error::Reset(_) => Self::Reset,
			Error::Invalid(_) => Self::Invalid,
			err => panic!("{err}"),
		}
	}
}

impl From<push::Error> for Failure {
	fn from(err: push::Error) -> Self {
		match err {
			push::Error::Refused(code) => Self::Refused(code.0),
			push::Error::Reset(_) => Self::Reset,
			push::Error::Invalid(_) => Self::Invalid,
			err => panic!("{err}"),
		}
	}
}

fn as_identity(prefix: &str, identity: &str) -> Claim {
	Claim::new(path(prefix)).with_identity(identity.parse().unwrap())
}

impl Service for Tunnels {
	type Claimed = Acceptor;
	type Opened = (Dialed, Option<RecvStream>);
	type Taken = (SendStream, RecvStream);

	fn claim(&self, prefix: &str, identity: &str) -> Result<Acceptor, String> {
		(self.accept(as_identity(prefix, identity))).map_err(|err| err.to_string())
	}

	async fn open(&self, at: &str, inside: Metadata, said: Option<Metadata>) -> Result<Self::Opened, Failure> {
		let dialed = self.dial(dial(at).with_metadata(inside), said).await?;
		Ok((dialed, None))
	}

	async fn take(claimed: &Acceptor) -> (Self::Taken, Path, Metadata) {
		let incoming = claimed.accept().await;
		let (path, said) = (incoming.path().clone(), incoming.metadata().clone());
		(incoming.accept(), path, said)
	}

	async fn answer((dialed, recv): &mut Self::Opened) -> Result<(), Failure> {
		*recv = Some(dialed.answer.accepted().await?);
		Ok(())
	}

	async fn ended((_dialed, recv): Self::Opened) -> Failure {
		recv.unwrap().read_chunk(usize::MAX).await.unwrap_err().into()
	}
}

impl Service for Flows {
	type Claimed = datagram::Acceptor;
	type Opened = (datagram::Dialing, Option<datagram::Flow>);
	type Taken = datagram::Flow;

	fn claim(&self, prefix: &str, identity: &str) -> Result<datagram::Acceptor, String> {
		(self.accept(as_identity(prefix, identity))).map_err(|err| err.to_string())
	}

	async fn open(&self, at: &str, inside: Metadata, said: Option<Metadata>) -> Result<Self::Opened, Failure> {
		let dialing = self.dial(dial(at).with_metadata(inside), said).await?;
		Ok((dialing, None))
	}

	async fn take(claimed: &datagram::Acceptor) -> (datagram::Flow, Path, Metadata) {
		let incoming = claimed.accept().await;
		let (path, said) = (incoming.path().clone(), incoming.metadata().clone());
		(incoming.accept(), path, said)
	}

	async fn answer((dialing, flow): &mut Self::Opened) -> Result<(), Failure> {
		*flow = Some(dialing.accepted().await?);
		Ok(())
	}

	async fn ended((_dialing, flow): Self::Opened) -> Failure {
		flow.unwrap().recv().await.unwrap_err().into()
	}
}

impl Service for Push {
	type Claimed = push::Listener;
	type Opened = (push::Publish, track::Producer);
	type Taken = push::Subscriber;

	fn claim(&self, prefix: &str, identity: &str) -> Result<push::Listener, String> {
		let claim = push::Claim::new(path(prefix)).with_identity(identity.parse().unwrap());
		self.listen(claim).map_err(|err| err.to_string())
	}

	async fn open(&self, at: &str, inside: Metadata, said: Option<Metadata>) -> Result<Self::Opened, Failure> {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast.create_track("t", track::Info::default()).unwrap();
		let mut offer = Offer::new(path(at), "t");
		offer.metadata = inside;
		let publish = self.publish(offer, &track, said).await?;
		Ok((publish, track))
	}

	async fn take(claimed: &push::Listener) -> (push::Subscriber, Path, Metadata) {
		let incoming = claimed.accept().await;
		let (path, said) = (incoming.offer().path.clone(), incoming.offer().metadata.clone());
		(incoming.accept(Tune::default()), path, said)
	}

	/// A push that was taken says no more until it ends.
	async fn answer((publish, _track): &mut Self::Opened) -> Result<(), Failure> {
		settle().await;
		match publish.poll_closed(&kio::Waiter::noop()) {
			Poll::Pending => Ok(()),
			Poll::Ready(ended) => Err(ended.unwrap_err().into()),
		}
	}

	async fn ended((publish, _track): Self::Opened) -> Failure {
		publish.closed().await.unwrap_err().into()
	}
}

fn kixel(relay: &Relay) -> Kixel {
	relay.cluster.kixel().unwrap().clone()
}

/// Two relays, of which the first dials the second and says `relay a` of itself.
async fn embedded(net: &mut Net, options: impl FnOnce(&mut Options)) -> (Relay, Relay) {
	let b = net.relay(vec![]).await;
	let mut all = linked(grant(&[""], &[""]));
	(all.push, all.listen) = (Prefixes::all(), Prefixes::all());
	b.authority.grant("relay", all);
	let a = net
		.relay_with(vec![b.peer("relay")], |set| {
			set.kixel.metadata = BTreeMap::from([("user".to_owned(), "relay a".to_owned())]);
			options(set);
		})
		.await;
	settle().await;
	(a, b)
}

/// `None` says what the relay is configured to, and an empty set is said as it is, here and across
/// relays. Metadata put in the request itself is refused, not dropped.
#[test]
fn metadata_is_the_relays_own_unless_said() {
	async fn check<S: Service>(near: &S, far: &S) {
		for (acceptor, prefix) in [(near, "near"), (far, "far")] {
			let claimed = acceptor.claim(prefix, "x").unwrap();
			settle().await;
			let at = format!("{prefix}/below");
			for (metadata, said) in [
				(None, who("relay a")),
				(Some(who("a job")), who("a job")),
				(Some(Metadata::default()), Metadata::default()),
			] {
				let mut opened = near.open(&at, Metadata::default(), metadata).await.unwrap();
				let (_taken, to, heard) = S::take(&claimed).await;
				assert_eq!((to, heard), (path(&at), said));
				S::answer(&mut opened).await.unwrap();
			}
			for metadata in [None, Some(who("a job")), Some(Metadata::default())] {
				let refused = near.open(&at, who("inside"), metadata).await.map(drop);
				assert_eq!(refused, Err(Failure::Invalid));
			}
		}
	}
	run(|| async {
		let mut net = Net::new();
		let (a, b) = embedded(&mut net, |_| {}).await;
		let (a, b) = (kixel(&a), kixel(&b));
		check(&a.tunnels(), &b.tunnels()).await;
		check(&a.flows(), &b.flows()).await;
		check(&a.push(), &b.push()).await;
	});
}

/// A claim takes only what is opened beneath it in its own service, one Identity claims a prefix
/// once, and dropping the claim gives it back and refuses what nobody took.
#[test]
fn a_claim_is_its_own_until_dropped() {
	async fn check<S: Service>(near: &S, far: &S) {
		let opens = async |at: &str| near.open(at, Metadata::default(), None).await.map(drop);
		// The other two services claim here.
		assert_eq!(opens("svc").await, Err(UNROUTABLE));
		let claimed = far.claim("svc/ours", "x").unwrap();
		assert!(far.claim("svc/ours", "x").is_err(), "claimed twice");
		let other = far.claim("svc/ours", "y").unwrap();
		drop(other);
		settle().await;
		for at in ["svc", "svc/ourselves", "svc/other", ""] {
			assert_eq!(opens(at).await, Err(UNROUTABLE), "{at}");
		}
		let mut waiting = near.open("svc/ours/x", Metadata::default(), None).await.unwrap();
		settle().await;
		drop(claimed);
		assert_eq!(S::answer(&mut waiting).await, Err(REFUSED));
		settle().await;
		assert_eq!(opens("svc/ours/x").await, Err(UNROUTABLE));
		far.claim("svc/ours", "x").unwrap();
		settle().await;
	}
	run(|| async {
		let mut net = Net::new();
		let (a, b) = embedded(&mut net, |_| {}).await;
		let (a, b) = (kixel(&a), kixel(&b));
		let flows = b.flows().claim("svc", "z").unwrap();
		let push = b.push().claim("svc", "z").unwrap();
		settle().await;
		check(&a.tunnels(), &b.tunnels()).await;
		let tunnels = b.tunnels().claim("svc", "z").unwrap();
		drop(flows);
		settle().await;
		check(&a.flows(), &b.flows()).await;
		let _flows = b.flows().claim("svc", "z").unwrap();
		drop(push);
		settle().await;
		check(&a.push(), &b.push()).await;
		drop(tunnels);
	});
}

/// A client reaches what the relay claims only beneath its own root and where its grant says, and
/// is reached only where it may accept, as if another client were at the other end.
#[test]
fn a_tenant_reaches_no_other() {
	run(|| async {
		let mut net = Net::new();
		let relay = net.relay(vec![]).await;
		let tenant = |name: &str, verbs: &[&str]| {
			let mut grant = named(grant(verbs, verbs), name);
			(grant.push, grant.listen) = (prefixes(verbs), prefixes(verbs));
			grant.root = Some(name.to_owned());
			relay.authority.grant(name, grant);
		};
		tenant("acme", &["svc", "own"]);
		tenant("evil", &[""]);
		let kixel = kixel(&relay);
		let (tunnels, flows, push) = (kixel.tunnels(), kixel.flows(), kixel.push());
		let own_flows = flows.claim("acme/svc", "x").unwrap();
		let own_tunnels = tunnels.claim("acme/svc", "x").unwrap();
		let own_pushes = push.claim("acme/svc", "x").unwrap();
		let _hidden = (
			flows.claim("acme/private", "x").unwrap(),
			tunnels.claim("acme/private", "x").unwrap(),
			push.claim("acme/private", "x").unwrap(),
		);
		let (acme, evil) = (net.client(&relay, "acme").await, net.client(&relay, "evil").await);
		let (acme_push, evil_push) = (net.pusher(&relay, "acme").await, net.pusher(&relay, "evil").await);
		settle().await;

		// Each hears who the auth server said it is, by an absolute path.
		let mut dialing = acme.flow_port.dial(dial("svc/x")).unwrap();
		let (far, to, said) = Flows::take(&own_flows).await;
		assert_eq!((to, said), (path("acme/svc/x"), who("acme")));
		flow_crosses(&(dialing.accepted().await.unwrap(), far)).await;
		assert_eq!(Tunnel::open(&acme, "svc/x", &own_tunnels).await.said, who("acme"));
		let _publish = acme_push.push("svc/x", &super::push::source("t", 0));
		let (_taken, to, said) = Push::take(&own_pushes).await;
		assert_eq!((to, said), (path("acme/svc/x"), who("acme")));

		// Claimed, but outside its grant.
		assert_eq!(flow_refused(&acme, "private").await, RefuseCode::UNAUTHORIZED);
		assert_eq!(acme.refused("private").await, RefuseCode::UNAUTHORIZED);
		assert_eq!(acme_push.refused("private").await, push::RefuseCode::UNAUTHORIZED);
		// Another tenant may dial anywhere beneath its own root, and nowhere above.
		for at in ["svc/x", "acme/svc/x"] {
			assert_eq!(flow_refused(&evil, at).await, RefuseCode::UNROUTABLE);
			assert_eq!(evil.refused(at).await, RefuseCode::UNROUTABLE);
			assert_eq!(evil_push.refused(at).await, push::RefuseCode::UNROUTABLE);
		}

		// Nor does a client's claim draw what the relay opens elsewhere, or where it may not claim.
		let _claims = (
			evil.flows.accept(Claim::new(path("own"))).unwrap(),
			evil.accept("own"),
			evil_push.listen("own"),
			acme.flows.accept(Claim::new(path("ungranted"))).unwrap(),
			acme.accept("ungranted"),
			acme_push.listen("ungranted"),
		);
		let own = acme.flows.accept(Claim::new(path("own"))).unwrap();
		settle().await;
		for at in ["own", "acme/ungranted"] {
			let refused = flows.open(at, Metadata::default(), None).await.map(drop);
			assert_eq!(refused, Err(UNROUTABLE), "{at}");
			let refused = tunnels.open(at, Metadata::default(), None).await.map(drop);
			assert_eq!(refused, Err(UNROUTABLE), "{at}");
			let refused = push.open(at, Metadata::default(), None).await.map(drop);
			assert_eq!(refused, Err(UNROUTABLE), "{at}");
		}
		let mut opened = flows.open("acme/own", Metadata::default(), None).await.unwrap();
		let (_far, _, said) = Flows::take(&own).await;
		assert_eq!(said, Metadata::default());
		Flows::answer(&mut opened).await.unwrap();
	});
}

/// Losing the way to the other end ends what is open, whoever opened it, and hanging up before the
/// answer leaves nothing behind.
#[test]
fn what_is_open_ends_with_its_link() {
	async fn open<S: Service>(near: &S, claimed: &S::Claimed) -> (S::Opened, S::Taken) {
		let mut opened = near.open("svc", Metadata::default(), None).await.unwrap();
		let (taken, ..) = S::take(claimed).await;
		S::answer(&mut opened).await.unwrap();
		(opened, taken)
	}
	run(|| async {
		let mut net = Net::new();
		let (a, b) = embedded(&mut net, |_| {}).await;
		let (near, far) = (kixel(&a), kixel(&b));
		let tunnels = far.tunnels().claim("svc", "x").unwrap();
		let flows = far.flows().claim("svc", "x").unwrap();
		let push = far.push().claim("svc", "x").unwrap();
		settle().await;
		let tunnel = open(&near.tunnels(), &tunnels).await;
		let flow = open(&near.flows(), &flows).await;
		let pushed = open(&near.push(), &push).await;

		// Hung up on before anyone answered.
		let dialing = near.flows().open("svc", Metadata::default(), None).await.unwrap();
		let incoming = flows.accept().await;
		drop(dialing);
		settle().await;
		let left = incoming.accept();
		assert!(matches!(left.recv().await, Ok(None) | Err(_)), "still open");

		b.authority.revoke("relay");
		assert_eq!(Tunnels::ended(tunnel.0).await, Failure::Reset);
		assert_eq!(Flows::ended(flow.0).await, Failure::Reset);
		assert_eq!(Push::ended(pushed.0).await, Failure::Reset);
		assert!(flow.1.recv().await.is_err(), "the taken end outlived its link");
		let refused = near.flows().open("svc", Metadata::default(), None).await.map(drop);
		assert_eq!(refused, Err(UNROUTABLE));
	});
}

/// What nobody takes, reads, or has room for is bounded: by the backlog of a claim, by the limits of
/// the link, and for a flow by its buffer, which loses the oldest.
#[test]
fn what_nobody_takes_is_bounded() {
	/// What a claim holds that nobody took.
	const BACKLOG: usize = 1024;

	async fn overflows<S: Service>(service: &S) {
		let claimed = service.claim("svc", "x").unwrap();
		let mut held = Vec::new();
		for _ in 0..BACKLOG {
			held.push(service.open("svc", Metadata::default(), None).await.unwrap());
		}
		let mut past = service.open("svc", Metadata::default(), None).await.unwrap();
		assert_eq!(S::answer(&mut past).await, Err(NO_CAPACITY));
		drop(claimed);
		assert_eq!(S::answer(&mut held[0]).await, Err(REFUSED));
	}
	async fn fills<S: Service>(near: &S, far: &S) {
		let claimed = far.claim("svc", "x").unwrap();
		settle().await;
		let mut held = Vec::new();
		for _ in 0..2 {
			let mut opened = near.open("svc", Metadata::default(), None).await.unwrap();
			held.push((S::take(&claimed).await.0, S::answer(&mut opened).await.unwrap(), opened));
		}
		let mut past = near.open("svc", Metadata::default(), None).await.unwrap();
		assert_eq!(S::answer(&mut past).await, Err(NO_CAPACITY));
		drop(held);
		settle().await;
		let mut again = near.open("svc", Metadata::default(), None).await.unwrap();
		let _taken = S::take(&claimed).await;
		S::answer(&mut again).await.unwrap();
	}
	run(|| async {
		let mut net = Net::new();
		let (a, b) = embedded(&mut net, |options| {
			let peer = &mut options.kixel.peer;
			(peer.tunnels, peer.flows, peer.pushes) = (2, 2, 2);
		})
		.await;
		let (a, b) = (kixel(&a), kixel(&b));
		overflows(&a.tunnels()).await;
		overflows(&a.flows()).await;
		overflows(&a.push()).await;
		fills(&a.tunnels(), &b.tunnels()).await;
		fills(&a.flows(), &b.flows()).await;
		fills(&a.push(), &b.push()).await;

		// No sender waits on a reader that does nothing: only the latest datagrams are held.
		const SENT: u32 = 10_000;
		let claimed = a.flows().claim("here", "x").unwrap();
		let mut opened = a.flows().open("here", Metadata::default(), None).await.unwrap();
		let (far, ..) = Flows::take(&claimed).await;
		Flows::answer(&mut opened).await.unwrap();
		let near = opened.1.take().unwrap();
		for n in 0..SENT {
			let mut payload = vec![0; 1000];
			payload[..4].copy_from_slice(&n.to_be_bytes());
			near.send(payload).unwrap();
		}
		drop(near);
		let mut heard = Vec::new();
		while let Some(payload) = far.recv().await.unwrap() {
			heard.push(u32::from_be_bytes(payload[..4].try_into().unwrap()));
		}
		let limit = datagram::Limits::default().buffer / 1000;
		assert!(!heard.is_empty() && heard.len() <= limit, "held {}", heard.len());
		let latest = SENT - heard.len() as u32..SENT;
		assert!(heard.into_iter().eq(latest), "the oldest are the ones lost");
	});
}

/// An application learns when there is somewhere to push, without asking again and again.
#[test]
fn a_listener_is_heard_of() {
	run(|| async {
		let mut net = Net::new();
		let (a, b) = embedded(&mut net, |_| {}).await;
		let (near, far) = (kixel(&a).push(), kixel(&b).push());
		let at = path("logs/x");
		assert!(near.listening(&at, false).now_or_never().is_none());
		let claimed = far.claim("logs", "x").unwrap();
		assert!(near.listening(&at, false).await);
		drop(claimed);
		assert!(!near.listening(&at, true).await);
	});
}
