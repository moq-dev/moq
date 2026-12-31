use kio::clock::Wall;
use moq_net::Prefixes;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

use crate::{Access, Rate};

/// The shortest revalidate cadence: the wire writes whole seconds, so anything finer
/// could round to the zero a relay would spin on.
pub(crate) const MIN_REVALIDATE: Duration = Duration::from_secs(1);

/// The most entries [`Grant::metadata`] may hold.
const MAX_METADATA_ENTRIES: usize = 64;

/// The most UTF-8 bytes the keys and values of [`Grant::metadata`] may hold together.
const MAX_METADATA_BYTES: usize = 4096;

/// The most UTF-8 bytes an opaque publisher identity may hold.
pub(crate) const MAX_PUBLISHER_BYTES: usize = 128;

/// What a session may do, as the auth server answered.
///
/// A 2xx carrying one of these admits; anything else refuses. A grant that names
/// nothing is a refusal too, and one that asks to be revalidated must say when it
/// expires, so an outage always has a bound the server chose. [`validate`](Self::validate)
/// checks these once at the boundary.
///
/// A field this reader does not know is refused, as an unknown claim is: a field added
/// later may narrow the grant, and reading past it would widen the session. A server
/// tells which fields a relay reads from [`Request::relay`](crate::Request::relay).
///
/// All roles write bare prefixes. As in [`Claims`](crate::Claims), `publish` and
/// `subscribe` also read the subtree patterns 0.22 writes (`alice/**`, `**`).
// Do not add routing cost, transport keep-alive or liveness tuning, or other non-auth controls to `Grant`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "crate::wire::Object<crate::wire::Grant>", into = "crate::wire::Grant")]
#[non_exhaustive]
pub struct Grant {
	/// What the session may publish, relative to the root.
	pub publish: Publish,

	/// What the session may subscribe to, relative to the root. A cap bounds what it
	/// receives from its subscriptions.
	pub subscribe: Access,

	/// Where the session may dial 1:1 tunnels, relative to the root. Never implied by
	/// `publish` or `subscribe`, and written as bare prefixes (`svc`, never `svc/**`).
	///
	/// A relay holds [`dial`](Self::dial) and [`accept`](Self::accept) for a transport that
	/// carries tunnels; a MoQ session has none. A 0.22 relay that predates them, as every
	/// release up to 0.22.4 does, refuses a grant that names one, and a relay before 0.22
	/// ignores them, so a server sends them only when [`Request::relay`](crate::Request::relay)
	/// names a release that carries them.
	pub dial: Prefixes,

	/// Where the session may accept 1:1 tunnels, relative to the root. Never implied by
	/// `publish` or `subscribe`.
	pub accept: Prefixes,

	/// Where the session may push tracks to a listener, relative to the root, as bare prefixes.
	/// Never implied by another verb, nor implies one: a pusher claims no path.
	///
	/// A relay holds [`push`](Self::push) and [`listen`](Self::listen) for a transport that
	/// carries pushes; a MoQ session has none. A 0.22 relay that predates them, as every
	/// release up to 0.22.6 does, refuses any grant that names one, and a relay before 0.22
	/// ignores them, so a server sends them only when
	/// [`Request::relay`](crate::Request::relay) names a release that reads them.
	pub push: Prefixes,

	/// Where the session may listen for pushed tracks, relative to the root. Never implied by
	/// another verb.
	pub listen: Prefixes,

	/// The path the patterns are relative to, replacing the dialed one. This is how a
	/// server aliases a slug to a canonical id. Absent means the dialed path.
	pub root: Option<String>,

	/// Subtrees the session reads from elsewhere: each path, relative to the root,
	/// resolves at the absolute path it maps to. Read-only: nothing is published
	/// beneath one. The patterns still name the path relative to the root.
	pub mounts: BTreeMap<String, String>,

	/// When the session closes, as unix seconds.
	pub expires: Option<Wall>,

	/// How long until the relay asks again, in seconds.
	pub revalidate: Option<Duration>,

	/// The stats tier this session's traffic is bucketed under: `/`-joined segments of
	/// ASCII letters, digits, `.`, `_`, and `-`, as [`tier::validate`](crate::tier::validate) checks.
	pub tier: Option<String>,

	/// The literal path this session's stats record under, independent of its root. Absent records under the empty label.
	pub label: Option<String>,

	/// An opaque publisher identity for ingress stats, independent of `label`.
	/// Empty identities are refused and the value is bounded to keep stats frames small.
	/// Relays before 0.23 refuse a grant that names this field, so an auth server
	/// sends it only after upgrading every relay, or when
	/// [`Request::relay`](crate::Request::relay) names a release that reads it.
	pub publisher: Option<String>,

	/// What the auth server says about the connection, as named text entries of its own
	/// choosing: a user, a device, or an ID to look up.
	///
	/// A tunnel the session dials carries the entries to whoever accepts it, and a track it
	/// pushes to whoever listens. The relay writes a tunnel's to debug logs; it interprets none
	/// and adds none of its own. An empty set says nothing about the connection, so never read
	/// it as internal or trusted. Never put a credential in one, since whoever reads it could
	/// use it: send the token's ID, or the facts it proved. A server may copy in
	/// [`Request::id`](crate::Request::id), to match a tunnel's logs on every relay to the
	/// connection that opened it.
	///
	/// At most 64 entries and 4,096 bytes of keys and values, counted as UTF-8. Keys are not
	/// empty, and neither keys nor values hold control characters. More refuses the whole
	/// grant, and on a re-check ends the credential, so trim it before answering.
	///
	/// Every relay up to 0.22.4 lacks it, and a 0.22 one refuses the grant: send it only when
	/// [`Request::relay`](crate::Request::relay) names a release that carries it.
	pub metadata: BTreeMap<String, String>,

	/// How the session, another relay, links into the cluster. Never set it for a client, or
	/// for a device that is not a relay; a client certificate alone is not a link.
	///
	/// It lifts the session to the relay's limits for peers, shows it hidden routes, and
	/// drains it after the clients at shutdown. With [`dial`](Self::dial), its word is also
	/// taken on who opened each tunnel it carries for others, and with [`push`](Self::push) on who
	/// sent each push.
	///
	/// A relay before 0.22 does not read it and treats the session as a client. Until 0.24, a
	/// grant from a 0.22 auth server also reads: `peer: true` beside the link or alone as
	/// [`Link::Peer`], while one that names a link with `peer` false is refused.
	pub link: Option<Link>,
}

/// What a grant lets a session publish: an [`Access`] that may also withhold hidden paths.
///
/// Grant-only: a token's claims stay an [`Access`], since a relay applies no hidden
/// exclusion on the token path.
///
/// On the wire it is the list of prefixes, or `{"path": [...], "rate": bps, "exclude_hidden": [...]}`
/// when capped or excluding, each of `rate` and `exclude_hidden` present only when set. A
/// relay before 0.22 reads only the list and refuses the object, so a server sends a cap or
/// exclusions only to a relay whose [`Request::relay`](crate::Request::relay) says it reads them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Publish {
	/// Prefixes the session may publish, relative to the root.
	pub path: Prefixes,

	/// The most the session may publish, or no cap when absent.
	pub rate: Option<Rate>,

	/// Prefixes, relative to the root, beneath which the session publishes no hidden
	/// path: none with a segment below the prefix that starts with `.`, even through a
	/// prefix in `path` covering it. A publisher holding its own subtree so leaves the
	/// sockets and other plumbing named there to whoever else publishes it.
	pub exclude_hidden: Prefixes,
}

impl Publish {
	/// Publishing these prefixes, uncapped, with no hidden exclusions.
	pub fn new(path: impl Into<Prefixes>) -> Self {
		Self {
			path: path.into(),
			..Default::default()
		}
	}

	/// Cap publishing in bits per second; `None` lifts the cap.
	pub fn with_rate(mut self, rate: impl Into<Option<Rate>>) -> Self {
		self.rate = rate.into();
		self
	}

	/// Publish no hidden path beneath these prefixes.
	pub fn with_exclude_hidden(mut self, prefixes: impl Into<Prefixes>) -> Self {
		self.exclude_hidden = prefixes.into();
		self
	}

	/// The prefixes and cap, without the exclusions.
	pub fn access(&self) -> Access {
		Access::new(self.path.clone()).with_rate(self.rate)
	}
}

impl From<Access> for Publish {
	fn from(access: Access) -> Self {
		Self::new(access.path).with_rate(access.rate)
	}
}

impl From<Prefixes> for Publish {
	fn from(path: Prefixes) -> Self {
		Self::new(path)
	}
}

/// How a cluster peer (another relay) links to this one.
///
/// Exhaustive on purpose: a new kind of link changes what a relay offers it, so every
/// reader must decide how to treat it rather than fall through to a default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Link {
	/// A cluster peer: what it announces entered the cluster elsewhere, not here, and it
	/// discovers hidden routes without asking, for peers that predate the opt-in.
	Peer,
	/// A peer that is upstream: the relay never offers it a route learned from another
	/// upstream peer, so it never carries traffic between two.
	Upstream,
}

impl Link {
	/// The lowercase name the wire carries.
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Peer => "peer",
			Self::Upstream => "upstream",
		}
	}
}

impl std::str::FromStr for Link {
	type Err = &'static str;
	fn from_str(value: &str) -> Result<Self, Self::Err> {
		match value {
			"peer" => Ok(Self::Peer),
			"upstream" => Ok(Self::Upstream),
			_ => Err("expected peer or upstream"),
		}
	}
}

impl std::fmt::Display for Link {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(self.as_str())
	}
}

impl Serialize for Link {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.serialize_str(self.as_str())
	}
}

impl<'de> Deserialize<'de> for Link {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let text = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
		text.parse().map_err(serde::de::Error::custom)
	}
}

impl Grant {
	/// A grant of these patterns, uncapped, with no other restrictions.
	pub fn new(publish: impl Into<Prefixes>, subscribe: impl Into<Prefixes>) -> Self {
		Self {
			publish: Publish::new(publish),
			subscribe: Access::new(subscribe),
			..Default::default()
		}
	}

	/// Snapshot the expiry on the ambient clock; one already past is now, and one beyond
	/// the clock's range is never.
	pub fn deadline(&self) -> Option<kio::clock::Instant> {
		// Read the instant first, so a pause between the two reads shortens the grant
		// instead of extending it.
		let expires = self.expires?;
		let start = kio::clock::now();
		let now = kio::clock::wall();
		let remaining = expires.checked_duration_since(now).unwrap_or_default();
		start.checked_add(remaining)
	}

	/// Refuse a grant that names no path under any verb, asks
	/// to be revalidated without a bound or at no interval, lists more than 1,024 prefixes in
	/// one field, names an invalid stats tier or label, holds malformed or too much metadata, names a root or mount a relay cannot
	/// resolve, or has already expired.
	pub fn validate(&self) -> crate::Result<()> {
		if [
			&self.publish.path,
			&self.subscribe.path,
			&self.dial,
			&self.accept,
			&self.push,
			&self.listen,
		]
		.into_iter()
		.all(Prefixes::is_empty)
		{
			return Err(crate::Error::UselessGrant);
		}
		// Parsing refuses these too, but a grant built in process is never parsed.
		for (field, prefixes) in [
			("publish", &self.publish.path),
			("exclude_hidden", &self.publish.exclude_hidden),
			("subscribe", &self.subscribe.path),
			("dial", &self.dial),
			("accept", &self.accept),
			("push", &self.push),
			("listen", &self.listen),
		] {
			crate::wire::bounded(prefixes.len())
				.map_err(|err| crate::Error::InvalidGrant(format!("{field}: {err}")))?;
		}
		crate::wire::bounded(self.mounts.len()).map_err(|err| crate::Error::InvalidGrant(format!("mounts: {err}")))?;
		if self.revalidate.is_some() && self.expires.is_none() {
			return Err(crate::Error::UnboundedRevalidate);
		}
		if self.revalidate.is_some_and(|cadence| cadence < MIN_REVALIDATE) {
			return Err(crate::Error::ShortRevalidate);
		}
		if let Some(tier) = &self.tier {
			crate::tier::validate(tier)?;
		}
		if let Some(label) = &self.label {
			label.parse::<moq_net::Prefix>().map_err(crate::Error::InvalidLabel)?;
		}
		if let Some(publisher) = &self.publisher
			&& (publisher.is_empty() || publisher.len() > MAX_PUBLISHER_BYTES)
		{
			return Err(crate::Error::InvalidGrant(format!(
				"publisher must be 1 to {MAX_PUBLISHER_BYTES} UTF-8 bytes"
			)));
		}
		self.validate_metadata()?;
		// The paths a relay resolves the session at, refused here as the relay would.
		let path = |what: &str, path: &str| {
			moq_net::Path::new(path)
				.map(drop)
				.map_err(|err| crate::Error::InvalidGrant(format!("{what} {path:?}: {err}")))
		};
		if let Some(root) = &self.root {
			path("root", root)?;
		}
		for (at, target) in &self.mounts {
			path("mount", at)?;
			path("mount target", target)?;
		}
		if self.expires.is_some_and(|expires| expires <= kio::clock::wall()) {
			return Err(crate::Error::GrantExpired);
		}
		Ok(())
	}

	/// Check [`metadata`](Self::metadata), naming only the rule broken and never what broke it.
	fn validate_metadata(&self) -> crate::Result<()> {
		let refuse = |rule| Err(crate::Error::InvalidMetadata(rule));
		if self.metadata.len() > MAX_METADATA_ENTRIES {
			return refuse("more than 64 entries");
		}
		let bytes: usize = self.metadata.iter().map(|(key, value)| key.len() + value.len()).sum();
		if bytes > MAX_METADATA_BYTES {
			return refuse("more than 4096 bytes of keys and values");
		}
		for (key, value) in &self.metadata {
			if key.is_empty() {
				return refuse("an empty key");
			}
			if key.chars().chain(value.chars()).any(char::is_control) {
				return refuse("a control character");
			}
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn prefixes(texts: &[&str]) -> Prefixes {
		texts.iter().map(|text| text.parse().unwrap()).collect()
	}

	fn full() -> Grant {
		Grant {
			publish: Publish::new(prefixes(&["alice"]))
				.with_rate(crate::Rate::from_bps(8_000_000).unwrap())
				.with_exclude_hidden(prefixes(&["alice/robot"])),
			subscribe: Access::new(prefixes(&[""])),
			dial: prefixes(&["svc"]),
			accept: prefixes(&["alice/shell"]),
			push: prefixes(&["inbox"]),
			listen: prefixes(&["alice/inbox"]),
			root: Some("pid/room".into()),
			mounts: BTreeMap::new(),
			expires: Some(Wall::UNIX_EPOCH + Duration::from_secs(4_102_444_800)),
			revalidate: Some(Duration::from_secs(60)),
			tier: Some("websocket".into()),
			label: Some("project/key/123".into()),
			publisher: Some("publisher-1".into()),
			metadata: BTreeMap::from([("user".into(), "alice".into())]),
			link: Some(Link::Upstream),
		}
	}

	/// A grant built in process holds each of its lists to the limit a parsed one does.
	#[test]
	fn a_list_of_too_many_prefixes_is_refused() {
		let list = |count: usize| -> Prefixes { (0..count).map(|i| format!("a{i}").parse().unwrap()).collect() };
		let grants = |count: usize| {
			let all = prefixes(&[""]);
			let mut dial = Grant::new(all.clone(), all.clone());
			dial.dial = list(count);
			let mut accept = Grant::new(all.clone(), all.clone());
			accept.accept = list(count);
			let mut push = Grant::new(all.clone(), all.clone());
			push.push = list(count);
			let mut listen = Grant::new(all.clone(), all.clone());
			listen.listen = list(count);
			let mut hidden = Grant::new(all.clone(), all.clone());
			hidden.publish.exclude_hidden = list(count);
			[
				Grant::new(list(count), all.clone()),
				Grant::new(all, list(count)),
				dial,
				accept,
				push,
				listen,
				hidden,
			]
		};
		for grant in grants(1024) {
			grant.validate().unwrap();
		}
		for grant in grants(1025) {
			assert!(matches!(grant.validate(), Err(crate::Error::InvalidGrant(_))));
		}
	}

	/// A cadence under a second is refused, so none writes as the zero the wire can't carry,
	/// and a whole-second cadence round-trips exactly.
	#[kio::test]
	async fn a_subsecond_revalidate_is_refused() {
		let mut grant = full();
		for cadence in [0, 1, 400, 499, 500, 750, 999] {
			grant.revalidate = Some(Duration::from_millis(cadence));
			assert!(
				matches!(grant.validate(), Err(crate::Error::ShortRevalidate)),
				"{cadence}ms"
			);
		}
		for cadence in [1000, 1400, 1600] {
			grant.revalidate = Some(Duration::from_millis(cadence));
			grant.validate().unwrap();
			assert!(serde_json::to_value(&grant).unwrap()["revalidate"].as_u64().unwrap() >= 1);
		}
	}

	#[test]
	fn round_trips_in_seconds() {
		let grant = full();
		let json = serde_json::to_value(&grant).unwrap();
		assert_eq!(json["expires"], 4_102_444_800_i64);
		assert_eq!(json["revalidate"], 60);
		assert_eq!(
			json["publish"],
			serde_json::json!({"path": ["alice"], "rate": 8_000_000, "exclude_hidden": ["alice/robot"]})
		);
		assert_eq!(json["subscribe"], serde_json::json!([""]));
		assert_eq!(json["link"], "upstream");
		assert_eq!(serde_json::from_value::<Grant>(json).unwrap(), grant);
	}

	/// The exact bytes `js/auth/src/interop.test.ts` parses, so both languages read
	/// one wire shape.
	#[test]
	fn serializes_to_the_cross_language_vector() {
		assert_eq!(
			serde_json::to_string(&full()).unwrap(),
			r#"{"publish":{"path":["alice"],"rate":8000000,"exclude_hidden":["alice/robot"]},"subscribe":[""],"dial":["svc"],"accept":["alice/shell"],"push":["inbox"],"listen":["alice/inbox"],"root":"pid/room","expires":4102444800,"revalidate":60,"tier":"websocket","label":"project/key/123","publisher":"publisher-1","metadata":{"user":"alice"},"link":"upstream"}"#
		);
	}

	/// A field this reader does not know may narrow the grant, so it refuses the whole
	/// grant rather than widen the session past it.
	#[test]
	fn an_unknown_field_is_refused() {
		for json in [
			r#"{"publish":[""],"publish_rate":8000}"#,
			r#"{"publish":[""],"upstream":true}"#,
			r#"{"publish":[""],"future":{}}"#,
			r#"{"publish":[""],"link":"downstream"}"#,
		] {
			assert!(serde_json::from_str::<Grant>(json).is_err(), "{json}");
		}
	}

	/// TEMPORARY(0.23): the `peer` a 0.22 auth server writes is read but never written, and
	/// a grant whose two fields disagree is refused.
	#[test]
	fn peer_is_a_read_only_alias_for_a_link() {
		let read = |json: &str| serde_json::from_str::<Grant>(json).map(|grant| grant.link);
		assert_eq!(read(r#"{"publish":[""],"peer":true}"#).unwrap(), Some(Link::Peer));
		assert_eq!(read(r#"{"publish":[""],"peer":false}"#).unwrap(), None);
		assert_eq!(read(r#"{"publish":[""],"link":"peer"}"#).unwrap(), Some(Link::Peer));
		assert_eq!(
			read(r#"{"publish":[""],"link":"upstream","peer":true}"#).unwrap(),
			Some(Link::Upstream)
		);
		assert!(read(r#"{"publish":[""],"link":"upstream","peer":false}"#).is_err());
		assert!(read(r#"{"publish":[""],"link":null}"#).is_err());

		let mut grant = Grant::new(prefixes(&[""]), Prefixes::default());
		grant.link = Some(Link::Peer);
		assert_eq!(
			serde_json::to_string(&grant).unwrap(),
			r#"{"publish":[""],"link":"peer"}"#
		);
	}

	/// The publish role stays the list a relay before 0.22 reads unless it is capped or
	/// excludes hidden paths, and each of those is written only when set.
	#[test]
	fn publish_is_an_object_only_when_capped_or_excluding() {
		let write = |publish: Publish| {
			serde_json::to_value(Grant {
				publish,
				..Default::default()
			})
			.unwrap()["publish"]
				.clone()
		};
		let all = || Publish::new(prefixes(&[""]));
		assert_eq!(write(all()), serde_json::json!([""]));
		assert_eq!(
			write(all().with_exclude_hidden(prefixes(&["robot/d"]))),
			serde_json::json!({"path": [""], "exclude_hidden": ["robot/d"]})
		);
		assert_eq!(
			write(all().with_rate(crate::Rate::from_bps(8000).unwrap())),
			serde_json::json!({"path": [""], "rate": 8000})
		);

		// A bare prefix and its subtree pattern read alike, as built in process.
		let read = |json: &str| serde_json::from_str::<Grant>(json).map(|grant| grant.publish);
		let excluding = all().with_exclude_hidden(prefixes(&["robot/d"]));
		for json in [
			r#"{"publish":{"path":[""],"exclude_hidden":["robot/d"]}}"#,
			r#"{"publish":{"path":["**"],"exclude_hidden":["robot/d/**"]}}"#,
		] {
			assert_eq!(read(json).unwrap(), excluding, "{json}");
		}
		assert_eq!(read(r#"{"publish":{"path":[""],"exclude_hidden":[]}}"#).unwrap(), all());
		for json in [
			r#"{"publish":{"path":[""]}}"#,
			r#"{"publish":[""],"exclude_hidden":["robot/d"]}"#,
			r#"{"publish":{"path":[""],"exclude_hidden":null}}"#,
			r#"{"publish":{"path":[""],"rate":null}}"#,
			r#"{"publish":{"path":[""],"exclude_hidden":["robot/*"]}}"#,
			r#"{"subscribe":{"path":[""],"exclude_hidden":["robot/d"]}}"#,
		] {
			assert!(read(json).is_err(), "{json}");
		}
	}

	/// A tunnel-only grant admits, round-trips, and says nothing of the verbs it leaves out.
	#[test]
	fn a_tunnel_only_grant_is_useful() {
		for (json, dial, accept) in [
			(r#"{"dial":["svc"]}"#, &["svc"][..], &[][..]),
			(r#"{"accept":[""]}"#, &[], &[""]),
			(r#"{"dial":["a"],"accept":["b"]}"#, &["a"], &["b"]),
		] {
			let grant: Grant = serde_json::from_str(json).unwrap();
			assert_eq!((&grant.dial, &grant.accept), (&prefixes(dial), &prefixes(accept)));
			assert!(grant.publish.path.is_empty() && grant.subscribe.path.is_empty());
			grant.validate().unwrap();
			assert_eq!(serde_json::to_string(&grant).unwrap(), json);
		}

		// Empty lists are no rights.
		let grant: Grant = serde_json::from_str(r#"{"dial":[],"accept":[]}"#).unwrap();
		assert!(matches!(grant.validate(), Err(crate::Error::UselessGrant)));
		for json in [
			r#"{"dial":null}"#,
			r#"{"accept":"svc"}"#,
			r#"{"dial":["svc/**"]}"#,
			r#"{"accept":["**"]}"#,
			r#"{"dial":{"path":["svc"],"rate":1000}}"#,
		] {
			assert!(serde_json::from_str::<Grant>(json).is_err(), "{json}");
		}
	}

	/// A push-only grant round-trips, and says nothing of the verbs it leaves out.
	#[test]
	fn a_push_only_grant_is_useful() {
		for (json, push, listen) in [
			(r#"{"push":["inbox"]}"#, &["inbox"][..], &[][..]),
			(r#"{"listen":[""]}"#, &[], &[""]),
			(r#"{"push":["a"],"listen":["b"]}"#, &["a"], &["b"]),
		] {
			let grant: Grant = serde_json::from_str(json).unwrap();
			let mut expected = Grant::default();
			(expected.push, expected.listen) = (prefixes(push), prefixes(listen));
			assert_eq!(grant, expected);
			grant.validate().unwrap();
			assert_eq!(serde_json::to_string(&grant).unwrap(), json);
		}
	}

	/// Unreadable metadata refuses the grant without repeating any of it, since the message
	/// is logged above debug level.
	#[test]
	fn refused_metadata_is_never_echoed() {
		for metadata in [
			r#""secret""#,
			r#"["secret"]"#,
			r#"{"secret":["secret"]}"#,
			r#"{"user":"secret","user":"secret"}"#,
			"31337",
			r#"{"user":31337}"#,
			"null",
		] {
			let json = format!(r#"{{"publish":[""],"metadata":{metadata}}}"#);
			let err = serde_json::from_str::<Grant>(&json).unwrap_err().to_string();
			assert!(err.contains("metadata"), "{metadata}: {err}");
			assert!(!err.contains("secret") && !err.contains("31337"), "{metadata}: {err}");
		}

		let mut grant = Grant::new(prefixes(&[""]), Prefixes::default());
		for (key, value) in [("", "secret"), ("secret\n", ""), ("user", "secret\u{85}")] {
			grant.metadata = BTreeMap::from([(key.into(), value.into())]);
			let err = grant.validate().unwrap_err();
			assert!(err.is_final_grant());
			assert!(!err.to_string().contains("secret"), "{err}");
		}
	}

	#[test]
	fn mounts_preserve_proto_and_refuse_duplicates_or_too_many() {
		let grant: Grant = serde_json::from_str(r#"{"subscribe":[""],"mounts":{"__proto__":"target"}}"#).unwrap();
		assert_eq!(grant.mounts.get("__proto__").map(String::as_str), Some("target"));
		assert!(serde_json::from_str::<Grant>(r#"{"subscribe":[""],"mounts":{"room":"a","room":"b"}}"#).is_err());
		let mounts = (0..1025)
			.map(|i| (format!("room{i}"), "target".to_string()))
			.collect::<BTreeMap<_, _>>();
		let mut grant = Grant::new(Prefixes::default(), prefixes(&[""]));
		grant.mounts = mounts;
		assert!(grant.validate().is_err());
	}

	#[test]
	fn mounts_round_trip_as_an_object() {
		let mut grant = Grant::new(Prefixes::default(), prefixes(&[""]));
		grant.mounts.insert(".svc".into(), ".svc/pid".into());
		let json = serde_json::to_string(&grant).unwrap();
		assert_eq!(json, r#"{"subscribe":[""],"mounts":{".svc":".svc/pid"}}"#);
		assert_eq!(serde_json::from_str::<Grant>(&json).unwrap(), grant);
	}

	#[test]
	fn empty_fields_are_omitted_and_defaulted() {
		let grant = Grant::new(prefixes(&[""]), Prefixes::default());
		assert_eq!(serde_json::to_string(&grant).unwrap(), r#"{"publish":[""]}"#);
		assert_eq!(serde_json::from_str::<Grant>(r#"{"publish":[""]}"#).unwrap(), grant);
	}

	/// TEMPORARY MIGRATION (see `wire::alias`): a released auth server's subtree patterns
	/// read as their prefixes, and any other wildcard refuses the grant.
	#[test]
	fn subtree_patterns_read_as_prefixes() {
		let grant: Grant = serde_json::from_str(r#"{"publish":["alice/**"],"subscribe":["**"]}"#).unwrap();
		assert_eq!(grant, Grant::new(prefixes(&["alice"]), prefixes(&[""])));
		for json in [r#"{"publish":["alice/*"]}"#, r#"{"subscribe":["**/chat"]}"#] {
			assert!(serde_json::from_str::<Grant>(json).is_err(), "{json}");
		}
	}

	#[kio::test]
	async fn validate_refuses_nothing_unbounded_and_expired() {
		assert!(matches!(Grant::default().validate(), Err(crate::Error::UselessGrant)));
		let mut capped = Grant::default();
		capped.publish.rate = crate::Rate::from_bps(8000).ok();
		assert!(
			matches!(capped.validate(), Err(crate::Error::UselessGrant)),
			"a cap on no paths admits nothing"
		);

		let mut grant = Grant::new(prefixes(&[""]), Prefixes::default());
		grant.validate().unwrap();

		grant.revalidate = Some(Duration::from_secs(1));
		assert!(matches!(grant.validate(), Err(crate::Error::UnboundedRevalidate)));

		// Exact: no grace for an auth server whose clock runs behind.
		let now = kio::clock::wall();
		grant.expires = Some(now);
		assert!(matches!(grant.validate(), Err(crate::Error::GrantExpired)));

		grant.expires = Some(now - Duration::from_secs(1));
		assert!(matches!(grant.validate(), Err(crate::Error::GrantExpired)));

		grant.expires = Some(now + Duration::from_secs(60));
		grant.validate().unwrap();
		kio::clock::sim::advance(Duration::from_secs(60)).await;
		assert!(
			matches!(grant.validate(), Err(crate::Error::GrantExpired)),
			"expiry follows the ambient clock, not the host's"
		);

		grant.expires = Some(now + Duration::from_secs(120));
		grant.revalidate = Some(Duration::ZERO);
		assert!(matches!(grant.validate(), Err(crate::Error::ShortRevalidate)));
	}

	/// A root or mount no relay can resolve is a final refusal, as the relay would answer it.
	#[test]
	fn validate_refuses_unresolvable_root_and_mounts() {
		let mut grant = full();
		grant.expires = None;
		grant.revalidate = None;
		grant.mounts.insert(".svc".into(), ".svc/pid".into());
		grant.validate().unwrap();

		for root in ["/room", "room/", "a//b"] {
			let mut bad = grant.clone();
			bad.root = Some(root.into());
			let err = bad.validate().unwrap_err();
			assert!(err.is_final_grant(), "{root:?}: {err}");
		}
		for (at, target) in [("a//b", "c"), ("c", "/d")] {
			let mut bad = grant.clone();
			bad.mounts.insert(at.into(), target.into());
			let err = bad.validate().unwrap_err();
			assert!(err.is_final_grant(), "{at:?} -> {target:?}: {err}");
		}
	}

	#[test]
	fn validate_refuses_an_invalid_stats_label() {
		let mut grant = Grant::new(prefixes(&[""]), Prefixes::default());
		grant.label = Some("project/*".into());
		assert!(matches!(grant.validate(), Err(crate::Error::InvalidLabel(_))));
	}

	#[test]
	fn validate_refuses_an_empty_or_oversized_publisher() {
		let mut grant = Grant::new(prefixes(&[""]), Prefixes::default());
		for publisher in [String::new(), "a".repeat(super::MAX_PUBLISHER_BYTES + 1)] {
			grant.publisher = Some(publisher);
			assert!(matches!(grant.validate(), Err(crate::Error::InvalidGrant(_))));
		}
		grant.publisher = Some("opaque id / 1".into());
		grant.validate().unwrap();
	}

	#[test]
	fn validate_refuses_a_tier_a_metrics_label_would_escape() {
		let mut grant = Grant::new(prefixes(&[""]), Prefixes::default());
		for tier in ["a\"b", "a\\b", "a\nb"] {
			grant.tier = Some(tier.into());
			assert!(
				matches!(grant.validate(), Err(crate::Error::InvalidTier(_))),
				"{tier:?}"
			);
		}
		grant.tier = Some("region/sjc".into());
		grant.validate().unwrap();
	}

	/// The expiry and the instant come from one clock, so time passing before the
	/// snapshot never shortens the grant.
	#[kio::test]
	async fn deadline_is_the_exact_expiry() {
		let start = kio::clock::now();
		let now = kio::clock::wall();
		let mut grant = Grant::new(prefixes(&[""]), Prefixes::default());
		assert_eq!(grant.deadline(), None);

		grant.expires = Some(now + Duration::from_secs(10));
		kio::clock::sim::advance(Duration::from_secs(4)).await;
		assert_eq!(grant.deadline(), Some(start.saturating_add(Duration::from_secs(10))));

		grant.expires = Some(now - Duration::from_secs(1));
		assert_eq!(
			grant.deadline(),
			Some(start.saturating_add(Duration::from_secs(4))),
			"a past expiry is now, not a grace window"
		);
	}

	/// The clock's last time round-trips, and the furthest expiry the wire carries does
	/// not overflow the instant.
	#[kio::test]
	async fn the_last_expiry_fits_the_clock() {
		let mut last = Grant::new(prefixes(&[""]), Prefixes::default());
		last.expires = Some(Wall::UNIX_EPOCH.saturating_add(Duration::MAX));
		let json = serde_json::to_value(&last).unwrap();
		assert_eq!(json["expires"], 18_446_744_073u64);
		let far: Grant = serde_json::from_value(json).unwrap();
		far.validate().unwrap();
		far.deadline();
	}
}
