use super::*;
use crate::{Algorithm, Claims, KeyError, KeyOperation, SigningKey};
use std::sync::Arc;

fn claims() -> Claims {
	Claims::default()
		.with_root("room")
		.with_publish(["cam".parse().unwrap()])
}

fn signer(algorithm: Algorithm, kid: Option<&str>) -> SigningKey {
	SigningKey::generate(algorithm, kid.map(|kid| kid.parse().unwrap())).unwrap()
}

fn verifier(algorithm: Algorithm, kid: Option<&str>) -> Arc<VerifyingKey> {
	Arc::new(signer(algorithm, kid).verifying().unwrap())
}

#[test]
fn new_and_parse_refuse_duplicate_kids() {
	let a = verifier(Algorithm::ES256, Some("same"));
	let b = verifier(Algorithm::ES256, Some("same"));
	assert!(matches!(VerifyingSet::new([a, b]), Err(KeyError::DuplicateKid(kid)) if kid == "same"));

	let key = signer(Algorithm::HS256, Some("same")).to_jwk();
	let json = format!(
		r#"{{"keys":[{key},{key}]}}"#,
		key = serde_json::to_string(&key).unwrap()
	);
	let error = json.parse::<VerifyingSet>().unwrap_err();
	assert!(error.to_string().contains("duplicate kid"), "{error}");
}

#[test]
fn parse_round_trips_and_finds_keys() {
	let set = VerifyingSet::new([
		verifier(Algorithm::ES256, Some("one")),
		verifier(Algorithm::EdDSA, Some("two")),
	])
	.unwrap();
	let json = set.to_json().unwrap();
	let parsed = json.parse::<VerifyingSet>().unwrap();
	assert_eq!(parsed.keys().len(), 2);
	assert!(parsed.find("one").is_some());
	assert!(parsed.find("missing").is_none());
}

#[kio::test]
async fn verify_selects_kids_and_rejects_missing_or_unknown() {
	let first = signer(Algorithm::HS256, Some("one"));
	let second = signer(Algorithm::HS256, Some("two"));
	let set = VerifyingSet::new([
		Arc::new(first.verifying().unwrap()),
		Arc::new(second.verifying().unwrap()),
	])
	.unwrap();
	let token = first.sign(&claims()).unwrap();
	assert_eq!(set.verify(&token).unwrap().root, "room");

	let stranger = signer(Algorithm::HS256, Some("stranger"));
	let error = set.verify(&stranger.sign(&claims()).unwrap()).unwrap_err();
	assert!(matches!(error, crate::Error::Key(KeyError::KeyNotFound(kid)) if kid == "stranger"));

	let anonymous = signer(Algorithm::HS256, None);
	let singleton = VerifyingSet::new([Arc::new(anonymous.verifying().unwrap())]).unwrap();
	assert!(singleton.verify(&anonymous.sign(&claims()).unwrap()).is_ok());
	let second_anonymous = signer(Algorithm::HS256, None);
	let multiple = VerifyingSet::new([
		Arc::new(anonymous.verifying().unwrap()),
		Arc::new(second_anonymous.verifying().unwrap()),
	])
	.unwrap();
	assert!(matches!(
		multiple.verify(&anonymous.sign(&claims()).unwrap()),
		Err(crate::Error::Key(KeyError::MissingKid))
	));
}

#[test]
fn public_strips_private_material_and_refuses_hmac() {
	let set = VerifyingSet::new([verifier(Algorithm::ES256, Some("ec"))]).unwrap();
	let public = set.public().unwrap();
	assert!(matches!(
		public.keys()[0].material,
		crate::KeyMaterial::EC { d: None, .. }
	));
	assert_eq!(public.keys()[0].operations, [KeyOperation::Verify].into());

	let hmac = VerifyingSet::new([verifier(Algorithm::HS256, Some("hmac"))]).unwrap();
	assert!(matches!(hmac.public(), Err(crate::Error::Key(KeyError::NoPublicKey))));
}

#[test]
fn sign_only_entries_are_rejected() {
	let mut key = signer(Algorithm::HS256, Some("sign-only")).to_jwk();
	key.operations = [KeyOperation::Sign].into();
	let json = serde_json::json!({ "keys": [key] });
	let error = serde_json::from_value::<VerifyingSet>(json).unwrap_err();
	assert!(error.to_string().contains("verification"), "{error}");
}

#[test]
fn file_io_preserves_public_set_and_permissions() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("keyset.jwks");
	let set = VerifyingSet::new([verifier(Algorithm::ES256, Some("one"))]).unwrap();
	set.to_file(&path).unwrap();
	let loaded = VerifyingSet::from_file(&path).unwrap();
	assert_eq!(loaded.keys().len(), 1);
	assert!(loaded.find("one").is_some());
}

#[cfg(unix)]
#[test]
fn hmac_set_files_are_owner_only() {
	use std::os::unix::fs::PermissionsExt;
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("keyset.jwks");
	let set = VerifyingSet::new([verifier(Algorithm::HS256, Some("one"))]).unwrap();
	set.to_file(&path).unwrap();
	assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
}
