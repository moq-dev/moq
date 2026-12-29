//! Replays `tests/corpus.json`, which `js/auth/src/corpus.test.ts` replays too, so the
//! two parsers cannot disagree on a token, key, key set, grant, signable root, refusal
//! detail, or wire field name without both failing.

use crate::{Claims, Grant, SigningKey, VerifyingKey, VerifyingSet};
use kio::clock::Wall;
use serde::Deserialize;
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::str::FromStr;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Corpus {
	keys: BTreeMap<String, Value>,
	tokens: Vec<TokenCase>,
	jwk: Vec<Case>,
	sets: Vec<Case>,
	grants: Vec<Case>,
	roots: Vec<RootCase>,
	details: Vec<DetailCase>,
	limits: Limits,
	fields: Fields,
}

/// The most bytes a token and a prefix may hold.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
	token_bytes: usize,
	prefix_bytes: usize,
}

/// The wire keys of each struct both languages parse, sorted.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
	scope: Vec<String>,
	claims: Vec<String>,
	grant: Vec<String>,
	/// A grant's publish role in its object form.
	publish: Vec<String>,
	/// A token's or grant's capped role, `{path, rate}`.
	access: Vec<String>,
	refusal: Vec<String>,
}

/// A refusal detail, and whether it is kept: a refusal naming an invalid one still
/// parses, without it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DetailCase {
	detail: String,
	valid: bool,
}

/// A root, and whether a token or key scope may be minted for it: exactly when
/// `moq_net::Path::new` accepts it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RootCase {
	root: String,
	signable: bool,
}

/// A token, given signed or as a payload the case's key signs here, and the claims it
/// verifies to, or `null` when it is refused.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenCase {
	name: String,
	key: String,
	token: Option<String>,
	payload: Option<Value>,
	claims: Option<Value>,
}

/// A document under `jwk`, `jwks`, or `grant`, and whether it is accepted. A key or set
/// given as a string is its raw text, for what a JSON value cannot spell, such as a
/// repeated member.
#[derive(Deserialize)]
struct Case {
	name: String,
	#[serde(alias = "jwk", alias = "jwks", alias = "grant")]
	input: Value,
	valid: bool,
}

fn corpus() -> Corpus {
	serde_json::from_str(include_str!("../tests/corpus.json")).unwrap()
}

/// The claims as the corpus writes them: patterns reduced, absent roles empty, a capped
/// role as its wire object, and `push`, `listen`, times, and the token ID only when present.
fn canonical(claims: &Claims) -> Value {
	let seconds = |wall: Wall| wall.checked_duration_since(Wall::UNIX_EPOCH).unwrap().as_secs();
	let mut out = json!({
		"root": claims.root,
		"publish": claims.publish,
		"subscribe": claims.subscribe,
	});
	for (field, prefixes) in [("push", &claims.push), ("listen", &claims.listen)] {
		if !prefixes.is_empty() {
			out[field] = json!(prefixes);
		}
	}
	let fields = [
		("exp", claims.expires.map(seconds)),
		("iat", claims.issued.map(seconds)),
		("nbf", claims.not_before.map(seconds)),
	];
	for (field, value) in fields {
		if let Some(value) = value {
			out[field] = value.into();
		}
	}
	if let Some(id) = &claims.id {
		out["jti"] = id.encode().into();
	}
	out
}

enum CorpusKey {
	Signing(SigningKey),
	Verifying(crate::VerifyingKey),
}

impl std::ops::Deref for CorpusKey {
	type Target = crate::Jwk;
	fn deref(&self) -> &Self::Target {
		match self {
			Self::Signing(key) => key,
			Self::Verifying(key) => key,
		}
	}
}

impl CorpusKey {
	fn verify(&self, token: &str) -> crate::Result<crate::Claims> {
		match self {
			Self::Signing(key) => key.verifying()?.verify(token),
			Self::Verifying(key) => key.verify(token),
		}
	}
}

#[kio::test]
async fn tokens() {
	let corpus = corpus();
	let keys: BTreeMap<_, _> = corpus
		.keys
		.into_iter()
		.map(|(name, jwk)| {
			let key = match serde_json::from_value::<SigningKey>(jwk.clone()) {
				Ok(key) => CorpusKey::Signing(key),
				Err(_) => CorpusKey::Verifying(serde_json::from_value(jwk).unwrap()),
			};
			(name, key)
		})
		.collect();

	for case in corpus.tokens {
		let key = &keys[&case.key];
		let token = match (case.token, case.payload) {
			(Some(token), None) => token,
			(None, Some(payload)) => {
				let mut header = jsonwebtoken::Header::new(key.algorithm.jwt());
				header.kid = key.kid.as_ref().map(ToString::to_string);
				match key {
					CorpusKey::Signing(key) => {
						jsonwebtoken::encode(&header, &payload, key.to_encoding_key().unwrap()).unwrap()
					}
					CorpusKey::Verifying(_) => panic!("corpus payload needs a signing key"),
				}
			}
			_ => panic!("{}: give exactly one of token or payload", case.name),
		};
		let verified = key.verify(&token);
		match (&case.claims, verified) {
			(Some(expected), Ok(claims)) => assert_eq!(&canonical(&claims), expected, "{}", case.name),
			(None, Err(_)) => {}
			(Some(_), Err(err)) => panic!("{}: refused: {err}", case.name),
			(None, Ok(claims)) => panic!("{}: accepted as {}", case.name, canonical(&claims)),
		}
	}
}

/// A document's text: a string as written, anything else serialized.
fn text(document: Value) -> String {
	match document {
		Value::String(text) => text,
		document => document.to_string(),
	}
}

#[kio::test]
async fn documents() {
	let corpus = corpus();
	type Parse = fn(Value) -> Result<(), String>;
	let parsers: [(&str, Vec<Case>, Parse); 3] = [
		("jwk", corpus.jwk, |jwk| {
			VerifyingKey::from_str(&text(jwk))
				.map(drop)
				.map_err(|err| err.to_string())
		}),
		("sets", corpus.sets, |jwks| {
			VerifyingSet::from_str(&text(jwks))
				.map(drop)
				.map_err(|err| err.to_string())
		}),
		("grants", corpus.grants, |grant| {
			let grant: Grant = serde_json::from_value(grant).map_err(|err| err.to_string())?;
			grant.validate().map_err(|err| err.to_string())
		}),
	];
	for (section, cases, parse) in parsers {
		for case in cases {
			match (case.valid, parse(case.input)) {
				(true, Err(err)) => panic!("{section}/{}: refused: {err}", case.name),
				(false, Ok(())) => panic!("{section}/{}: accepted", case.name),
				_ => {}
			}
		}
	}
}

#[test]
fn roots() {
	let corpus = corpus();
	let key: SigningKey = serde_json::from_value(corpus.keys["hs256"].clone()).unwrap();
	let all = crate::Prefixes::all();
	for case in corpus.roots {
		let claims = Claims::default().with_root(&case.root).with_publish(all.clone());
		let scope = crate::Scope {
			root: case.root.clone(),
			publish: all.clone(),
			..Default::default()
		};
		let signed = key.sign(&claims).is_ok();
		let scoped = key.clone().with_scope(scope).is_ok();
		assert_eq!((signed, scoped), (case.signable, case.signable), "{:?}", case.root);
	}
}

#[test]
fn details() {
	for case in corpus().details {
		assert_eq!(
			crate::refusal::Detail::new(case.detail.clone()).is_ok(),
			case.valid,
			"{:?}",
			case.detail
		);
		let body = json!({"reason": "forbidden", "detail": case.detail});
		let refusal: crate::Refusal = serde_json::from_value(body).unwrap();
		assert_eq!(refusal.reason, crate::refusal::Reason::Forbidden);
		assert_eq!(refusal.detail.is_some(), case.valid, "{:?}", case.detail);
	}
}

#[kio::test]
async fn limits() {
	let corpus = corpus();
	let Limits {
		token_bytes,
		prefix_bytes,
	} = corpus.limits;
	assert_eq!(crate::key::MAX_TOKEN_BYTES, token_bytes);
	assert_eq!(moq_net::Path::MAX_BYTES, prefix_bytes);

	let key: SigningKey = serde_json::from_value(corpus.keys["hs256"].clone()).unwrap();
	let set = VerifyingSet::new([key.verifying().unwrap()]).unwrap();
	// Refused by length before it is read, and one byte shorter for what it holds.
	let refused = format!("longer than {token_bytes} bytes");
	let long = "a".repeat(token_bytes + 1);
	for (token, by_length) in [(&long[..], true), (&long[1..], false)] {
		for verified in [key.verifying().unwrap().verify(token), set.verify(token)] {
			let err = verified.unwrap_err().to_string();
			assert_eq!(err.contains(&refused), by_length, "{err}");
		}
	}

	// The most prefixes every role may list fit, at a realistic length.
	let list = |len: usize| -> crate::Prefixes {
		let member = |i| {
			format!("customer/project-{i}/room/{}", "x".repeat(len))
				.parse()
				.unwrap()
		};
		(0..1024).map(member).collect()
	};
	let claims = Claims {
		publish: list(64).into(),
		subscribe: list(64).into(),
		push: list(64),
		listen: list(64),
		..Default::default()
	};
	let verified = set.verify(&key.sign(&claims).unwrap()).unwrap();
	assert_eq!(verified.listen.len(), 1024);

	// A token nothing would verify is never signed.
	let claims = Claims::default().with_publish(list(1024));
	assert!(key.sign(&claims).unwrap_err().to_string().contains(&refused));

	assert!("a".repeat(prefix_bytes).parse::<crate::Prefix>().is_ok());
	assert!("a".repeat(prefix_bytes + 1).parse::<crate::Prefix>().is_err());
}

/// Records the field names a derived `Deserialize` passes to `deserialize_struct`, then
/// stops it: every other request, and the struct request itself, fails.
struct Capture<'a>(&'a Cell<&'static [&'static str]>);

impl<'de> serde::Deserializer<'de> for Capture<'_> {
	type Error = serde::de::value::Error;

	fn deserialize_any<V: serde::de::Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
		Err(serde::de::Error::custom("not a struct"))
	}

	fn deserialize_struct<V: serde::de::Visitor<'de>>(
		self,
		_: &'static str,
		fields: &'static [&'static str],
		_: V,
	) -> Result<V::Value, Self::Error> {
		self.0.set(fields);
		Err(serde::de::Error::custom("captured"))
	}

	serde::forward_to_deserialize_any! {
		bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf
		option unit unit_struct newtype_struct seq tuple tuple_struct map enum identifier
		ignored_any
	}
}

/// The field names `T`'s derived `Deserialize` accepts, sorted.
fn fields<T: for<'de> Deserialize<'de>>() -> Vec<&'static str> {
	let captured = Cell::new(&[][..]);
	// Always an error: `Capture` answers no request. The names come from `captured`.
	let _ = T::deserialize(Capture(&captured));
	let mut fields = captured.get().to_vec();
	fields.sort_unstable();
	fields
}

#[test]
fn wire_fields() {
	let expected = corpus().fields;
	assert_eq!(fields::<crate::wire::Scope>(), expected.scope, "scope");
	assert_eq!(fields::<crate::wire::Claims>(), expected.claims, "claims");
	assert_eq!(fields::<crate::wire::Grant>(), expected.grant, "grant");
	assert_eq!(fields::<crate::wire::alias::ReadPublish>(), expected.publish, "publish");
	assert_eq!(
		fields::<crate::access::Capped<Vec<String>>>(),
		expected.access,
		"access"
	);
	assert_eq!(fields::<crate::Refusal>(), expected.refusal, "refusal");
}
