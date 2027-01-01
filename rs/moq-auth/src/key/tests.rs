use super::*;
use base64::Engine;
use jsonwebtoken::{Header, encode};
use kio::clock::Wall;
use std::time::Duration;

fn claims() -> Claims {
	Claims::default()
		.with_root("room")
		.with_publish(["cam".parse().unwrap()])
		.with_expires(kio::clock::wall() + Duration::from_secs(3600))
}

fn signer() -> SigningKey {
	SigningKey::generate(Algorithm::HS256, Some("test".parse().unwrap())).unwrap()
}

fn prefixes(texts: &[&str]) -> crate::Prefixes {
	texts.iter().map(|text| text.parse().unwrap()).collect()
}

fn test_claims() -> Claims {
	Claims {
		root: "test-path".into(),
		publish: prefixes(&["test-pub"]).into(),
		subscribe: prefixes(&["test-sub"]).into(),
		expires: Some(kio::clock::wall() + Duration::from_secs(3600)),
		issued: Some(kio::clock::wall()),
		..Default::default()
	}
}

fn sign_raw(key: &SigningKey, payload: serde_json::Value) -> String {
	let mut header = Header::new(key.algorithm.jwt());
	header.kid = key.kid.as_ref().map(ToString::to_string);
	encode(&header, &payload, key.to_encoding_key().unwrap()).unwrap()
}

#[kio::test]
async fn sign_and_verify_are_directional() {
	let signer = signer();
	let token = signer.sign(&claims()).unwrap();
	assert_eq!(signer.verifying().unwrap().verify(&token).unwrap().root, "room");
	let public = SigningKey::generate(Algorithm::ES256, Some("ec".parse().unwrap()))
		.unwrap()
		.verifying()
		.unwrap();
	assert!(public.to_jwk().material.clone().into_public().is_ok());
}

#[test]
fn hmac_verifier_retains_secret_but_public_asymmetric_drops_private() {
	let signer = signer();
	let verifier = signer.verifying().unwrap();
	assert!(matches!(verifier.material, KeyMaterial::OCT { .. }));
	assert!(matches!(
		signer.to_jwk().public(),
		Err(crate::Error::Key(KeyError::NoPublicKey))
	));
	let asymmetric = SigningKey::generate(Algorithm::ES256, None).unwrap();
	let jwk = asymmetric.verifying().unwrap().to_jwk();
	assert!(matches!(jwk.material, KeyMaterial::EC { d: None, .. }));
}

#[test]
fn invalid_direction_is_refused() {
	let signer = signer();
	let mut jwk = signer.to_jwk();
	jwk.operations = [KeyOperation::Verify].into();
	assert!(matches!(
		jwk.into_signing(),
		Err(crate::Error::Key(KeyError::SignUnsupported))
	));
	let mut jwk = signer.to_jwk();
	jwk.operations = [KeyOperation::Sign].into();
	assert!(matches!(
		jwk.into_verifying(),
		Err(crate::Error::Key(KeyError::VerifyUnsupported))
	));
}

#[test]
fn jwk_round_trip() {
	let key = signer();
	let encoded = key.to_base64().unwrap();
	let dto: Jwk = encoded.parse().unwrap();
	assert_eq!(dto.kid, key.kid);
	assert_eq!(dto.algorithm, key.algorithm);
	assert!(dto.into_signing().is_ok());
}

#[test]
fn malformed_material_fails_at_import() {
	let mut jwk = signer().to_jwk();
	jwk.algorithm = Algorithm::ES256;
	assert!(jwk.into_verifying().is_err());
}

#[test]
fn derived_signers_cannot_widen_scope() {
	let parent = signer()
		.with_scope(crate::Scope::new("room", prefixes(&["live"]), prefixes(&[])))
		.unwrap();
	let child = parent
		.clone()
		.with_scope(crate::Scope::new("room/live", prefixes(&["cam"]), prefixes(&[])))
		.unwrap();
	assert!(child.clone().with_scope(child.scope().unwrap().clone()).is_ok());
	for wider in [
		parent.scope().unwrap().clone(),
		crate::Scope::new("room", prefixes(&["lively"]), prefixes(&[])),
		crate::Scope::new("room/live/cam", prefixes(&[]), prefixes(&[""])),
		child.scope().unwrap().clone().with_push(prefixes(&[""])),
		child.scope().unwrap().clone().with_listen(prefixes(&[""])),
	] {
		assert!(matches!(
			child.clone().with_scope(wider),
			Err(crate::Error::ScopeExceeded)
		));
	}
}

#[test]
fn scope_is_enforced_when_signing_and_verifying() {
	let unrestricted = signer();
	let scoped = unrestricted
		.clone()
		.with_scope(crate::Scope {
			root: "test-path".into(),
			publish: prefixes(&["allowed"]),
			..Default::default()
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
	assert!(matches!(
		scoped.verifying().unwrap().verify(&forged),
		Err(crate::Error::ScopeExceeded)
	));
}

#[test]
fn strict_claims_and_key_ids_are_checked() {
	let key = signer();
	let payload = serde_json::json!({"custom": "accepted", "exp": 1, "aud": "other-service"});
	let mut header = Header::new(Algorithm::HS256.jwt());
	header.kid = key.kid.as_ref().map(ToString::to_string);
	let token = encode(&header, &payload, key.to_encoding_key().unwrap()).unwrap();
	assert!(key.verifying().unwrap().verify(&token).is_err());
	header.kid = Some("someone-else".into());
	let wrong_kid = encode(&header, &payload, key.to_encoding_key().unwrap()).unwrap();
	assert!(matches!(
		key.verifying().unwrap().verify(&wrong_kid),
		Err(crate::Error::Key(KeyError::KeyNotFound(_)))
	));
}

#[kio::test]
async fn registered_claims_and_not_before_are_checked() {
	let key = signer();
	let now = kio::clock::wall()
		.checked_duration_since(Wall::UNIX_EPOCH)
		.unwrap()
		.as_secs();
	let valid = sign_raw(
		&key,
		serde_json::json!({"root": "room", "publish": [""], "iss": "api", "sub": "alice", "jti": "1", "iat": now}),
	);
	assert_eq!(key.verifying().unwrap().verify(&valid).unwrap().root, "room");
	let future = sign_raw(
		&key,
		serde_json::json!({"root": "room", "publish": [""], "nbf": now + 3600}),
	);
	assert!(matches!(
		key.verifying().unwrap().verify(&future),
		Err(crate::Error::TokenNotYetValid)
	));
}

#[test]
fn invalid_scopes_and_roots_are_refused() {
	let key = signer();
	assert!(matches!(
		key.clone().with_scope(crate::Scope::default()),
		Err(crate::Error::UselessScope)
	));
	for root in ["/room", "room/", "a//b", r"a\b"] {
		let claims = Claims {
			root: root.into(),
			publish: prefixes(&[""]).into(),
			..Default::default()
		};
		assert!(
			matches!(key.sign(&claims), Err(crate::Error::InvalidRoot(_))),
			"{root:?}"
		);
	}
}

#[test]
fn debug_and_encoding_do_not_leak_secrets() {
	let key = signer();
	let debug = format!("{key:?}");
	assert!(debug.contains("algorithm: HS256"));
	assert!(!debug.contains("secret"));
	let json = serde_json::to_string(&key.to_jwk()).unwrap();
	let encoded = key.to_base64().unwrap();
	assert_eq!(
		base64::engine::general_purpose::URL_SAFE_NO_PAD
			.decode(encoded)
			.unwrap(),
		json.as_bytes()
	);
	let parsed = Jwk::parse(&json).unwrap();
	assert_eq!(parsed.kid, key.kid);
}

#[test]
fn mismatched_and_malformed_keys_are_refused() {
	let mut jwk = SigningKey::generate(Algorithm::HS256, None).unwrap().to_jwk();
	jwk.algorithm = Algorithm::ES256;
	assert!(jwk.clone().into_signing().is_err());
	assert!(jwk.into_verifying().is_err());
	for text in ["invalid json", r#"{"kty":"oct","alg":"HS256"}"#] {
		assert!(Jwk::parse(text).is_err(), "{text}");
	}
	for text in [
		r#"{"kty":"oct","alg":"HS256","k":""}"#,
		r#"{"kty":"oct","alg":"HS256","k":"AAAAAAAAAAAAAAAAAAAAAA"}"#,
	] {
		assert!(Jwk::parse(text).and_then(Jwk::into_verifying).is_err(), "{text}");
	}
}

#[test]
fn rsa_private_material_must_be_complete() {
	let key = SigningKey::generate(Algorithm::RS256, None).unwrap();
	let mut value = serde_json::to_value(key.to_jwk()).unwrap();
	value.as_object_mut().unwrap().retain(|field, _| field != "qi");
	assert!(serde_json::from_value::<Jwk>(value).is_err());
}

#[test]
fn repeated_rsa_private_members_are_refused() {
	let key = SigningKey::generate(Algorithm::RS256, None).unwrap();
	let json = serde_json::to_string(&key.to_jwk()).unwrap();
	let value: serde_json::Value = serde_json::from_str(&json).unwrap();
	let d = value["d"].as_str().unwrap();
	let field = format!(r#""d":"{d}""#);
	let duplicate = json.replacen(&field, &format!(r#"{field},"d":"{d}""#), 1);
	assert!(Jwk::parse(&duplicate).is_err());
}

#[kio::test]
async fn supplied_rsa_crt_parameters_are_used_for_signing() {
	let key = SigningKey::generate(Algorithm::RS256, None).unwrap();
	for field in ["dp", "dq", "qi"] {
		let mut value = serde_json::to_value(key.to_jwk()).unwrap();
		value[field] = "AQ".into();
		let parsed: Jwk = serde_json::from_value(value).unwrap();
		let result = parsed.into_signing().and_then(|key| key.sign(&test_claims()).map(drop));
		assert!(result.is_err(), "{field}");
	}
}

#[test]
fn ec_private_scalar_must_match_public_point() {
	let mut jwk = SigningKey::generate(Algorithm::ES256, None).unwrap().to_jwk();
	let KeyMaterial::EC { d: Some(d), .. } = &mut jwk.material else {
		unreachable!("generated ES256 key has private EC material");
	};
	d[0] ^= 1;
	assert!(jwk.into_signing().is_err());
}

#[test]
fn empty_key_operations_are_refused() {
	let mut jwk = signer().to_jwk();
	jwk.operations.clear();
	assert!(jwk.clone().into_signing().is_err());
	assert!(jwk.into_verifying().is_err());
}

#[kio::test]
async fn every_algorithm_verifies_with_its_directional_key() {
	for algorithm in [
		Algorithm::HS256,
		Algorithm::HS384,
		Algorithm::HS512,
		Algorithm::RS256,
		Algorithm::RS384,
		Algorithm::RS512,
		Algorithm::PS256,
		Algorithm::PS384,
		Algorithm::PS512,
		Algorithm::ES256,
		Algorithm::ES384,
		Algorithm::EdDSA,
	] {
		let key = SigningKey::generate(algorithm, Some("test-id".parse().unwrap())).unwrap();
		let token = key.sign(&test_claims()).unwrap();
		assert_eq!(
			key.verifying().unwrap().verify(&token).unwrap().root,
			"test-path",
			"{algorithm:?}"
		);
		if matches!(algorithm, Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512) {
			assert!(key.to_jwk().public().is_err());
		} else {
			assert!(matches!(
				key.verifying().unwrap().to_jwk().material,
				KeyMaterial::RSA { private: None, .. }
					| KeyMaterial::EC { d: None, .. }
					| KeyMaterial::OKP { d: None, .. }
			));
		}
	}
}

#[kio::test]
async fn operation_restrictions_are_enforced() {
	let key = signer();
	let token = key.sign(&test_claims()).unwrap();
	assert!(
		key.clone()
			.with_operations([KeyOperation::Verify])
			.sign(&test_claims())
			.is_err()
	);
	let verifier = key.verifying().unwrap();
	assert!(verifier.verify(&token).is_ok());
	let mut jwk = key.to_jwk();
	jwk.operations = [KeyOperation::Sign].into();
	assert!(jwk.into_verifying().is_err());
}

#[cfg(unix)]
#[test]
fn private_key_files_are_owner_only() {
	use std::os::unix::fs::PermissionsExt;
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("key.jwk");
	key().to_file(&path).unwrap();
	assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);

	fn key() -> SigningKey {
		SigningKey::generate(Algorithm::HS256, None).unwrap()
	}
}

#[test]
fn verifier_set_public_strips_private_material_and_rejects_hmac() {
	let asymmetric = SigningKey::generate(Algorithm::ES256, Some("ec".parse().unwrap())).unwrap();
	let set = crate::VerifyingSet::new([asymmetric.verifying().unwrap()]).unwrap();
	let public = set.public().unwrap();
	assert!(matches!(public.keys()[0].material, KeyMaterial::EC { d: None, .. }));

	let hmac = crate::VerifyingSet::new([signer().verifying().unwrap()]).unwrap();
	assert!(matches!(hmac.public(), Err(crate::Error::Key(KeyError::NoPublicKey))));
}

trait PublicMaterial {
	fn into_public(self) -> crate::Result<KeyMaterial>;
}
impl PublicMaterial for KeyMaterial {
	fn into_public(self) -> crate::Result<KeyMaterial> {
		match self {
			KeyMaterial::EC { curve, x, y, .. } => Ok(KeyMaterial::EC { curve, x, y, d: None }),
			other => Ok(other),
		}
	}
}
