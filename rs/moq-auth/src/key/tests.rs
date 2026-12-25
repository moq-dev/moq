use super::*;

fn prefixes(texts: &[&str]) -> crate::Prefixes {
	texts.iter().map(|text| text.parse().unwrap()).collect()
}
use kio::clock::Wall;
use std::time::Duration;

fn create_test_key() -> Key {
	let mut jwk = Jwk::new(
		Algorithm::HS256,
		KeyMaterial::OCT {
			secret: b"test-secret-that-is-long-enough-for-hmac-sha256".to_vec(),
		},
	);
	jwk.kid = Some(crate::KeyId::decode("test-key-1").unwrap());
	jwk.import().unwrap()
}

fn create_test_claims() -> Claims {
	Claims {
		root: "test-path".to_string(),
		publish: prefixes(&["test-pub"]).into(),
		subscribe: prefixes(&["test-sub"]).into(),
		expires: Some(kio::clock::wall() + Duration::from_secs(3600)),
		issued: Some(kio::clock::wall()),
		not_before: None,
		id: None,
	}
}

#[test]
fn verify_refuses_custom_payloads_and_checks_kid_and_algorithm() {
	let key = create_test_key();
	let mut header = Header::new(Algorithm::HS256.jwt());
	header.kid = key.kid.as_ref().map(ToString::to_string);
	let payload = serde_json::json!({"custom": "accepted", "exp": 1, "aud": "other-service"});
	let token = jsonwebtoken::encode(&header, &payload, key.to_encoding_key().unwrap()).unwrap();
	assert!(key.verify(&token).is_err(), "strict claims reject the custom payload");

	header.kid = Some("someone-else".into());
	let wrong_kid = jsonwebtoken::encode(&header, &payload, key.to_encoding_key().unwrap()).unwrap();
	assert!(matches!(
		key.verify(&wrong_kid),
		Err(crate::Error::Key(KeyError::KeyNotFound(_)))
	));

	header.kid = key.kid.as_ref().map(ToString::to_string);
	header.alg = jsonwebtoken::Algorithm::HS384;
	let wrong_algorithm = jsonwebtoken::encode(&header, &payload, key.to_encoding_key().unwrap()).unwrap();
	assert!(key.verify(&wrong_algorithm).is_err());
}

/// A key that permits no operation loads in neither library.
#[test]
fn test_key_empty_key_ops_is_refused() {
	let json = r#"{"kty":"oct","alg":"HS256","key_ops":[],"k":"Fp8kipWUJeUFqeSqWym_tRC_tyI8z-QpqopIGrbrD68"}"#;
	assert!(Key::from_str(json).is_err());

	let mut jwk = Jwk::new(Algorithm::HS256, KeyMaterial::OCT { secret: vec![0; 32] });
	jwk.operations.clear();
	assert!(
		serde_json::to_string(&jwk).is_err(),
		"an unloadable key is never written"
	);
	assert!(matches!(
		jwk.import(),
		Err(crate::Error::Key(KeyError::VerifyUnsupported))
	));

	let key = Key::generate(Algorithm::HS256, None).unwrap().with_operations([]);
	assert!(key.to_base64().is_err(), "nor is one restricted to nothing");
}

#[test]
fn test_key_scope_enforced_when_signing_and_verifying() {
	let unrestricted = create_test_key();
	let scoped = unrestricted
		.clone()
		.with_scope(crate::Scope {
			root: "test-path".into(),
			publish: prefixes(&["allowed"]),
			subscribe: prefixes(&[]),
		})
		.unwrap();
	let allowed = Claims {
		root: "test-path".into(),
		publish: prefixes(&["allowed/room"]).into(),
		..Default::default()
	};
	let denied = Claims {
		root: "test-path".into(),
		publish: prefixes(&["other"]).into(),
		..Default::default()
	};

	assert!(scoped.sign(&allowed).is_ok());
	assert!(matches!(scoped.sign(&denied), Err(crate::Error::ScopeExceeded)));

	let forged = unrestricted.sign(&denied).unwrap();
	assert!(matches!(scoped.verify(&forged), Err(crate::Error::ScopeExceeded)));
}

/// A token or key scope never names a root no peer can spell, though one already minted
/// with boundary slashes still verifies.
#[kio::test]
async fn test_key_mints_only_strict_roots() {
	let key = create_test_key();
	let claims = |root: &str| Claims {
		root: root.into(),
		publish: prefixes(&[""]).into(),
		..Default::default()
	};
	let scope = |root: &str| crate::Scope {
		root: root.into(),
		publish: prefixes(&[""]),
		subscribe: prefixes(&[]),
	};

	for root in ["/room", "room/", "a//b", r"a\b"] {
		assert!(
			matches!(key.sign(&claims(root)), Err(crate::Error::InvalidRoot(_))),
			"{root:?}"
		);
		assert!(
			matches!(key.clone().with_scope(scope(root)), Err(crate::Error::InvalidRoot(_))),
			"{root:?}"
		);
	}

	let legacy = sign_raw(&key, serde_json::json!({"root": "/room/", "publish": [""]}));
	assert_eq!(
		key.verify(&legacy).unwrap().authorize("room").unwrap().publish,
		prefixes(&[""])
	);
}

/// A key's crypto material is derived once and cached, so the fields it was derived from must
/// stay fixed. Changing the algorithm means building a new key, which derives fresh material.
#[kio::test]
async fn test_key_derived_material_never_stale() {
	let claims = Claims {
		root: "test-path".into(),
		publish: prefixes(&["test-pub"]).into(),
		..Default::default()
	};

	// Sign once so the encode/decode caches are populated.
	let key = create_test_key();
	let token = key.sign(&claims).unwrap();
	assert!(key.encode.get().is_some());

	// The only way to change the algorithm is to build another key, which starts with an empty
	// cache and therefore signs with material matching the header it writes.
	let mut jwk = Jwk::from(&key);
	jwk.algorithm = Algorithm::HS384;
	let derived = Key::try_from(jwk).unwrap();
	assert!(derived.encode.get().is_none());

	let derived_token = derived.sign(&claims).unwrap();
	assert_ne!(token, derived_token);

	// The derived key agrees with one parsed cold from the same JWK, and the original key
	// rejects the token it did not sign.
	let cold = Key::from_str(&derived.to_base64().unwrap()).unwrap();
	assert_eq!(derived_token, cold.sign(&claims).unwrap());
	assert!(cold.verify(&derived_token).is_ok());
	assert!(key.verify(&derived_token).is_err());
}

/// A scope can only be attached through the validating builder, and the serde path validates
/// too, so a key can never carry a scope that grants nothing.
#[test]
fn test_key_scope_requires_validation() {
	let key = create_test_key();
	assert!(key.scope.is_none());

	let useless = crate::Scope::default();
	assert!(matches!(
		key.clone().with_scope(useless.clone()),
		Err(crate::Error::UselessScope)
	));

	let mut jwk = Jwk::from(&key);
	jwk.scope = Some(useless);
	assert!(matches!(Key::try_from(jwk), Err(crate::Error::UselessScope)));

	let json = r#"{"kty":"oct","alg":"HS256","key_ops":["sign"],"k":"Fp8kipWUJeUFqeSqWym_tRC_tyI8z-QpqopIGrbrD68","scope":{}}"#;
	assert!(Key::from_str(json).is_err());
}

/// Sign an arbitrary payload with `key`, bypassing [`Claims`], as another issuer might.
fn sign_raw(key: &Key, payload: serde_json::Value) -> String {
	let mut header = Header::new(key.algorithm.jwt());
	header.kid = key.kid.as_ref().map(ToString::to_string);
	jsonwebtoken::encode(&header, &payload, key.to_encoding_key().unwrap()).unwrap()
}

/// An issuer's bookkeeping is read and dropped; anything else is refused by name,
/// since it might narrow the grant, and a misspelled `root` would widen it to
/// everything.
#[kio::test]
async fn test_key_verify_only_registered_claims() {
	let key = create_test_key();
	let now = kio::clock::wall()
		.checked_duration_since(Wall::UNIX_EPOCH)
		.unwrap()
		.as_secs();

	let token = sign_raw(
		&key,
		serde_json::json!({"root": "room", "publish": [""], "iss": "api", "sub": "alice", "jti": "1", "iat": now}),
	);
	assert_eq!(key.verify(&token).unwrap().root, "room");

	for (claim, payload) in [
		("rooot", serde_json::json!({"rooot": "room/123", "publish": [""]})),
		(
			"user_id",
			serde_json::json!({"root": "room", "publish": [""], "user_id": 7}),
		),
		(
			"cluster",
			serde_json::json!({"root": "room", "put": [""], "cluster": true}),
		),
	] {
		let err = key.verify(&sign_raw(&key, payload)).unwrap_err().to_string();
		assert!(err.contains(&format!("`{claim}`")), "{claim}: {err}");
	}

	// No audience is configured, so there is nothing to check one against.
	let token = sign_raw(
		&key,
		serde_json::json!({"root": "room", "publish": [""], "aud": "relay"}),
	);
	assert!(key.verify(&token).is_err());
}

#[kio::test]
async fn test_key_verify_enforces_not_before() {
	let key = create_test_key();
	let at = |offset: i64| {
		let now = kio::clock::wall()
			.checked_duration_since(Wall::UNIX_EPOCH)
			.unwrap()
			.as_secs() as i64;
		sign_raw(
			&key,
			serde_json::json!({"root": "room", "publish": [""], "nbf": now + offset}),
		)
	};
	assert!(key.verify(&at(-60)).is_ok());
	assert!(matches!(key.verify(&at(3600)), Err(crate::Error::TokenNotYetValid)));
}

/// `exp` is refused at the instant itself and `nbf` accepted at it, matching `jose`.
#[kio::test]
async fn validate_times_at_the_boundary() {
	let now = Wall::UNIX_EPOCH + Duration::from_secs(1_000);
	let second = Duration::from_secs(1);

	let at = |expires: Option<Wall>, not_before: Option<Wall>| {
		let mut claims = create_test_claims();
		claims.expires = expires;
		claims.not_before = not_before;
		validate_times(&claims, now)
	};

	assert!(at(Some(now + second), None).is_ok());
	assert!(matches!(at(Some(now), None), Err(crate::Error::TokenExpired)));
	assert!(matches!(at(Some(now - second), None), Err(crate::Error::TokenExpired)));

	assert!(at(None, Some(now)).is_ok());
	assert!(at(None, Some(now - second)).is_ok());
	assert!(matches!(
		at(None, Some(now + second)),
		Err(crate::Error::TokenNotYetValid)
	));
}

#[kio::test]
async fn token_validity_uses_the_ambient_wall() {
	let key = create_test_key();
	let mut claims = create_test_claims();
	claims.issued = Some(kio::clock::wall());
	claims.expires = Some(kio::clock::wall() + Duration::from_secs(10));
	let token = key.sign(&claims).unwrap();
	key.verify(&token).unwrap();
	kio::clock::sleep(Duration::from_secs(10)).await;
	assert!(matches!(key.verify(&token), Err(crate::Error::TokenExpired)));
}

#[test]
fn test_key_debug_no_secret() {
	let key = create_test_key();
	let debug_str = format!("{key:?}");

	assert!(debug_str.contains("algorithm: HS256"));
	assert!(debug_str.contains("operations"));
	assert!(debug_str.contains("kid: Some(KeyId(\"test-key-1\"))"));
	assert!(!debug_str.contains("secret")); // Should not contain secret
}

#[test]
fn test_import_refuses_mismatched_algorithm() {
	let mismatched = |alg: Algorithm, other: Algorithm| {
		let mut jwk = Key::generate(alg, None).unwrap().export();
		jwk.algorithm = other;
		jwk.import().is_err()
	};
	// Each key type with an algorithm from another type, and each curve with the other's.
	assert!(mismatched(Algorithm::HS256, Algorithm::ES256));
	assert!(mismatched(Algorithm::RS256, Algorithm::HS256));
	assert!(mismatched(Algorithm::ES256, Algorithm::ES384));
	assert!(mismatched(Algorithm::ES384, Algorithm::RS384));
	assert!(mismatched(Algorithm::EdDSA, Algorithm::ES256));
	// Within its own family, a key may switch algorithm.
	assert!(!mismatched(Algorithm::RS256, Algorithm::PS512));
	assert!(!mismatched(Algorithm::HS256, Algorithm::HS512));

	// The same check runs when parsing, alone or in a set.
	let mut jwk = Key::generate(Algorithm::HS256, None).unwrap().export();
	jwk.algorithm = Algorithm::ES256;
	let json = serde_json::to_string(&jwk).unwrap();
	assert!(json.parse::<Key>().is_err());
	assert!(serde_json::from_str::<crate::KeySet>(&format!("{{\"keys\":[{json}]}}")).is_err());
}

#[test]
fn private_rsa_requires_complete_components() {
	let key = Key::generate(Algorithm::RS256, None).unwrap();
	let original = serde_json::to_value(&key).unwrap();
	for field in ["d", "p", "q", "dp", "dq", "qi"] {
		let mut incomplete = original.clone();
		incomplete.as_object_mut().unwrap().retain(|k, _| k != field);
		// A verify-only import must not silently discard malformed private material.
		incomplete["key_ops"] = serde_json::json!(["verify"]);
		let error = serde_json::from_value::<Key>(incomplete).expect_err(field);
		assert!(error.to_string().contains(field), "{field}: {error}");
	}
}

#[test]
fn private_rsa_refuses_a_repeated_member() {
	let key = Key::generate(Algorithm::RS256, None).unwrap();
	let json = serde_json::to_string(&key).unwrap();
	for field in RSA_PRIVATE_FIELDS {
		// The flattened private fields are read apart from the rest, so check each one.
		let repeated = format!("{{\"{field}\":\"AQ\",{}", &json[1..]);
		let error = Key::from_str(&repeated).expect_err(field);
		assert!(error.to_string().contains("duplicate field"), "{field}: {error}");
	}
}

#[kio::test]
async fn private_rsa_uses_supplied_crt_parameters() {
	let key = Key::generate(Algorithm::RS256, None).unwrap();
	for field in ["dp", "dq", "qi"] {
		let mut json = serde_json::to_value(&key).unwrap();
		json[field] = serde_json::json!("AQ");
		let invalid: Key = serde_json::from_value(json).unwrap();
		assert!(
			invalid.sign(&create_test_claims()).is_err(),
			"{field} was silently recomputed"
		);
	}
}

#[kio::test]
async fn ec_private_key_must_match_its_public_point() {
	let other = Key::generate(Algorithm::ES256, None).unwrap();
	let KeyMaterial::EC { d: other_d, .. } = &other.material else {
		unreachable!("ES256 keys are EC");
	};
	let mut jwk = Key::generate(Algorithm::ES256, None).unwrap().export();
	let KeyMaterial::EC { d, .. } = &mut jwk.material else {
		unreachable!("ES256 keys are EC");
	};
	d.clone_from(other_d);

	// Its tokens would verify under neither key's published half.
	assert!(jwk.import().unwrap().sign(&create_test_claims()).is_err());
}

#[kio::test]
async fn test_legacy_scoped_key_signs_within_its_prefixes() {
	// A key minted by moq-token-cli with `--root demo --put room`.
	let json = r#"{"kty":"oct","alg":"HS256","key_ops":["sign","verify"],"k":"Fp8kipWUJeUFqeSqWym_tRC_tyI8z-QpqopIGrbrD68","scope":{"root":"demo","put":["room"]}}"#;
	let key = Key::from_str(json).unwrap();
	assert_eq!(key.scope.as_ref().unwrap().publish, prefixes(&["room"]));

	let inside = Claims {
		root: "demo/room".into(),
		publish: prefixes(&["alice"]).into(),
		..Default::default()
	};
	let outside = Claims {
		root: "demo".into(),
		publish: prefixes(&["lobby"]).into(),
		..Default::default()
	};
	assert!(key.verify(&key.sign(&inside).unwrap()).is_ok());
	assert!(matches!(key.sign(&outside), Err(crate::Error::ScopeExceeded)));

	// Written back as the subtree pattern every release reads it as (`wire::alias`).
	assert!(
		serde_json::to_string(&key)
			.unwrap()
			.contains(r#""scope":{"root":"demo","publish":["room/**"]}"#)
	);
}

/// Every algorithm signs what it, and its published half, verifies, and nothing another
/// algorithm's key does. The published half carries no private material.
#[kio::test]
async fn every_algorithm_verifies_only_its_own_tokens() {
	use Algorithm::*;
	let claims = create_test_claims();
	let signed: Vec<_> = [
		HS256, HS384, HS512, RS256, RS384, RS512, PS256, PS384, PS512, ES256, ES384, EdDSA,
	]
	.into_iter()
	.map(|algorithm| {
		let kid = crate::KeyId::decode("test-id").unwrap();
		let key = Key::generate(algorithm, Some(kid)).unwrap();
		assert_eq!(key.algorithm, algorithm);
		assert_eq!(key.operations, sign_verify());
		let token = key.sign(&claims).unwrap();
		(key, token)
	})
	.collect();
	for (key, token) in &signed {
		let alg = key.algorithm;
		let verified = key.verify(token).unwrap();
		assert_eq!(verified.root, claims.root, "{alg:?}");
		assert_eq!(verified.publish, claims.publish, "{alg:?}");
		assert_eq!(verified.subscribe, claims.subscribe, "{alg:?}");
		for (other, _) in signed.iter().filter(|(other, _)| other.algorithm != alg) {
			assert!(other.verify(token).is_err(), "{:?} verified {alg:?}", other.algorithm);
		}

		if matches!(alg, HS256 | HS384 | HS512) {
			assert!(key.public().is_err(), "a shared secret has no public half");
			continue;
		}
		let public = key.public().unwrap();
		assert_eq!(public.verify(token).unwrap().root, claims.root, "{alg:?}");
		assert!(public.sign(&claims).is_err(), "{alg:?}");
		assert_eq!(public.kid, key.kid);
		assert_eq!(public.operations, [KeyOperation::Verify].into());
		let (public, private) = (
			serde_json::to_value(&public).unwrap(),
			serde_json::to_value(key).unwrap(),
		);
		for (field, value) in private.as_object().unwrap() {
			match field.as_str() {
				"d" | "p" | "q" | "dp" | "dq" | "qi" => assert!(public.get(field).is_none(), "{alg:?}: {field}"),
				"key_ops" => {}
				_ => assert_eq!(public.get(field), Some(value), "{alg:?}: {field}"),
			}
		}
	}
}

#[test]
fn generated_material_fits_the_algorithm() {
	for (algorithm, len) in [(Algorithm::HS256, 32), (Algorithm::HS384, 48), (Algorithm::HS512, 64)] {
		let key = Key::generate(algorithm, None).unwrap();
		assert_eq!(key.kid, None);
		assert!(matches!(&key.material, KeyMaterial::OCT { secret } if secret.len() == len));
	}
	let key = Key::generate(Algorithm::RS512, None).unwrap();
	assert!(matches!(
		&key.material,
		KeyMaterial::RSA { public, private: Some(_) } if public.n.len() == 256 && public.e.len() == 3
	));
}

/// A key reads back whole from each encoding: unpadded base64url, which it is written as, raw
/// JSON, a padded secret, and omitted `key_ops`, which default to both.
#[test]
fn every_encoding_reads_back_the_key() {
	let key = create_test_key();
	let json = serde_json::to_string(&key).unwrap();
	let secret = "dGVzdC1zZWNyZXQtdGhhdC1pcy1sb25nLWVub3VnaC1mb3ItaG1hYy1zaGEyNTY";
	assert!(json.contains(&format!(r#""k":"{secret}""#)), "{json}");

	let encoded = key.to_base64().unwrap();
	let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
		.decode(&encoded)
		.unwrap();
	assert_eq!(decoded, json.as_bytes());
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("key.jwk");
	key.to_file(&path).unwrap();
	assert_eq!(std::fs::read_to_string(&path).unwrap(), encoded);

	for text in [
		encoded,
		json,
		format!(r#"{{"kty":"oct","alg":"HS256","key_ops":["sign","verify"],"k":"{secret}=","kid":"test-key-1"}}"#),
		format!(r#"{{"kty":"oct","alg":"HS256","k":"{secret}","kid":"test-key-1"}}"#),
	] {
		std::fs::write(&path, &text).unwrap();
		for loaded in [Key::from_str(&text).unwrap(), Key::from_file(&path).unwrap()] {
			assert_eq!(loaded.algorithm, key.algorithm, "{text}");
			assert_eq!(loaded.operations, key.operations, "{text}");
			assert_eq!(loaded.kid, key.kid, "{text}");
			let KeyMaterial::OCT { secret } = &loaded.material else {
				panic!("expected an oct key: {text}");
			};
			assert_eq!(secret, b"test-secret-that-is-long-enough-for-hmac-sha256", "{text}");
		}
	}
}

/// Defaulting `key_ops` must not let a weak or truncated file parse into a working key.
#[test]
fn malformed_keys_are_refused() {
	let rsa = serde_json::to_string(&Key::generate(Algorithm::RS256, None).unwrap()).unwrap();
	for json in [
		"invalid json",
		r#"{"alg":"HS256","key_ops":["sign","verify"],"k":"Fp8kipWUJeUFqeSqWym_tRC_tyI8z-QpqopIGrbrD68"}"#,
		r#"{"kty":"oct","alg":"HS256"}"#,
		r#"{"kty":"oct","alg":"HS256","k":""}"#,
		// 16 bytes, below the 32-byte minimum.
		r#"{"kty":"oct","alg":"HS256","k":"AAAAAAAAAAAAAAAAAAAAAA"}"#,
		// Multi-prime RSA.
		&format!(r#"{{"oth":[],{}"#, &rsa[1..]),
	] {
		assert!(Key::from_str(json).is_err(), "{json}");
	}
	// However the Jwk was built, not just when deserialized.
	for (len, fits) in [(31, false), (32, true)] {
		let jwk = Jwk::new(Algorithm::HS256, KeyMaterial::OCT { secret: vec![0; len] });
		assert_eq!(jwk.import().is_ok(), fits, "{len} bytes");
	}
}

#[kio::test]
async fn a_key_only_does_what_its_operations_allow() {
	let key = create_test_key();
	let token = key.sign(&create_test_claims()).unwrap();
	let err = key
		.clone()
		.with_operations([KeyOperation::Verify])
		.sign(&create_test_claims())
		.unwrap_err();
	assert!(err.to_string().contains("key does not support signing"), "{err}");
	let err = key
		.clone()
		.with_operations([KeyOperation::Sign])
		.verify(&token)
		.unwrap_err();
	assert!(err.to_string().contains("key does not support verification"), "{err}");

	assert!(key.verify("invalid-token").is_err());
	assert!(
		matches!(key.sign(&Claims::default()), Err(crate::Error::UselessToken)),
		"a token granting nothing is never minted"
	);
}

#[cfg(unix)]
mod permissions {
	use super::*;
	use std::os::unix::fs::PermissionsExt;

	fn mode(path: &std::path::Path) -> u32 {
		std::fs::metadata(path).unwrap().permissions().mode() & 0o777
	}

	#[test]
	fn private_key_is_owner_only() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("key.jwk");
		create_test_key().to_file(&path).unwrap();
		assert_eq!(mode(&path), 0o600);
	}

	#[test]
	fn private_key_tightens_existing_file() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("key.jwk");
		std::fs::write(&path, "stale").unwrap();
		std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

		create_test_key().to_file(&path).unwrap();
		assert_eq!(mode(&path), 0o600);

		// The old contents are gone, not just hidden behind the new mode.
		let contents = std::fs::read_to_string(&path).unwrap();
		assert!(!contents.contains("stale"));
	}

	#[test]
	fn public_key_keeps_default_permissions() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("key.jwk");
		std::fs::write(&path, "").unwrap();
		std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

		let public = Key::generate(Algorithm::ES256, None).unwrap().public().unwrap();
		public.to_file(&path).unwrap();
		assert_eq!(mode(&path), 0o644);
	}
}
