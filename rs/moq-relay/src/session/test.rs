use super::*;
use std::time::Duration;

fn request(id: &str, path: &str, remote: &str) -> Request {
	let mut request = Request::new("relay-1", Transport::Quic, path);
	request.id = id.to_owned();
	request.remote = Some(remote.parse().unwrap());
	request.query = Some("jwt=secret".into());
	request
}

#[test]
fn an_empty_filter_matches_every_session() {
	let filter = Filter::from_query(None).unwrap();
	assert!(filter.matches(&request("a", "/room", "203.0.113.9:4433")));
}

#[test]
fn query_and_unknown_fields_are_refused() {
	for (query, expected) in [
		("query=jwt", Error::Unknown("query".into())),
		("foo=bar", Error::Unknown("foo".into())),
		("id=a&id=a", Error::Repeated("id".into())),
		("tls.name=a&node=b&tls.name=c", Error::Repeated("tls.name".into())),
	] {
		assert_eq!(Filter::from_query(Some(query)), Err(expected));
	}
}

#[test]
fn every_transport_spelling_filters() {
	for transport in [
		Transport::Quic,
		Transport::Http,
		Transport::Rtmp,
		Transport::Srt,
		Transport::WebRtc,
		Transport::WebTransport,
		Transport::Embedded,
		Transport::Unknown,
	] {
		let filter = Filter::from_query(Some(&format!("transport={transport}"))).unwrap();
		assert_eq!(filter.transport, Some(transport));
	}
	assert!(Filter::from_query(Some("transport=carrier-pigeon")).is_err());
}

#[test]
fn path_and_cidr_select_the_right_subset() {
	let a = request("a", "/demo/one", "203.0.113.9:1");
	let b = request("b", "/demo/two", "198.51.100.2:1");
	let c = request("c", "/other", "203.0.113.10:1");

	let prefix = Filter::from_query(Some("prefix=demo")).unwrap();
	assert!(prefix.matches(&a) && prefix.matches(&b) && !prefix.matches(&c));
	assert_eq!(Filter::from_query(Some("path=demo")), Err(Error::Path));
	assert!(Filter::from_query(Some("prefix=demo/**")).is_err());

	let cidr = Filter::from_query(Some("remote=203.0.113.0/24")).unwrap();
	assert!(cidr.matches(&a) && !cidr.matches(&b) && cidr.matches(&c));

	let mapped = request("m", "/demo/one", "[::ffff:203.0.113.9]:1");
	assert!(cidr.matches(&mapped));
	assert!(Filter::from_query(Some("remote=203.0.113.9")).unwrap().matches(&mapped));
}

#[test]
fn mapped_cidr_prefix_folds_to_ipv4() {
	let mapped: Remote = "::ffff:203.0.113.0/120".parse().unwrap();
	assert_eq!(
		mapped,
		Remote::Cidr {
			addr: "203.0.113.0".parse().unwrap(),
			prefix: 24,
		}
	);
	let a = request("a", "/demo/one", "203.0.113.9:1");
	let b = request("b", "/demo/two", "198.51.100.2:1");
	let filter = Filter {
		remote: Some(mapped),
		..Filter::default()
	};
	assert!(filter.matches(&a));
	assert!(!filter.matches(&b));

	assert!("::ffff:203.0.113.0/80".parse::<Remote>().is_err());
	assert!("::ffff:203.0.113.0/129".parse::<Remote>().is_err());
}

#[kio::test]
async fn list_omits_credentials() {
	let registry = Registry::new();
	let mut session = request("abc", "/room", "127.0.0.1:1");
	session.query = Some("jwt=secret".into());
	session.token = Some(moq_auth::Token::new(moq_auth::Token::OUT_OF_BAND, b"secret".to_vec()));
	let _reg = registry.register(session);
	let list = registry.list(&Filter::default());
	assert_eq!(list.len(), 1);
	assert_eq!(list[0].id, "abc");
	let json = serde_json::to_value(&list[0]).unwrap();
	assert!(json.get("query").is_none());
	assert!(json.get("token").is_none());
}

/// A verified identity an embedder reported is listed and filterable, like a
/// certificate's name.
#[kio::test]
async fn list_shows_and_filters_the_verified_identity() {
	let registry = Registry::new();
	let mut embedded = Request::new("relay-1", Transport::Embedded, "/room");
	embedded.id = "a".into();
	embedded.identity = Some("ed25519:9c41".into());
	let _a = registry.register(embedded);
	let _b = registry.register(request("b", "/room", "127.0.0.1:1"));

	let filter = Filter::from_query(Some("identity=ed25519:9c41")).unwrap();
	let list = registry.list(&filter);
	assert_eq!(list.len(), 1);
	assert_eq!(list[0].id, "a");
	let json = serde_json::to_value(&list[0]).unwrap();
	assert_eq!(json["identity"], "ed25519:9c41");

	let all = registry.list(&Filter::default());
	let unverified = all.iter().find(|view| view.id == "b").unwrap();
	assert!(serde_json::to_value(unverified).unwrap().get("identity").is_none());
}

/// Two live sessions sharing an id are both listed and nudged, and ending one
/// leaves the other registered.
#[kio::test]
async fn a_shared_id_keeps_each_registration_apart() {
	let registry = Registry::new();
	let first = registry.register(request("abc", "/one", "127.0.0.1:1"));
	let second = registry.register(request("abc", "/two", "127.0.0.1:2"));
	assert_eq!(registry.list(&Filter::default()).len(), 2);
	assert_eq!(registry.revalidate(&Filter::default()), ["abc", "abc"]);

	drop(first);
	let list = registry.list(&Filter::default());
	assert_eq!(list.len(), 1);
	assert_eq!(list[0].path, "/two");
	drop(second);
	assert!(registry.list(&Filter::default()).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_push_wakes_the_registration_once() {
	use futures::FutureExt;

	let registry = Registry::new();
	let request = request("abc", "/room", "127.0.0.1:1");
	let reg = registry.register(request);
	let ids = registry.revalidate(&Filter::from_query(Some("id=abc")).unwrap());
	assert_eq!(ids, ["abc"]);
	kio::clock::timeout(Duration::from_secs(1), reg.nudged())
		.await
		.expect("the registration woke");
	assert!(reg.nudged().now_or_never().is_none(), "a single push wakes once");
}
