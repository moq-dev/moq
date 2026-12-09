use moq_net::frame::Frame as NetFrame;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use rind::{aead, hmac};
use serde_json::Value;

use crate::credential::{self, Config, Credential};
use crate::datagram::Datagram;
use crate::error::Error;
use crate::generation::{Consumer, Producer, name_key_info, name_mac_info};
use crate::group::Frame;
use crate::key::{Domain, Key};
use crate::limits::{
	DATAGRAM_KEY_SHIFT, DATAGRAM_WINDOW, KEY_LABEL, MAX_DATAGRAM_BODY, MAX_DATAGRAM_HEADER, MAX_DATAGRAM_PAYLOAD,
	MAX_DATAGRAM_PLAINTEXT, MAX_GROUPED_PAYLOAD, MAX_GROUPED_PLAINTEXT, MAX_U53, NAME_BLOCK, NAME_KEY_LABEL,
	NAME_MAC_LABEL, NAME_NONCE_LEN, PATH_LABEL, PATH_LEN, SECRET_LEN, TAG_LEN,
};
use crate::name::{Name, pad};
use crate::protect::{nonce, seal};
use crate::{Profile, datagram, group, track};

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// A millisecond datagram track.
fn timed_datagrams() -> moq_net::datagram::Info {
	moq_net::datagram::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// Raw lengths of the derived AES-128-GCM and HMAC-SHA-256 keys, which the vectors pin.
const KEY_LEN: usize = 16;
const NAME_MAC_LEN: usize = 32;
const MAX_INSTANCE: usize = 256;

const VECTORS: &str = include_str!("../../../drafts/moq-e2ee-01.json");

fn vectors() -> Value {
	serde_json::from_str(VECTORS).unwrap()
}

fn unhex(value: &str) -> Vec<u8> {
	hex::decode(value).unwrap_or_else(|_| panic!("hex: {value}"))
}

fn code(err: &Error) -> String {
	err.to_string()
}

/// Build a credential from a vector row; a wrong-length secret is refused at the type boundary.
fn credential_from(row: &Value) -> Result<Credential, String> {
	let context = Bytes::from(unhex(row["context"].as_str().unwrap_or("")));
	let kid = row["kid"].as_u64().ok_or("identity")?;
	let secret =
		<[u8; SECRET_LEN]>::try_from(unhex(row["secret"].as_str().unwrap_or(""))).map_err(|_| "invalid_secret")?;
	Credential::new(Config::new(Profile::E2ee01, context, credential::Key { kid, secret })).map_err(|err| code(&err))
}

/// A vector's instance, refused as moq-net refuses it.
fn instance_from(row: &Value) -> Result<moq_net::Identity, String> {
	row["instance"]
		.as_str()
		.unwrap()
		.parse()
		.map_err(|_| "identity".to_string())
}

fn generation_from(row: &Value) -> Result<Consumer, String> {
	credential_from(row)?
		.consume(row["broadcast"].as_str().unwrap(), instance_from(row)?)
		.map_err(|err| code(&err))
}

/// A producing generation under a vector's instance.
fn producer_from(row: &Value) -> Producer {
	credential_from(row)
		.unwrap()
		.produce(row["broadcast"].as_str().unwrap(), instance_from(row).unwrap())
		.unwrap()
}

fn domain_from(row: &Value) -> Domain {
	match row["domain"].as_u64().unwrap() {
		0 => Domain::Group,
		1 => Domain::Datagram,
		other => panic!("domain {other}"),
	}
}

fn identity_u64(value: &Value) -> Result<u64, Error> {
	match value {
		Value::String(s) => match s.as_str() {
			"NaN" | "Infinity" | "-Infinity" => Err(Error::Identity),
			other => other
				.parse::<i128>()
				.ok()
				.and_then(|n| u64::try_from(n).ok())
				.ok_or(Error::Identity),
		},
		Value::Number(n) => n.as_u64().ok_or(Error::Identity),
		_ => Err(Error::Identity),
	}
}

/// The raw key bytes the vectors pin for the object at `id`; production only derives the expanded key.
fn key_bytes(generation: &Consumer, semantic: &str, domain: Domain, id: u64) -> [u8; KEY_LEN] {
	let keys = generation.keys(semantic, domain).unwrap();
	generation.credential().expand(&keys.info(domain.index(id)).unwrap())
}

fn key(generation: &Consumer, semantic: &str, domain: Domain, id: u64) -> Key {
	generation.keys(semantic, domain).unwrap().key(id).unwrap()
}

fn semantic_from(row: &Value) -> String {
	let bytes = unhex(row["semantic_name_bytes"].as_str().unwrap());
	assert_eq!(bytes, row["semantic_name"].as_str().unwrap().as_bytes());
	String::from_utf8(bytes).unwrap()
}

#[test]
fn constants_match_vectors() {
	let v = vectors();
	assert_eq!(v["profile"], Profile::E2ee01.as_str());
	let c = &v["constants"];
	assert_eq!(c["salt"], hex::encode(Profile::E2ee01.as_str()));
	assert_eq!(c["path_label"], hex::encode(PATH_LABEL));
	assert_eq!(c["name_mac_label"], hex::encode(NAME_MAC_LABEL));
	assert_eq!(c["name_key_label"], hex::encode(NAME_KEY_LABEL));
	assert_eq!(c["key_label"], hex::encode(KEY_LABEL));
	assert_eq!(c["domain_group"], Domain::Group as u8);
	assert_eq!(c["domain_datagram"], Domain::Datagram as u8);
	assert_eq!(c["datagram_key_shift"], DATAGRAM_KEY_SHIFT);
	assert_eq!(c["tag_len"], TAG_LEN);
	assert_eq!(c["key_len"], KEY_LEN);
	assert_eq!(KEY_LEN, aead::AES_128_GCM.key_len());
	assert_eq!(c["path_len"], PATH_LEN);
	assert_eq!(c["name_mac_len"], NAME_MAC_LEN);
	assert_eq!(NAME_MAC_LEN, hmac::HMAC_SHA256.tag_len());
	assert_eq!(c["name_nonce_len"], NAME_NONCE_LEN);
	assert_eq!(c["name_block"], NAME_BLOCK);
	assert_eq!(c["max_instance"], MAX_INSTANCE);
	assert!("a".repeat(MAX_INSTANCE).parse::<moq_net::Identity>().is_ok());
	assert_eq!(c["max_u53"], MAX_U53);
	assert_eq!(c["max_u32"], u32::MAX);
	assert_eq!(c["max_grouped_payload"], MAX_GROUPED_PAYLOAD);
	assert_eq!(c["max_grouped_plaintext"], MAX_GROUPED_PLAINTEXT);
	assert_eq!(c["max_datagram_body"], MAX_DATAGRAM_BODY);
	assert_eq!(c["max_datagram_header"], MAX_DATAGRAM_HEADER);
	assert_eq!(c["max_datagram_payload"], MAX_DATAGRAM_PAYLOAD);
	assert_eq!(c["max_datagram_plaintext"], MAX_DATAGRAM_PLAINTEXT);
}

#[test]
fn path_vectors() {
	for row in vectors()["paths"].as_array().unwrap() {
		let cred = credential_from(row).unwrap();
		let broadcast = row["broadcast"].as_str().unwrap();
		assert_eq!(hex::encode(broadcast), row["broadcast_bytes"]);
		assert_eq!(hex::encode(cred.prk_bytes()), row["prk"], "{}", row["id"]);
		assert_eq!(hex::encode(cred.path_info(broadcast).unwrap()), row["path_info"]);
		let path = cred.path(broadcast).unwrap();
		assert_eq!(path.as_str(), row["opaque"]);
		assert_eq!(
			hex::encode(URL_SAFE_NO_PAD.decode(path.as_str()).unwrap()),
			row["path_material"]
		);
	}
}

#[test]
fn derivation_vectors() {
	for row in vectors()["derivation"].as_array().unwrap() {
		let id = &row["id"];
		let generation = generation_from(row).unwrap();
		let cred = generation.credential();
		let semantic = semantic_from(row);
		assert_eq!(hex::encode(cred.prk_bytes()), row["prk"], "{id}");
		assert_eq!(hex::encode(generation.scope()), row["scope"], "{id}");
		let mac_info = name_mac_info(generation.scope());
		assert_eq!(hex::encode(&mac_info), row["name_mac_info"], "{id}");
		assert_eq!(
			hex::encode(cred.expand::<NAME_MAC_LEN>(&mac_info)),
			row["name_mac"],
			"{id}"
		);
		let key_info = name_key_info(generation.scope());
		assert_eq!(hex::encode(&key_info), row["name_key_info"], "{id}");
		assert_eq!(hex::encode(cred.expand::<KEY_LEN>(&key_info)), row["name_key"], "{id}");
		assert_eq!(hex::encode(pad(semantic.as_bytes()).unwrap()), row["padded"], "{id}");
		let name = generation.name(&semantic).unwrap();
		assert_eq!(name.as_str(), row["physical_name"], "{id}");
		let material = URL_SAFE_NO_PAD.decode(name.as_str()).unwrap();
		assert_eq!(hex::encode(&material[..NAME_NONCE_LEN]), row["name_nonce"], "{id}");
		let domain = domain_from(row);
		let group = row["group"].as_u64().unwrap();
		assert_eq!(domain.index(group), row["index"].as_u64().unwrap(), "{id}");
		let keys = generation.keys(&semantic, domain).unwrap();
		assert_eq!(
			hex::encode(keys.info(domain.index(group)).unwrap()),
			row["key_info"],
			"{id}"
		);
		assert_eq!(
			hex::encode(key_bytes(&generation, &semantic, domain, group)),
			row["key"],
			"{id}"
		);
	}
}

#[test]
fn naming_vectors() {
	let v = vectors();
	for row in v["naming"].as_array().unwrap() {
		let id = &row["id"];
		let semantic = semantic_from(row);
		let mut generation = v["generation"].clone();
		generation["broadcast"] = row["broadcast"].clone();
		generation["instance"] = row["instance"].clone();
		let producer = producer_from(&generation);
		assert_eq!(hex::encode(pad(semantic.as_bytes()).unwrap()), row["padded"], "{id}");
		let name = producer.name(&semantic).unwrap();
		assert_eq!(name.as_str(), row["physical_name"], "{id}");
		// The producer recovers the semantic name from the physical one alone.
		let parsed: Name = row["physical_name"].as_str().unwrap().parse().unwrap();
		assert_eq!(producer.open(&parsed).unwrap(), semantic, "{id}");
	}
}

fn payload_row(row: &Value) {
	let id = &row["id"];
	let generation = generation_from(row).unwrap();
	let semantic = row["semantic_name"].as_str().unwrap();
	let name = generation.name(semantic).unwrap();
	assert_eq!(name.as_str(), row["physical_name"], "{id}");
	let domain = domain_from(row);
	let group = row["group"].as_u64().unwrap();
	assert_eq!(domain.index(group), row["index"].as_u64().unwrap(), "{id}");
	assert_eq!(
		hex::encode(key_bytes(&generation, semantic, domain, group)),
		row["key"],
		"{id}"
	);
	let key = key(&generation, semantic, domain, group);
	let frame = row["frame"].as_u64().unwrap();
	assert_eq!(hex::encode(nonce(group, frame).unwrap()), row["nonce"], "{id}");
	let plaintext = unhex(row["plaintext"].as_str().unwrap());
	let limit = row["payload_limit"].as_u64().unwrap() as usize;
	let payload = key.seal(group, frame, &plaintext, limit).unwrap();
	assert_eq!(hex::encode(&payload), row["payload"], "{id}");
	let opened = key.open(group, frame, &payload, limit).unwrap();
	assert_eq!(&opened[..], &plaintext[..]);
}

#[test]
fn group_vectors() {
	for row in vectors()["groups"].as_array().unwrap() {
		payload_row(row);
	}
}

#[test]
fn datagram_vectors() {
	for row in vectors()["datagrams"].as_array().unwrap() {
		assert_eq!(row["payload_limit"], MAX_DATAGRAM_PAYLOAD);
		payload_row(row);
	}
}

#[test]
fn negative_vectors() {
	let v = vectors();
	let secret = <[u8; SECRET_LEN]>::try_from(unhex(v["generation"]["secret"].as_str().unwrap())).unwrap();
	let cred = credential_from(&v["generation"]).unwrap();
	for row in v["negative"].as_array().unwrap() {
		let id = row["id"].as_str().unwrap();
		let expected = row["error"].as_str().unwrap();
		let got = match row["operation"].as_str().unwrap() {
			"open" => {
				let generation = generation_from(&row["generation"]).unwrap();
				let semantic = row["semantic_name"].as_str().unwrap();
				let domain = domain_from(row);
				let group = row["group"].as_u64().unwrap();
				assert_eq!(hex::encode(key_bytes(&generation, semantic, domain, group)), row["key"]);
				let key = key(&generation, semantic, domain, group);
				let frame = row["frame"].as_u64().unwrap();
				let payload = unhex(row["payload"].as_str().unwrap());
				let limit = row["payload_limit"].as_u64().unwrap() as usize;
				code(&key.open(group, frame, &payload, limit).unwrap_err())
			}
			"identity" => match (identity_u64(&row["group"]), identity_u64(&row["frame"])) {
				(Ok(g), Ok(f)) => code(&nonce(g, f).err().unwrap_or_else(|| panic!("{id} should fail"))),
				(Err(e), _) | (_, Err(e)) => code(&e),
			},
			"generation" => generation_from(&row["generation"]).map(|_| ()).unwrap_err(),
			"profile" => code(&row["profile"].as_str().unwrap().parse::<Profile>().unwrap_err()),
			"name" => {
				let producer = producer_from(&row["generation"]);
				let opened = row["physical_name"]
					.as_str()
					.unwrap()
					.parse::<Name>()
					.and_then(|name| producer.open(&name));
				code(&opened.unwrap_err())
			}
			"bytes" => {
				let len = row["length"].as_u64().unwrap() as usize;
				let data = String::from_utf8(vec![b'a'; len]).unwrap();
				let instance = instance_from(&v["generation"]).unwrap();
				match row["field"].as_str().unwrap() {
					"context" => {
						Credential::new(Config::new(Profile::E2ee01, data, credential::Key { kid: 7, secret }))
							.map(|_| ())
							.map_err(|err| code(&err))
							.unwrap_err()
					}
					"broadcast" => {
						let produced = code(&cred.produce(&data, instance.clone()).unwrap_err());
						assert_eq!(code(&cred.consume(&data, instance).unwrap_err()), produced);
						assert_eq!(code(&cred.path(&data).unwrap_err()), produced);
						produced
					}
					"semantic_name" => {
						let generation = cred.produce("meeting.hang", instance).unwrap();
						code(&generation.name(&data).unwrap_err())
					}
					other => panic!("unknown bytes field {other}"),
				}
			}
			"protect" => {
				let key = aead::Key::new(&aead::AES_128_GCM, &unhex(row["key"].as_str().unwrap())).unwrap();
				let group = row["group"].as_u64().unwrap();
				let frame = row["frame"].as_u64().unwrap();
				let plaintext = vec![0u8; row["plaintext_len"].as_u64().unwrap() as usize];
				let limit = row["payload_limit"].as_u64().unwrap() as usize;
				code(&seal(&key, group, frame, &plaintext, limit).unwrap_err())
			}
			other => panic!("unknown operation {other}"),
		};
		assert_eq!(got, expected, "{id}");
	}
}

fn test_secret() -> [u8; SECRET_LEN] {
	*b"moq-e2ee-01 test secret!!!!!!!!!"
}

fn test_credential() -> Credential {
	Credential::new(Config::new(
		Profile::E2ee01,
		Bytes::from_static(b"example.com/meeting-123"),
		credential::Key {
			kid: 7,
			secret: test_secret(),
		},
	))
	.unwrap()
}

fn test_generation() -> Producer {
	test_credential().produce("meeting.hang", None).unwrap()
}

fn consume(generation: &Producer) -> Consumer {
	generation
		.credential()
		.consume(generation.broadcast(), generation.instance().clone())
		.unwrap()
}

/// Every group the track holds, as history, so none goes stale and none waits on a live edge,
/// oldest first.
fn subscribe_all() -> moq_net::track::Subscription {
	moq_net::track::Subscription::default()
		.with_ranges([moq_net::track::Range::ALL.with_order(moq_net::track::Order::Ascending)])
}

/// A track whose superseded groups stay fresh, so [`subscribe_all`] reads every group.
fn net_track(name: &str) -> moq_net::track::Producer {
	moq_net::broadcast::Info::new()
		.produce()
		.create_track(name, timed().with_max_age(None))
		.unwrap()
}

/// Run `create` under a frozen manual clock. A datagram track ages its datagrams on the clock
/// it captured when created, so one created here expires nothing as the host stalls.
fn frozen<T>(create: impl FnOnce() -> T) -> T {
	let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
	let _clock = kio::clock::Manual::new().install(runtime.handle());
	let _entered = runtime.enter();
	create()
}

/// A millisecond datagram track named `name`, in a broadcast of its own, on a frozen clock.
fn datagram_track(name: &str) -> moq_net::datagram::Producer {
	frozen(|| {
		moq_net::broadcast::Info::new()
			.produce()
			.create_datagrams(name, timed_datagrams())
			.unwrap()
	})
}

struct Pair {
	semantic: String,
	generation: Consumer,
	net: moq_net::track::Producer,
	producer: track::Producer,
	consumer: track::Subscriber,
}

fn pair(semantic: &str) -> Pair {
	let generation = test_generation();
	let net = net_track(generation.name(semantic).unwrap().as_str());
	let producer = generation.produce(net.clone(), semantic).unwrap();
	let consuming = consume(&generation);
	let consumer = consuming.consume(net.subscribe(subscribe_all()), semantic).unwrap();
	Pair {
		semantic: semantic.to_string(),
		generation: consuming,
		net,
		producer,
		consumer,
	}
}

struct DatagramPair {
	semantic: String,
	generation: Consumer,
	net: moq_net::datagram::Producer,
	producer: datagram::Producer,
	consumer: datagram::Consumer,
}

fn datagram_pair(semantic: &str) -> DatagramPair {
	let generation = test_generation();
	let net = datagram_track(generation.name(semantic).unwrap().as_str());
	let producer = generation.produce_datagrams(net.clone(), semantic).unwrap();
	let consuming = consume(&generation);
	let consumer = consuming.consume_datagrams(net.consume(), semantic).unwrap();
	DatagramPair {
		semantic: semantic.to_string(),
		generation: consuming,
		net,
		producer,
		consumer,
	}
}

impl DatagramPair {
	/// Send `payload` raw, the way a relay could.
	fn inject(&mut self, timestamp: moq_net::Timestamp, payload: impl Into<Bytes>) {
		self.net
			.write(moq_net::datagram::Datagram::new(timestamp, payload.into()))
			.unwrap();
	}

	/// Seal `plaintext` at `timestamp` under this track's datagram key, as the producer would.
	fn seal(&self, timestamp: u64, plaintext: &[u8]) -> Bytes {
		datagram_ciphertext(&self.generation, &self.semantic, timestamp, plaintext)
	}

	fn write(&mut self, timestamp: u64, payload: &'static [u8]) -> crate::Result<()> {
		self.producer.write(Datagram::new(ms(timestamp), payload))
	}
}

fn ms(value: u64) -> moq_net::Timestamp {
	moq_net::Timestamp::from_millis(value).unwrap()
}

fn frame(timestamp: u64, payload: &'static [u8]) -> Frame {
	Frame::new(ms(timestamp), payload)
}

fn recv_group(consumer: &mut track::Subscriber) -> group::Consumer {
	match consumer.poll_recv_group(&kio::Waiter::noop()) {
		Poll::Ready(Ok(Some(group))) => group,
		other => panic!("expected group, got {other:?}"),
	}
}

fn read_frame(consumer: &mut group::Consumer) -> Frame {
	match consumer.poll_read_frame(&kio::Waiter::noop()) {
		Poll::Ready(Ok(Some(frame))) => frame,
		other => panic!("expected frame, got {other:?}"),
	}
}

fn recv_datagram(consumer: &mut datagram::Consumer) -> Datagram {
	match consumer.poll_recv(&kio::Waiter::noop()) {
		Poll::Ready(Ok(Some(datagram))) => datagram,
		other => panic!("expected a datagram, got {other:?}"),
	}
}

fn datagram_ciphertext(generation: &Consumer, semantic: &str, timestamp: u64, plaintext: &[u8]) -> Bytes {
	key(generation, semantic, Domain::Datagram, timestamp)
		.seal(timestamp, 0, plaintext, MAX_DATAGRAM_PAYLOAD)
		.unwrap()
}

fn grouped_ciphertext(generation: &Consumer, semantic: &str, start: u64, index: u64, plaintext: &[u8]) -> Bytes {
	key(generation, semantic, Domain::Group, start)
		.seal(start, index, plaintext, MAX_GROUPED_PAYLOAD)
		.unwrap()
}

#[test]
fn path_is_opaque() {
	let path = test_credential().path("meeting.hang").unwrap();
	assert_eq!(path.as_str().len(), 22);
	assert!(!path.as_str().contains("meeting"));
}

#[test]
fn grouped_roundtrip() {
	let mut pair = pair("video");
	let mut group = pair.producer.append_group(frame(1, b"frame-zero")).unwrap();
	assert_eq!(group.start(), 1);
	group.write_frame(frame(2, b"frame-one")).unwrap();
	assert_eq!(group.next_frame(), 2);
	group.finish().unwrap();

	let mut group = recv_group(&mut pair.consumer);
	assert_eq!(group.start(), 1);
	assert_eq!(read_frame(&mut group).payload, &b"frame-zero"[..]);
	assert_eq!(read_frame(&mut group).payload, &b"frame-one"[..]);
	assert!(matches!(
		group.poll_read_frame(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
}

/// Frame `2^32 - 1` is the last valid index: it seals, and the one after it is `identity`.
#[test]
fn grouped_frames_reach_u32_max() {
	let pair = pair("video");
	let mut group = pair.producer.append_group(frame(1, b"frame-zero")).unwrap();
	group.skip_to(u32::MAX);
	group.write_frame(frame(2, b"last")).unwrap();
	assert_eq!(group.next_frame(), u32::MAX);
	assert_eq!(
		group.write_frame(frame(3, b"past")).unwrap_err().to_string(),
		"identity"
	);
	assert_eq!(group.next_frame(), u32::MAX);
}

/// Each group seals under a key of its own, so the same frame in two groups differs beyond the
/// nonce, and a group's ciphertext does not open as another's.
#[test]
fn each_group_has_its_own_key() {
	let generation = consume(&test_generation());
	assert_ne!(
		key_bytes(&generation, "video", Domain::Group, 1),
		key_bytes(&generation, "video", Domain::Group, 2)
	);
	let sealed = grouped_ciphertext(&generation, "video", 1, 0, b"same");
	assert_eq!(
		key(&generation, "video", Domain::Group, 2)
			.open(1, 0, &sealed, MAX_GROUPED_PAYLOAD)
			.unwrap_err()
			.to_string(),
		"authentication"
	);
}

/// One run of `2^16` datagram timestamps shares a key, and the next run takes another.
#[test]
fn datagram_runs_share_a_key() {
	let generation = consume(&test_generation());
	let run = 1 << DATAGRAM_KEY_SHIFT;
	let key = |id| key_bytes(&generation, "audio", Domain::Datagram, id);
	assert_eq!(key(0), key(run - 1));
	assert_ne!(key(run - 1), key(run));
	assert_eq!(key(run), key(2 * run - 1));
}

#[test]
fn datagram_roundtrip() {
	let mut pair = datagram_pair("audio");
	pair.write(5, b"opus").unwrap();
	let datagram = recv_datagram(&mut pair.consumer);
	assert_eq!(datagram.timestamp, ms(5));
	assert_eq!(&datagram.payload[..], b"opus");
}

/// A reader crossing into the next run of timestamps derives that run's key, and one that skips
/// back to an earlier run still opens it.
#[test]
fn datagrams_cross_runs() {
	let mut pair = datagram_pair("audio");
	let run = 1 << DATAGRAM_KEY_SHIFT;
	for timestamp in [1, run - 1, run, 3 * run + 7] {
		pair.write(timestamp, b"x").unwrap();
		assert_eq!(recv_datagram(&mut pair.consumer).timestamp, ms(timestamp));
	}
	// Reordered into an earlier run, as a relay may deliver it.
	let late = pair.seal(run + 1, b"late");
	pair.inject(ms(run + 1), late);
	assert_eq!(&recv_datagram(&mut pair.consumer).payload[..], b"late");
	assert_eq!(pair.consumer.rejected(), 0);
}

#[test]
fn group_starts_only_rise() {
	let pair = pair("video");
	assert_eq!(pair.producer.append_group(frame(0, b"")).unwrap().start(), 0);
	assert_eq!(pair.producer.append_group(frame(5, b"")).unwrap().start(), 5);
	assert_eq!(pair.producer.append_group(frame(6, b"")).unwrap().start(), 6);
	for start in [6, 3] {
		assert_eq!(
			pair.producer
				.append_group(frame(start, b""))
				.map(|_| ())
				.unwrap_err()
				.to_string(),
			"reuse"
		);
	}
	assert_eq!(
		pair.producer
			.append_group(frame(MAX_U53 + 1, b""))
			.map(|_| ())
			.unwrap_err()
			.to_string(),
		"identity"
	);
}

#[test]
fn datagram_timestamps_only_rise() {
	let mut pair = datagram_pair("audio");
	pair.write(0, b"x").unwrap();
	pair.write(5, b"x").unwrap();
	pair.write(6, b"x").unwrap();
	for timestamp in [6, 3] {
		assert_eq!(pair.write(timestamp, b"x").unwrap_err().to_string(), "reuse");
	}
	assert_eq!(pair.write(MAX_U53 + 1, b"x").unwrap_err().to_string(), "identity");
	// Refused before encryption: only the three writes reached the wire.
	for timestamp in [0, 5, 6] {
		assert_eq!(recv_datagram(&mut pair.consumer).timestamp, ms(timestamp));
	}
	assert!(pair.consumer.poll_recv(&kio::Waiter::noop()).is_pending());
}

#[test]
fn oversize_datagram_keeps_the_timestamp() {
	let mut pair = datagram_pair("audio");
	let big = vec![0u8; MAX_DATAGRAM_PLAINTEXT + 1];
	assert_eq!(
		pair.producer.write(Datagram::new(ms(1), big)).unwrap_err().to_string(),
		"oversize"
	);
	let max = vec![0u8; MAX_DATAGRAM_PLAINTEXT];
	pair.producer.write(Datagram::new(ms(1), max)).unwrap();
}

/// A scale-less datagram track keys its datagrams by their bare unscaled timestamp.
#[test]
fn scale_less_datagrams_write_at_their_unscaled_key() {
	let generation = test_generation();
	let net = frozen(|| {
		moq_net::broadcast::Info::new()
			.produce()
			.create_datagrams(
				generation.name("events").unwrap().as_str(),
				moq_net::datagram::Info::default(),
			)
			.unwrap()
	});
	let mut producer = generation.produce_datagrams(net.clone(), "events").unwrap();
	let mut consumer = consume(&generation).consume_datagrams(net.consume(), "events").unwrap();
	let unscaled = moq_net::Timestamp::unscaled;
	producer.write(Datagram::new(unscaled(5), &b"five"[..])).unwrap();
	let err = producer.write(Datagram::new(ms(7), &b"x"[..])).unwrap_err();
	assert!(
		matches!(
			err,
			Error::Net(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))
		),
		"{err:?}"
	);
	// A refused timestamp allocates nothing.
	producer.write(Datagram::new(unscaled(6), &b"six"[..])).unwrap();
	for (key, payload) in [(5, b"five".as_slice()), (6, b"six".as_slice())] {
		let datagram = recv_datagram(&mut consumer);
		assert_eq!(datagram.timestamp, unscaled(key));
		assert_eq!(&datagram.payload[..], payload);
	}
}

#[test]
fn refused_datagram_timestamp_keeps_the_key() {
	let mut pair = datagram_pair("audio");
	// (2^61-1) seconds overflows conversion to the milli-scale track.
	let huge = moq_net::Timestamp::from_secs((1 << 61) - 1).unwrap();
	for timestamp in [moq_net::Timestamp::unscaled(0), huge] {
		let err = pair.producer.write(Datagram::new(timestamp, &b"x"[..])).unwrap_err();
		assert!(
			matches!(
				err,
				Error::Net(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))
			),
			"{err:?}"
		);
	}
	pair.write(0, b"x").unwrap();
}

#[test]
fn one_name_keys_its_stream_and_datagram_tracks_apart() {
	let generation = test_generation();
	let name = generation.name("audio").unwrap();
	let broadcast = moq_net::broadcast::Info::new().produce();
	let net = broadcast.create_track(name.as_str(), timed()).unwrap();
	let net_datagrams = frozen(|| broadcast.create_datagrams(name.as_str(), timed_datagrams()).unwrap());
	let track = generation.produce(net.clone(), "audio").unwrap();
	let mut datagrams = generation.produce_datagrams(net_datagrams.clone(), "audio").unwrap();
	assert_eq!(track.physical(), datagrams.physical());
	assert_eq!(track.name(), datagrams.name());

	let consuming = consume(&generation);
	let mut track_reader = consuming.consume(net.subscribe(subscribe_all()), "audio").unwrap();
	let mut datagram_reader = consuming.consume_datagrams(net_datagrams.consume(), "audio").unwrap();

	// The same plaintext at the same identity in each kind: group 0 frame 0, and datagram 0.
	let group = track.append_group(frame(0, b"same")).unwrap();
	group.finish().unwrap();
	datagrams.write(Datagram::new(ms(0), &b"same"[..])).unwrap();
	assert_eq!(read_frame(&mut recv_group(&mut track_reader)).payload, &b"same"[..]);
	let datagram = recv_datagram(&mut datagram_reader);
	assert_eq!(datagram.timestamp, ms(0));
	assert_eq!(&datagram.payload[..], b"same");

	// Only the domain separates the two keys, and neither ciphertext opens as the other.
	let sealed_frame = grouped_ciphertext(&consuming, "audio", 0, 0, b"same");
	let sealed = datagram_ciphertext(&consuming, "audio", 0, b"same");
	assert_ne!(sealed_frame, sealed);

	let forged = net_track(name.as_str());
	let mut reader = consuming.consume(forged.subscribe(subscribe_all()), "audio").unwrap();
	forged
		.append_group(NetFrame::new(ms(0), sealed))
		.unwrap()
		.finish()
		.unwrap();
	assert_eq!(
		recv_group(&mut reader)
			.poll_read_frame(&kio::Waiter::noop())
			.map(|r| r.unwrap_err().to_string()),
		Poll::Ready("authentication".to_string())
	);

	let mut forged = datagram_track(name.as_str());
	let mut reader = consuming.consume_datagrams(forged.consume(), "audio").unwrap();
	forged
		.write(moq_net::datagram::Datagram::new(ms(0), sealed_frame))
		.unwrap();
	assert!(reader.poll_recv(&kio::Waiter::noop()).is_pending());
	assert_eq!(reader.rejected(), 1);
}

#[test]
fn reproduced_track_resumes_above_its_marks() {
	let generation = test_generation();
	let name = generation.name("video").unwrap();
	let net = net_track(name.as_str());
	let producer = generation.produce(net.clone(), "video").unwrap();
	assert_eq!(producer.physical(), name.as_str());
	assert_eq!(producer.name(), "video");
	producer.append_group(frame(4, b"")).unwrap();
	drop(producer);

	// A clone of the generation reopening the name, on any output, resumes above its marks.
	let again = generation.clone().produce(net_track(name.as_str()), "video").unwrap();
	for start in [0, 4] {
		assert_eq!(
			again
				.append_group(frame(start, b""))
				.map(|_| ())
				.unwrap_err()
				.to_string(),
			"reuse"
		);
	}
	assert_eq!(again.append_group(frame(5, b"")).unwrap().start(), 5);
	// Two live producers of the name share one start namespace.
	let other = generation.produce(net_track(name.as_str()), "video").unwrap();
	assert_eq!(
		other.append_group(frame(5, b"")).map(|_| ()).unwrap_err().to_string(),
		"reuse"
	);
	assert_eq!(other.append_group(frame(6, b"")).unwrap().start(), 6);
	assert_eq!(
		again.append_group(frame(6, b"")).map(|_| ()).unwrap_err().to_string(),
		"reuse"
	);

	// A datagram track of the name has timestamps of its own, and resumes above them too.
	let datagrams = || {
		generation
			.produce_datagrams(datagram_track(name.as_str()), "video")
			.unwrap()
	};
	let mut first = datagrams();
	first.write(Datagram::new(ms(0), &b"x"[..])).unwrap();
	drop(first);
	let mut second = datagrams();
	assert_eq!(
		second.write(Datagram::new(ms(0), &b"x"[..])).unwrap_err().to_string(),
		"reuse"
	);
	second.write(Datagram::new(ms(1), &b"x"[..])).unwrap();

	// A new instance is a new publisher.
	let fresh = generation.credential().produce("meeting.hang", None).unwrap();
	let fresh = fresh
		.produce(net_track(fresh.name("video").unwrap().as_str()), "video")
		.unwrap();
	assert_eq!(fresh.append_group(frame(0, b"")).unwrap().start(), 0);
	// Consuming never claims.
	consume(&generation)
		.consume(net.subscribe(subscribe_all()), "video")
		.unwrap();
	assert_eq!(generation.claims(), 2);
}

#[test]
fn refused_track_is_dropped() {
	let generation = test_generation();
	let net = net_track(generation.name("video").unwrap().as_str());
	let demand = net.demand();
	let unnameable = "x".repeat(65536);
	assert_eq!(
		generation
			.produce(net, &unnameable)
			.map(|_| ())
			.unwrap_err()
			.to_string(),
		"identity"
	);
	assert!(matches!(demand.poll_closed(&kio::Waiter::noop()), Poll::Ready(Ok(()))));
}

/// An application protects a single track it already holds, under a name both ends agree on,
/// without the broadcast wrapper choosing the track's wire name.
#[test]
fn a_plain_named_track_is_protected_alone() {
	let generation = test_generation();
	let net = net_track("control");
	let producer = generation.produce(net.clone(), "control").unwrap();
	assert_eq!(producer.physical(), "control");
	let mut subscriber = consume(&generation)
		.consume(net.subscribe(subscribe_all()), "control")
		.unwrap();
	assert_eq!(subscriber.physical(), "control");
	producer.append_group(frame(1, b"command")).unwrap().finish().unwrap();
	assert_eq!(read_frame(&mut recv_group(&mut subscriber)).payload, &b"command"[..]);

	// The key binds the semantic name both ends pass, not the wire name.
	let mut other = consume(&generation)
		.consume(net.subscribe(subscribe_all()), "status")
		.unwrap();
	assert_eq!(
		recv_group(&mut other)
			.poll_read_frame(&kio::Waiter::noop())
			.map(|r| r.unwrap_err().to_string()),
		Poll::Ready("authentication".to_string())
	);

	// A datagram track the same way.
	let net = datagram_track("pings");
	let mut producer = generation.produce_datagrams(net.clone(), "pings").unwrap();
	let mut reader = consume(&generation).consume_datagrams(net.consume(), "pings").unwrap();
	producer.write(Datagram::new(ms(3), &b"ping"[..])).unwrap();
	assert_eq!(&recv_datagram(&mut reader).payload[..], b"ping");
}

/// One broadcast seen through the wrappers and, raw, the way a relay sees it.
struct Protected {
	producer: crate::broadcast::Producer,
	consumer: crate::broadcast::Consumer,
	raw: moq_net::broadcast::Consumer,
}

fn protected() -> Protected {
	let generation = test_generation();
	let net = moq_net::broadcast::Info::new().produce();
	Protected {
		consumer: crate::broadcast::Consumer::new(net.consume(), consume(&generation)),
		raw: net.consume(),
		producer: crate::broadcast::Producer::new(net, generation),
	}
}

fn subscribe(consumer: &crate::broadcast::Consumer, semantic: &str) -> kio::Pending<track::Subscribing> {
	consumer.track(semantic).unwrap().subscribe(subscribe_all())
}

fn resolve(subscribing: &kio::Pending<track::Subscribing>) -> Result<track::Subscriber, Error> {
	match subscribing.poll_ok(&kio::Waiter::noop()) {
		Poll::Ready(res) => res,
		Poll::Pending => panic!("subscription still pending"),
	}
}

#[test]
fn broadcast_speaks_semantic_names() {
	let protected = protected();
	let video = protected
		.producer
		.create_track("video", timed())
		.unwrap()
		.expect("a free name");
	let physical = protected.producer.generation().name("video").unwrap();
	assert_eq!(video.name(), "video");
	assert_eq!(video.physical(), physical.as_str());

	let track = protected.consumer.track("video").unwrap();
	assert_eq!(track.name(), "video");
	assert_eq!(track.physical(), physical.as_str());
	let mut reader = resolve(&track.subscribe(subscribe_all())).unwrap();
	assert_eq!(reader.name(), "video");
	let group = video.append_group(frame(1, b"frame")).unwrap();
	group.finish().unwrap();
	assert_eq!(read_frame(&mut recv_group(&mut reader)).payload, &b"frame"[..]);

	// The relay's view holds only the physical name.
	assert!(protected.raw.track(physical.as_str()).is_ok());
	assert!(matches!(
		protected.raw.track("video"),
		Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))
	));
	// A track nobody created fails like any missing track.
	assert!(matches!(
		protected.consumer.track("audio"),
		Err(Error::Net(moq_net::Error::Stream(moq_net::StreamError::NotFound)))
	));
}

/// A relay answering a request for one broadcast with another broadcast's instance and tracks
/// under the same credential is refused: both the names and the keys bind the broadcast.
#[test]
fn another_broadcast_under_the_same_credential_is_refused() {
	let credential = test_credential();
	let meeting = credential.produce("meeting.hang", None).unwrap();
	let lobby = credential.produce("lobby.hang", None).unwrap();

	// The lobby's real broadcast, served where the meeting was asked for.
	let net = moq_net::broadcast::Info::new().produce();
	let lobby_producer = crate::broadcast::Producer::new(net.clone(), lobby.clone());
	let video = lobby_producer
		.create_track("video", timed().with_max_age(None))
		.unwrap()
		.expect("a free name");
	video.append_group(frame(1, b"lobby")).unwrap().finish().unwrap();

	// The meeting's subscriber binds the instance the relay presents: the lobby's.
	let swapped = credential.consume("meeting.hang", lobby.instance().clone()).unwrap();
	assert_ne!(
		swapped.name("video").unwrap(),
		lobby.name("video").unwrap(),
		"the names bind the broadcast"
	);
	let consumer = crate::broadcast::Consumer::new(net.consume(), swapped.clone());
	assert!(matches!(
		consumer.track("video"),
		Err(Error::Net(moq_net::Error::Stream(moq_net::StreamError::NotFound)))
	));

	// Renaming the lobby's track to the name the subscriber asks for still does not open.
	let renamed = net
		.create_track(swapped.name("video").unwrap().as_str(), timed().with_max_age(None))
		.unwrap();
	renamed
		.append_group(NetFrame::new(
			ms(1),
			grouped_ciphertext(&consume(&lobby), "video", 1, 0, b"lobby"),
		))
		.unwrap()
		.finish()
		.unwrap();
	let mut reader = resolve(&subscribe(&consumer, "video")).unwrap();
	assert_eq!(
		recv_group(&mut reader)
			.poll_read_frame(&kio::Waiter::noop())
			.map(|r| r.unwrap_err().to_string()),
		Poll::Ready("authentication".to_string())
	);

	// The meeting's own instance does not open the lobby either.
	assert_ne!(
		key_bytes(&consume(&meeting), "video", Domain::Group, 1),
		key_bytes(&consume(&lobby), "video", Domain::Group, 1)
	);
}

#[test]
fn a_stable_instance_derives_the_same_names_and_keys() {
	let credential = test_credential();
	let instance: moq_net::Identity = "device-7".parse().unwrap();
	let first = credential.produce("meeting.hang", instance.clone()).unwrap();
	let second = credential.produce("meeting.hang", instance.clone()).unwrap();
	assert_eq!(first.instance(), &instance);
	assert_eq!(first.name("video").unwrap(), second.name("video").unwrap());
	assert_eq!(
		key_bytes(&consume(&first), "video", Domain::Group, 9),
		key_bytes(&consume(&second), "video", Domain::Group, 9)
	);
	// The two share claims, so neither can reuse a start the other wrote.
	let video = first
		.produce(net_track(first.name("video").unwrap().as_str()), "video")
		.unwrap();
	video.append_group(frame(5, b"first")).unwrap();
	let again = second
		.produce(net_track(second.name("video").unwrap().as_str()), "video")
		.unwrap();
	assert_eq!(
		again
			.append_group(frame(5, b"second"))
			.map(|_| ())
			.unwrap_err()
			.to_string(),
		"reuse"
	);
	again.append_group(frame(6, b"second")).unwrap();
	// Another broadcast under the same instance has keys and claims of its own.
	let lobby = credential.produce("lobby.hang", instance.clone()).unwrap();
	let lobby_video = lobby
		.produce(net_track(lobby.name("video").unwrap().as_str()), "video")
		.unwrap();
	lobby_video.append_group(frame(5, b"lobby")).unwrap();

	// A fresh instance per producer when none is named.
	let a = credential.produce("meeting.hang", None).unwrap();
	let b = credential.produce("meeting.hang", None).unwrap();
	assert_ne!(a.instance(), b.instance());
	assert_ne!(a.name("video").unwrap(), b.name("video").unwrap());
}

/// A writer that outlives its generation keeps the scope's claims, so a generation produced again
/// for the same broadcast and instance resumes above it.
#[test]
fn a_writer_keeps_its_scope_claimed() {
	let credential = test_credential();
	let instance: moq_net::Identity = "device-8".parse().unwrap();
	let produce = || credential.produce("meeting.hang", instance.clone()).unwrap();
	let video = |generation: &Producer| {
		generation
			.produce(net_track(generation.name("video").unwrap().as_str()), "video")
			.unwrap()
	};
	let reuse = |track: &track::Producer, start| {
		assert_eq!(
			track
				.append_group(frame(start, b""))
				.map(|_| ())
				.unwrap_err()
				.to_string(),
			"reuse"
		);
	};

	let generation = produce();
	let first = video(&generation);
	let group = first.append_group(frame(5, b"first")).unwrap();
	let mut voice = generation
		.produce_datagrams(datagram_track(generation.name("voice").unwrap().as_str()), "voice")
		.unwrap();
	voice.write(Datagram::new(ms(7), &b"opus"[..])).unwrap();
	drop(generation);

	// The track and datagram writers outlive their generation.
	let again = produce();
	reuse(&video(&again), 5);
	let mut datagrams = again
		.produce_datagrams(datagram_track(again.name("voice").unwrap().as_str()), "voice")
		.unwrap();
	assert_eq!(
		datagrams
			.write(Datagram::new(ms(7), &b"x"[..]))
			.unwrap_err()
			.to_string(),
		"reuse"
	);
	drop((again, datagrams, first, voice));

	// The open group alone still holds them.
	reuse(&video(&produce()), 5);
	drop(group);
}

#[test]
fn reserved_track_serves_on_demand() {
	let protected = protected();
	let request = protected.producer.reserve_track("audio").unwrap().expect("a free name");
	assert_eq!(request.name(), "audio");
	let demand = request.demand();
	assert!(!demand.wanted());

	let subscribing = subscribe(&protected.consumer, "audio");
	assert!(subscribing.poll_ok(&kio::Waiter::noop()).is_pending());
	assert!(demand.wanted());

	let audio = request.accept(timed());
	let mut reader = resolve(&subscribing).unwrap();
	let _group = audio.append_group(frame(1, b"opus")).unwrap();
	assert_eq!(read_frame(&mut recv_group(&mut reader)).payload, &b"opus"[..]);
}

#[test]
fn broadcast_claims_span_outputs() {
	let generation = test_generation();
	let first = crate::broadcast::Producer::new(moq_net::broadcast::Info::new().produce(), generation.clone());
	let video = first.create_track("video", timed()).unwrap().expect("a free name");
	video.append_group(frame(2, b"")).unwrap();
	let audio = first
		.reserve_track("audio")
		.unwrap()
		.expect("a free name")
		.accept(timed());
	audio.append_group(frame(0, b"")).unwrap();
	let mut voice = first
		.create_datagrams("voice", timed_datagrams())
		.unwrap()
		.expect("a free name");
	voice.write(Datagram::new(ms(1), &b"opus"[..])).unwrap();

	// A clone of the generation on another output resumes each name above its marks.
	let second = crate::broadcast::Producer::new(moq_net::broadcast::Info::new().produce(), generation);
	let video = second.create_track("video", timed()).unwrap().expect("a free name");
	assert_eq!(
		video.append_group(frame(2, b"")).map(|_| ()).unwrap_err().to_string(),
		"reuse"
	);
	assert_eq!(video.append_group(frame(3, b"")).unwrap().start(), 3);
	let request = second.reserve_track("audio").unwrap().expect("a free name");
	assert_eq!(request.name(), "audio");
	let audio = request.accept(timed());
	assert_eq!(
		audio.append_group(frame(0, b"")).map(|_| ()).unwrap_err().to_string(),
		"reuse"
	);
	assert_eq!(audio.append_group(frame(1, b"")).unwrap().start(), 1);
	let mut voice = second
		.create_datagrams("voice", timed_datagrams())
		.unwrap()
		.expect("a free name");
	assert_eq!(
		voice.write(Datagram::new(ms(1), &b"opus"[..])).unwrap_err().to_string(),
		"reuse"
	);
	voice.write(Datagram::new(ms(2), &b"opus"[..])).unwrap();
}

#[test]
fn recovery_claims_nothing() {
	let generation = test_generation();
	let name = generation.name("video").unwrap();
	assert_eq!(generation.open(&name).unwrap(), "video");
	// Opening a name neither claims it nor derives its payload keys.
	assert_eq!(generation.claims(), 0);
	// The same semantic name under another instance of the same credential does not open.
	let other = test_credential()
		.produce("meeting.hang", None)
		.unwrap()
		.name("video")
		.unwrap();
	assert_eq!(generation.open(&other).unwrap_err().to_string(), "authentication");
}

/// Poll a handler once, expecting a request.
fn requested(requests: &mut crate::broadcast::Requests) -> track::Request {
	match requests.poll_requested_track(&kio::Waiter::noop()) {
		Poll::Ready(Ok(request)) => request,
		other => panic!("expected a request, got {other:?}"),
	}
}

/// Subscribe to `name` the way a relay forwards it, and poll once so it reaches the handler.
fn subscribe_raw(raw: &moq_net::broadcast::Consumer, name: &str) -> kio::Pending<moq_net::track::Subscribing> {
	let subscribing = raw.track(name).unwrap().subscribe(subscribe_all());
	let _ = subscribing.poll_ok(&kio::Waiter::noop());
	subscribing
}

#[test]
fn requests_serve_undeclared_names() {
	let protected = protected();
	let mut requests = protected.producer.requests();
	assert!(requests.poll_requested_track(&kio::Waiter::noop()).is_pending());

	let subscribing = subscribe(&protected.consumer, "stats/viewers");
	assert!(subscribing.poll_ok(&kio::Waiter::noop()).is_pending());
	let request = requested(&mut requests);
	assert_eq!(request.name(), "stats/viewers");
	assert!(request.demand().wanted());
	assert_eq!(protected.producer.generation().claims(), 0);

	let track = request.accept(timed());
	assert_eq!(protected.producer.generation().claims(), 1);
	let mut reader = resolve(&subscribing).unwrap();
	let group = track.append_group(frame(1, b"42")).unwrap();
	group.finish().unwrap();
	assert_eq!(read_frame(&mut recv_group(&mut reader)).payload, &b"42"[..]);

	// The handler's own consumer reads the broadcast under semantic names too.
	let mut local = resolve(&subscribe(&requests.consume(), "stats/viewers")).unwrap();
	assert_eq!(read_frame(&mut recv_group(&mut local)).payload, &b"42"[..]);
}

#[test]
fn requests_refuse_names_the_generation_did_not_issue() {
	let protected = protected();
	let mut requests = protected.producer.requests();
	let generation = protected.producer.generation();

	let older = test_credential()
		.produce("meeting.hang", None)
		.unwrap()
		.name("video")
		.unwrap();
	let lobby = test_credential()
		.produce("lobby.hang", generation.instance().clone())
		.unwrap()
		.name("video")
		.unwrap();
	let forged = URL_SAFE_NO_PAD.encode([0u8; NAME_NONCE_LEN + NAME_BLOCK + TAG_LEN]);
	for name in [older.as_str(), lobby.as_str(), forged.as_str(), "video", "!!", ""] {
		let subscribing = subscribe_raw(&protected.raw, name);
		assert!(
			requests.poll_requested_track(&kio::Waiter::noop()).is_pending(),
			"{name:?} reached the handler"
		);
		assert!(
			matches!(
				subscribing.poll_ok(&kio::Waiter::noop()),
				Poll::Ready(Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)))
			),
			"{name:?} was not answered as missing"
		);
	}
	assert_eq!(generation.claims(), 0);

	// A burst of forged names leaves nothing behind, and a real request still gets through.
	let burst: Vec<_> = (0..256u32)
		.map(|i| {
			let mut material = vec![0u8; NAME_NONCE_LEN + NAME_BLOCK + TAG_LEN];
			material[..4].copy_from_slice(&i.to_be_bytes());
			subscribe_raw(&protected.raw, &URL_SAFE_NO_PAD.encode(material))
		})
		.collect();
	let _video = subscribe(&protected.consumer, "video");
	assert_eq!(requested(&mut requests).name(), "video");
	assert!(requests.poll_requested_track(&kio::Waiter::noop()).is_pending());
	for subscribing in &burst {
		assert!(matches!(
			subscribing.poll_ok(&kio::Waiter::noop()),
			Poll::Ready(Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)))
		));
	}
	// Not accepted, so not claimed either.
	assert_eq!(generation.claims(), 0);
}

#[test]
fn requests_claim_only_accepted_names() {
	let protected = protected();
	let mut requests = protected.producer.requests();
	let generation = protected.producer.generation();

	// A credential holder can name any track: rejecting or dropping its requests keeps nothing.
	for i in 0..256 {
		let name = generation.name(&format!("unknown/{i}")).unwrap();
		let subscribing = subscribe_raw(&protected.raw, name.as_str());
		let request = requested(&mut requests);
		assert_eq!(request.name(), format!("unknown/{i}"));
		if i % 2 == 0 {
			request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
		} else {
			drop(request);
		}
		assert!(subscribing.poll_ok(&kio::Waiter::noop()).is_ready());
	}
	assert_eq!(generation.claims(), 0);

	// A name claimed while its request waits resumes that claim once accepted.
	let subscribing = subscribe(&protected.consumer, "video");
	let _ = subscribing.poll_ok(&kio::Waiter::noop());
	let request = requested(&mut requests);
	assert_eq!(generation.claims(), 0);
	let other = crate::broadcast::Producer::new(moq_net::broadcast::Info::new().produce(), generation.clone());
	other
		.create_track("video", timed())
		.unwrap()
		.expect("a free name")
		.append_group(frame(5, b""))
		.unwrap();
	let video = request.accept(timed());
	assert_eq!(generation.claims(), 1);
	assert_eq!(
		video.append_group(frame(5, b"")).map(|_| ()).unwrap_err().to_string(),
		"reuse"
	);
	assert_eq!(video.append_group(frame(6, b"")).unwrap().start(), 6);
}

#[test]
fn requests_serve_a_dropped_name_above_its_marks() {
	let protected = protected();
	let mut requests = protected.producer.requests();

	let subscribing = subscribe(&protected.consumer, "presence");
	let _ = subscribing.poll_ok(&kio::Waiter::noop());
	let track = requested(&mut requests).accept(timed());
	let reader = resolve(&subscribing).unwrap();
	track.append_group(frame(3, b"")).unwrap();
	// The handler drops the idle track.
	drop(reader);
	drop(subscribing);
	drop(track);

	let subscribing = subscribe(&protected.consumer, "presence");
	let _ = subscribing.poll_ok(&kio::Waiter::noop());
	let request = requested(&mut requests);
	assert_eq!(request.name(), "presence");
	let track = request.accept(timed());
	assert_eq!(
		track.append_group(frame(3, b"")).map(|_| ()).unwrap_err().to_string(),
		"reuse"
	);
	// Held, since a group dropped unfinished is given up for now.
	let group = track.append_group(frame(4, b"")).unwrap();
	assert_eq!(group.start(), 4);
	let mut reader = resolve(&subscribing).unwrap();
	assert_eq!(recv_group(&mut reader).start(), 4);
}

#[test]
fn datagram_requests_serve_issued_names() {
	let protected = protected();
	// Without a handler, a datagram track nobody created is missing.
	assert!(matches!(
		protected.consumer.datagrams("presence"),
		Err(Error::Net(moq_net::Error::Stream(moq_net::StreamError::NotFound)))
	));
	let requests = protected.producer.requests();
	let mut datagrams = requests.datagrams();
	let waiter = kio::Waiter::noop();
	let generation = protected.producer.generation();

	// A name the generation did not issue is answered as missing without reaching the handler.
	let mut forged = protected.raw.datagrams("presence").unwrap();
	assert!(datagrams.poll_requested(&waiter).is_pending());
	assert!(matches!(
		forged.poll_recv(&waiter),
		Poll::Ready(Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)))
	));

	let mut reader = frozen(|| protected.consumer.datagrams("presence").unwrap());
	assert_eq!(reader.name(), "presence");
	let Poll::Ready(Ok(request)) = datagrams.poll_requested(&waiter) else {
		panic!("expected a request");
	};
	assert_eq!(request.name(), "presence");
	assert_eq!(generation.claims(), 0);
	let mut presence = request.accept(timed_datagrams());
	assert_eq!(generation.claims(), 1);
	presence.write(Datagram::new(ms(1), &b"here"[..])).unwrap();
	assert_eq!(&recv_datagram(&mut reader).payload[..], b"here");
}

#[test]
fn lister_lists_physical_names() {
	use moq_net::broadcast::Kind;

	let protected = protected();
	let requests = protected.producer.requests();
	let lister = requests.lister().unwrap();
	assert!(matches!(requests.lister(), Err(Error::Net(moq_net::Error::Duplicate))));

	let mut tracks = protected.raw.tracks().unwrap();
	assert!(lister.poll_wanted(&kio::Waiter::noop()).is_ready());
	lister.add("stats/viewers", timed()).unwrap();
	lister.synced();
	let next = |tracks: &mut moq_net::broadcast::Tracks| match tracks.poll_next(&kio::Waiter::noop()) {
		Poll::Ready(Ok(Some(event))) => event,
		other => panic!("expected a listing event, got {other:?}"),
	};
	let moq_net::broadcast::TracksEvent::Added { name, .. } = next(&mut tracks) else {
		panic!("expected the listed track");
	};
	// A listed name round-trips to its semantic name.
	let physical: Name = name.parse().unwrap();
	assert_eq!(
		protected.producer.generation().open(&physical).unwrap(),
		"stats/viewers"
	);
	assert!(matches!(next(&mut tracks), moq_net::broadcast::TracksEvent::Synced));

	lister.finish(Kind::Track, "stats/viewers").unwrap();
	assert!(matches!(
		next(&mut tracks),
		moq_net::broadcast::TracksEvent::Finished { kind: Kind::Track, name: finished, .. } if finished == name
	));
	assert!(matches!(
		lister.remove(Kind::Track, "stats/viewers"),
		Err(Error::Net(moq_net::Error::Stream(moq_net::StreamError::NotFound)))
	));

	// A datagram track of the same semantic name lists under the same physical name.
	lister.add("stats/viewers", moq_net::datagram::Info::default()).unwrap();
	assert!(matches!(
		next(&mut tracks),
		moq_net::broadcast::TracksEvent::Added { name: listed, info: moq_net::broadcast::Listed::Datagrams(_), .. }
			if listed == name
	));
	lister.remove(Kind::Datagrams, "stats/viewers").unwrap();
	assert!(matches!(
		next(&mut tracks),
		moq_net::broadcast::TracksEvent::Removed { kind: Kind::Datagrams, name: removed, .. } if removed == name
	));
	// Listing claims nothing: only serving a name does.
	assert_eq!(protected.producer.generation().claims(), 0);
}

#[test]
fn new_instance_authenticates_old_does_not() {
	let cred = test_credential();
	let old = consume(&cred.produce("meeting.hang", None).unwrap());
	let new = cred.produce("meeting.hang", None).unwrap();
	assert_ne!(old.name("video").unwrap(), new.name("video").unwrap());

	let net = net_track(new.name("video").unwrap().as_str());
	let producer = new.produce(net.clone(), "video").unwrap();
	let group = producer.append_group(frame(1, b"fresh")).unwrap();
	group.finish().unwrap();

	let mut consumer = consume(&new).consume(net.subscribe(subscribe_all()), "video").unwrap();
	assert_eq!(read_frame(&mut recv_group(&mut consumer)).payload, &b"fresh"[..]);

	// The old generation derives a different key for the same semantic name.
	let mut stale = old.consume(net.subscribe(subscribe_all()), "video").unwrap();
	let mut group = recv_group(&mut stale);
	assert_eq!(
		group
			.poll_read_frame(&kio::Waiter::noop())
			.map(|r| r.unwrap_err().to_string()),
		Poll::Ready("authentication".to_string())
	);
}

#[test]
fn grouped_failure_ends_track_with_its_code() {
	for (tamper, expected) in [
		(true, "authentication"),
		// Shorter than the tag: no group-level matching decides whether it ends the track.
		(false, "oversize"),
	] {
		let mut pair = pair("video");
		let group = pair.producer.append_group(frame(0, b"ok")).unwrap();
		group.finish().unwrap();

		// Write a bad second group directly.
		let mut payload = grouped_ciphertext(&pair.generation, &pair.semantic, 1, 0, b"ok").to_vec();
		if tamper {
			payload[0] ^= 1;
		} else {
			payload.truncate(TAG_LEN - 1);
		}
		pair.net
			.append_group(NetFrame::new(ms(1), payload))
			.unwrap()
			.finish()
			.unwrap();

		let waiter = kio::Waiter::noop();
		let mut first = recv_group(&mut pair.consumer);
		assert_eq!(read_frame(&mut first).payload, &b"ok"[..]);
		let mut second = recv_group(&mut pair.consumer);
		assert_eq!(
			second.poll_read_frame(&waiter).map(|r| r.unwrap_err().to_string()),
			Poll::Ready(expected.to_string())
		);
		assert_eq!(
			pair.consumer
				.poll_recv_group(&waiter)
				.map(|r| r.unwrap_err().to_string()),
			Poll::Ready(expected.to_string())
		);
	}
}

/// Wakes when a parked read is notified. One flag per parked task, so a sibling
/// that happens to be polled again cannot hide a missing wake.
struct WakeFlag(AtomicBool);

impl Wake for WakeFlag {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::SeqCst);
	}
}

struct Parked {
	flag: Arc<WakeFlag>,
	waker: Waker,
	park: kio::Park,
}

impl Parked {
	fn new() -> Self {
		let flag = Arc::new(WakeFlag(AtomicBool::new(false)));
		let waker = Waker::from(Arc::clone(&flag));
		Self {
			flag,
			waker,
			park: kio::Park::default(),
		}
	}

	fn poll<T>(&mut self, poll: impl FnOnce(&kio::Waiter) -> Poll<T>) -> Poll<T> {
		let cx = Context::from_waker(&self.waker);
		let waiter = self.park.hold(&cx);
		poll(waiter)
	}

	fn woken(&self) -> bool {
		self.flag.0.load(Ordering::SeqCst)
	}
}

#[test]
fn grouped_failure_wakes_pending_reads_and_releases_demand() {
	let mut pair = pair("video");
	let demand = pair.net.demand();
	assert!(demand.wanted());

	// One authentic frame, then silence. The group and the track stay open.
	let semantic = pair.semantic.clone();
	let open = pair
		.net
		.append_group(NetFrame::new(
			ms(0),
			grouped_ciphertext(&pair.generation, &semantic, 0, 0, b"ok"),
		))
		.unwrap();
	let open_demand = open.demand();

	let mut payload = grouped_ciphertext(&pair.generation, &semantic, 1, 0, b"nope").to_vec();
	payload[0] ^= 1;
	let bad = pair.net.append_group(NetFrame::new(ms(1), payload)).unwrap();
	let bad_demand = bad.demand();

	let mut good = recv_group(&mut pair.consumer);
	assert_eq!(read_frame(&mut good).payload, &b"ok"[..]);
	let mut forged = recv_group(&mut pair.consumer);
	assert!(bad_demand.wanted());

	// Sibling frame and next group reads are already parked. Nothing further is
	// published.
	let mut frame = Parked::new();
	assert!(matches!(
		frame.poll(|waiter| good.poll_read_frame(waiter)),
		Poll::Pending
	));
	let mut track = Parked::new();
	assert!(matches!(
		track.poll(|waiter| pair.consumer.poll_recv_group(waiter)),
		Poll::Pending
	));

	assert_eq!(
		forged
			.poll_read_frame(&kio::Waiter::noop())
			.map(|r| r.unwrap_err().to_string()),
		Poll::Ready("authentication".to_string())
	);

	assert!(frame.woken(), "parked frame read was not woken");
	assert!(track.woken(), "parked group read was not woken");
	assert!(!bad_demand.wanted(), "failed group demand stayed live");
	assert!(!pair.net.is_closed(), "publisher must stay open");

	assert_eq!(
		frame
			.poll(|waiter| good.poll_read_frame(waiter))
			.map(|r| r.unwrap_err().to_string()),
		Poll::Ready("authentication".to_string())
	);
	assert!(
		!open_demand.wanted(),
		"sibling group demand stayed live after its woken read"
	);
	// The sibling's reader held the track wanted until that read released it.
	assert!(
		!demand.wanted(),
		"track demand stayed live after authentication failure"
	);
	assert_eq!(
		track
			.poll(|waiter| pair.consumer.poll_recv_group(waiter))
			.map(|r| r.unwrap_err().to_string()),
		Poll::Ready("authentication".to_string())
	);

	// The handles that observed the failure are still held.
	drop(good);
	drop(forged);
	drop(open);
}

#[test]
fn a_held_group_keeps_demand_after_the_track_drops() {
	let mut pair = pair("video");
	let demand = pair.net.demand();
	let mut open = pair.producer.append_group(frame(1, b"ok")).unwrap();

	let mut group = recv_group(&mut pair.consumer);
	drop(pair.consumer);
	assert!(demand.wanted(), "a held group keeps its track wanted");

	// The held group is not failed by the unsubscribe.
	assert_eq!(read_frame(&mut group).payload, &b"ok"[..]);
	open.write_frame(frame(2, b"next")).unwrap();
	assert_eq!(read_frame(&mut group).payload, &b"next"[..]);

	drop(group);
	assert!(!demand.wanted(), "the last reader leaving releases the track");
}

#[test]
fn bad_datagrams_are_dropped_and_counted() {
	let mut pair = datagram_pair("audio");
	pair.write(1, b"one").unwrap();
	let mut forged = pair.seal(2, b"two").to_vec();
	forged[0] ^= 1;
	pair.inject(ms(2), forged);
	// Oversize, then shorter than the tag, then beyond the identity bound twice: identity is
	// checked before size, as in every core.
	let sealed = pair.seal(0, b"x");
	pair.inject(ms(3), vec![0u8; MAX_DATAGRAM_PAYLOAD + 1]);
	pair.inject(ms(4), sealed.slice(..3));
	pair.inject(ms(MAX_U53 + 1), sealed.clone());
	pair.inject(ms(MAX_U53 + 2), sealed.slice(..3));
	pair.write(5, b"five").unwrap();

	assert_eq!(&recv_datagram(&mut pair.consumer).payload[..], b"one");
	assert_eq!(&recv_datagram(&mut pair.consumer).payload[..], b"five");
	assert_eq!(pair.consumer.rejected(), 5);
}

/// A queue of rejects yields the task between passes rather than holding it.
#[test]
fn rejected_datagrams_yield_the_task() {
	let mut pair = datagram_pair("audio");
	// Within moq-net's buffer, so every one reaches the reader.
	for timestamp in 1..=60 {
		pair.inject(ms(timestamp), vec![0u8; 32]);
	}
	pair.write(61, b"real").unwrap();

	let flag = Arc::new(WakeFlag(AtomicBool::new(false)));
	let waiter = kio::Waiter::new(Waker::from(flag.clone()));
	let mut yields = 0;
	let datagram = loop {
		match pair.consumer.poll_recv(&waiter) {
			Poll::Ready(Ok(Some(datagram))) => break datagram,
			Poll::Pending => {
				// A yield wakes the task itself, so it is polled again.
				assert!(flag.0.swap(false, Ordering::SeqCst));
				yields += 1;
			}
			other => panic!("expected a datagram, got {other:?}"),
		}
	};
	assert_eq!(&datagram.payload[..], b"real");
	assert!(yields > 0);
	assert_eq!(pair.consumer.rejected(), 60);
}

#[test]
fn forged_datagram_does_not_burn_identity() {
	let mut pair = datagram_pair("audio");
	pair.write(1, b"one").unwrap();
	let mut forged = pair.seal(2, b"two").to_vec();
	forged[0] ^= 1;
	pair.inject(ms(2), forged);
	pair.write(2, b"two").unwrap();

	assert_eq!(&recv_datagram(&mut pair.consumer).payload[..], b"one");
	let datagram = recv_datagram(&mut pair.consumer);
	assert_eq!(datagram.timestamp, ms(2));
	assert_eq!(&datagram.payload[..], b"two");
	assert_eq!(pair.consumer.rejected(), 1);
}

/// A forged datagram in another run derives that run's key but keeps the reader's cached one.
#[test]
fn forged_runs_do_not_evict_the_key() {
	let mut pair = datagram_pair("audio");
	let run = 1 << DATAGRAM_KEY_SHIFT;
	pair.write(1, b"one").unwrap();
	pair.inject(ms(5 * run), vec![0u8; 32]);
	pair.write(2, b"two").unwrap();
	assert_eq!(&recv_datagram(&mut pair.consumer).payload[..], b"one");
	assert_eq!(&recv_datagram(&mut pair.consumer).payload[..], b"two");
	assert_eq!(pair.consumer.rejected(), 1);
}

#[test]
fn duplicate_datagram_is_bounded() {
	let mut pair = datagram_pair("audio");
	let replay = pair.seal(0, b"once");
	pair.inject(ms(0), replay.clone());
	pair.inject(ms(0), replay.clone());
	pair.inject(ms(1), pair.seal(1, b"x"));
	assert_eq!(recv_datagram(&mut pair.consumer).timestamp, ms(0));
	assert_eq!(recv_datagram(&mut pair.consumer).timestamp, ms(1));
	assert_eq!(pair.consumer.rejected(), 1);

	// Once the window slides past it, the same ciphertext opens again.
	for timestamp in 2..=DATAGRAM_WINDOW {
		let sealed = pair.seal(timestamp, b"x");
		pair.inject(ms(timestamp), sealed);
		assert_eq!(recv_datagram(&mut pair.consumer).timestamp, ms(timestamp));
	}
	pair.inject(ms(0), replay);
	assert_eq!(recv_datagram(&mut pair.consumer).timestamp, ms(0));
}

#[test]
fn cancellation_ends_consumer() {
	let mut pair = pair("video");
	let group = pair.producer.append_group(frame(1, b"x")).unwrap();
	group.finish().unwrap();
	pair.producer.finish().unwrap();
	let waiter = kio::Waiter::noop();
	let mut group = recv_group(&mut pair.consumer);
	read_frame(&mut group);
	assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(None))));
	assert!(matches!(pair.consumer.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
}

#[test]
fn secrets_stay_out_of_debug() {
	let generation = test_generation();
	let text = format!("{generation:?}");
	assert!(text.contains("<redacted>"));
	assert!(!text.contains(&hex::encode(test_secret())));
	assert!(!text.contains(std::str::from_utf8(&test_secret()).unwrap()));
	let key = key(&consume(&generation), "video", Domain::Group, 0);
	assert!(format!("{key:?}").contains("<redacted>"));
}

#[test]
fn failed_group_write_does_not_burn_nonce() {
	let mut pair = pair("video");
	// (2^61-1) seconds overflows conversion to the milli-scale track.
	let huge = moq_net::Timestamp::from_secs((1 << 61) - 1).unwrap();
	let big = Bytes::from(vec![0u8; MAX_GROUPED_PLAINTEXT + 1]);
	assert!(pair.producer.append_group(Frame::new(huge, &b"bad"[..])).is_err());
	assert_eq!(
		pair.producer
			.append_group(Frame::new(ms(1), big.clone()))
			.map(|_| ())
			.unwrap_err()
			.to_string(),
		"oversize"
	);
	let mut group = pair.producer.append_group(frame(1, b"zero")).unwrap();
	assert!(group.write_frame(Frame::new(huge, &b"bad"[..])).is_err());
	assert_eq!(
		group.write_frame(Frame::new(ms(1), big)).unwrap_err().to_string(),
		"oversize"
	);
	assert_eq!(group.next_frame(), 1, "refusals spend no frame index");
	group.write_frame(frame(1, b"ok")).unwrap();
	assert_eq!(group.next_frame(), 2);
	group.finish().unwrap();

	let mut group = recv_group(&mut pair.consumer);
	assert_eq!(read_frame(&mut group).payload, &b"zero"[..]);
	assert_eq!(read_frame(&mut group).payload, &b"ok"[..]);
}

#[test]
fn failed_net_write_after_encryption_aborts_the_group() {
	let mut pair = pair("video");
	let mut group = pair.producer.append_group(frame(0, b"start")).unwrap();
	let mut aborted = recv_group(&mut pair.consumer);

	// The net group refuses a frame that rewinds past the one before it, only after the frame
	// was encrypted, so the group can no longer line its transport index up with the nonce.
	group.write_frame(frame(10, b"later")).unwrap();
	let err = group.write_frame(frame(5, b"rewind")).unwrap_err();
	assert!(
		matches!(
			err,
			Error::Net(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))
		),
		"{err:?}"
	);
	assert_eq!(group.next_frame(), 3, "the rewound frame spent its index");
	let after = group.write_frame(frame(20, b"after")).unwrap_err();
	assert_eq!(after.to_string(), err.to_string());
	assert_eq!(group.next_frame(), 3);
	assert_eq!(group.finish().unwrap_err().to_string(), err.to_string());

	// A subscriber reading the group sees it given up instead of waiting on it.
	let ended = loop {
		match aborted.poll_read_frame(&kio::Waiter::noop()) {
			Poll::Ready(Ok(Some(_))) => continue,
			other => break other,
		}
	};
	assert!(
		matches!(
			ended,
			Poll::Ready(Err(Error::Net(moq_net::Error::Stream(moq_net::StreamError::Cancel))))
		),
		"{ended:?}"
	);
}

#[test]
fn resumed_group_opens_at_transport_index() {
	let generation = test_generation();
	let name = generation.name("video").unwrap();
	let net = net_track(name.as_str());
	let mut subscriber = net.subscribe(subscribe_all());
	let producer = generation.produce(net, "video").unwrap();

	let mut group = producer.append_group(frame(1, b"zero")).unwrap();
	group.write_frame(frame(2, b"one")).unwrap();
	group.finish().unwrap();

	// Simulate a resume at object 1: skip frame 0 on the net cursor before wrapping.
	let Poll::Ready(Ok(Some(mut net_group))) = subscriber.poll_recv_group(&kio::Waiter::noop()) else {
		panic!("net group not ready");
	};
	net_group.skip_to(1);
	let keys = consume(&generation).keys("video", Domain::Group).unwrap();
	let mut group = group::Consumer::new(net_group, &keys, crate::terminal::Terminal::new(None));
	assert_eq!(read_frame(&mut group).payload, &b"one"[..]);
}

#[test]
fn credential_names_its_profile() {
	let credential = test_credential();
	assert_eq!(credential.profile(), Profile::E2ee01);
	assert!(format!("{credential:?}").contains("E2ee01"));
}
