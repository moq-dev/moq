use crate::error::KeyError;
use crate::{Claims, Key, KeyOperation};
use hashbrown::HashMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

/// JWK Set to spec <https://datatracker.ietf.org/doc/html/rfc7517#section-5>
///
/// No two keys share a `kid`: a token selects its key by `kid`, so a duplicate would make the
/// verifying key depend on the order the set happens to list them in.
///
/// `Debug` prints each key's redacted `Debug`, never its secret.
#[derive(Default, Clone, Debug)]
pub struct KeySet {
	keys: Vec<Arc<Key>>,
	// Each `kid` to its key's index in `keys`, so a lookup costs one hash however large the set and
	// never walks every key's heap-allocated `kid`.
	kids: HashMap<String, usize>,
}

impl Serialize for KeySet {
	fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
	where
		S: Serializer,
	{
		// Serialize as a struct with a `keys` field
		use serde::ser::SerializeStruct;

		let mut state = serializer.serialize_struct("KeySet", 1)?;
		state.serialize_field("keys", &self.keys.iter().map(|k| k.as_ref()).collect::<Vec<_>>())?;
		state.end()
	}
}

impl<'de> Deserialize<'de> for KeySet {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: Deserializer<'de>,
	{
		// Deserialize into a temporary Vec<Key>
		#[derive(Deserialize)]
		struct RawKeySet {
			keys: Vec<Key>,
			// Without a catch-all, serde_json skips an unread member checking only its syntax,
			// so `1e400`, a lone surrogate, or nesting past the recursion limit got through.
			// Flattening buffers every member, refusing those as a key's own members are.
			#[serde(flatten)]
			_unread: std::collections::HashMap<String, serde::de::IgnoredAny>,
		}

		let raw = RawKeySet::deserialize(deserializer)?;
		KeySet::new(raw.keys).map_err(serde::de::Error::custom)
	}
}

impl FromStr for KeySet {
	type Err = crate::Error;

	/// Parse a set from a JSON string.
	fn from_str(s: &str) -> crate::Result<Self> {
		Ok(serde_json::from_str(s)?)
	}
}

impl KeySet {
	/// A set of `keys`, refusing two that share a `kid`.
	pub fn new<K: Into<Arc<Key>>>(keys: impl IntoIterator<Item = K>) -> Result<Self, KeyError> {
		let keys: Vec<Arc<Key>> = keys.into_iter().map(Into::into).collect();
		let mut kids = HashMap::new();
		for (index, key) in keys.iter().enumerate() {
			let Some(kid) = key.kid.as_ref() else { continue };
			if kids.insert(kid.encode().to_owned(), index).is_some() {
				return Err(KeyError::DuplicateKid(kid.to_string()));
			}
		}
		Ok(Self { keys, kids })
	}

	/// The keys, in the order the set lists them.
	pub fn keys(&self) -> &[Arc<Key>] {
		&self.keys
	}

	/// Load a set from a JSON file.
	pub fn from_file<P: AsRef<Path>>(path: P) -> crate::Result<Self> {
		let json = std::fs::read_to_string(&path)?;
		Ok(serde_json::from_str(&json)?)
	}

	/// Encode the set as JSON, the form [`to_file`](Self::to_file) writes.
	pub fn to_json(&self) -> crate::Result<String> {
		Ok(serde_json::to_string(&self)?)
	}

	/// Write the set to a file as JSON.
	///
	/// A set holding any private key is written owner-only (mode `0600` on Unix), including when
	/// it overwrites a file that was more permissive.
	pub fn to_file<P: AsRef<Path>>(&self, path: P) -> crate::Result<()> {
		let json = self.to_json()?;
		let private = self.keys.iter().any(|key| key.is_private());
		crate::fs::write(path.as_ref(), &json, private)?;
		Ok(())
	}

	/// Copy the set with each key's private parts removed, failing on a symmetric key, which has no public half, and on a key that cannot verify.
	pub fn public(&self) -> crate::Result<KeySet> {
		Ok(KeySet {
			keys: self
				.keys
				.iter()
				.map(|key| key.as_ref().public().map(Arc::new))
				.collect::<Result<Vec<Arc<Key>>, _>>()?,
			kids: self.kids.clone(),
		})
	}

	/// Find the key with the given key ID.
	pub fn find(&self, kid: &str) -> Option<Arc<Key>> {
		self.kids.get(kid).map(|&index| self.keys[index].clone())
	}

	/// Sign the claims with the first key in the set that supports signing. A set of several
	/// keys signs only with one that has a `kid`, since it verifies only a token naming one.
	pub fn sign(&self, payload: &Claims) -> crate::Result<String> {
		let multiple = self.keys.len() > 1;
		let key = self
			.keys
			.iter()
			.find(|key| {
				key.operations.contains(&KeyOperation::Sign) && key.is_private() && (!multiple || key.kid.is_some())
			})
			.ok_or(KeyError::NoSigningKey)?;
		key.sign(payload)
	}

	/// Verify a token with the key matching its `kid` header, returning its claims.
	///
	/// A token without a `kid` is accepted only when the set holds exactly one key and that key has no `kid`.
	pub fn verify(&self, token: &str) -> crate::Result<Claims> {
		self.key(token)?.verify(token)
	}

	pub(crate) fn key(&self, token: &str) -> crate::Result<Arc<Key>> {
		let header = jsonwebtoken::decode_header(token)?;
		match header.kid {
			Some(kid) => self
				.find(kid.as_str())
				.ok_or_else(|| crate::Error::from(KeyError::KeyNotFound(kid))),
			None => {
				// If we only have one key we can use it without a kid
				if self.keys.len() == 1 {
					Ok(self.keys[0].clone())
				} else {
					Err(KeyError::MissingKid.into())
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn prefixes(texts: &[&str]) -> crate::Prefixes {
		texts.iter().map(|text| text.parse().unwrap()).collect()
	}
	use crate::Algorithm;

	use std::time::Duration;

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

	fn create_test_key(kid: Option<&str>) -> Key {
		let kid = kid.map(|s| crate::KeyId::decode(s).unwrap());
		Key::generate(Algorithm::ES256, kid).expect("failed to generate key")
	}

	#[test]
	fn new_refuses_a_duplicate_kid() {
		let set = KeySet::new([create_test_key(Some("1")), create_test_key(Some("1"))]);
		assert!(matches!(set, Err(KeyError::DuplicateKid(kid)) if kid == "1"));
		let set = KeySet::new([create_test_key(Some("1")), create_test_key(None), create_test_key(None)]).unwrap();
		assert_eq!(set.keys().len(), 3);
	}

	/// A parsed set runs the same check, so a key set handed over in memory and one
	/// read from a file refuse a repeated `kid` alike.
	#[test]
	fn parsing_refuses_a_duplicate_kid() {
		let key = r#"{"kty":"oct","k":"2AJvfDJMVfWe9WMRPJP-4zCGN8F62LOy3dUr--rogR8","alg":"HS256","key_ops":["verify","sign"],"kid":"1"}"#;
		let json = format!(r#"{{"keys":[{key},{key}]}}"#);
		let err = KeySet::from_str(&json).unwrap_err();
		assert!(err.to_string().contains("duplicate kid 1"), "{err}");
	}

	#[test]
	fn test_keyset_from_str_valid() {
		let json = r#"{"keys":[{"kty":"oct","k":"2AJvfDJMVfWe9WMRPJP-4zCGN8F62LOy3dUr--rogR8","alg":"HS256","key_ops":["verify","sign"],"kid":"1"}]}"#;
		let set = KeySet::from_str(json);
		assert!(set.is_ok());
		let set = set.unwrap();
		assert_eq!(set.keys.len(), 1);
		assert_eq!(set.keys[0].kid.as_ref().map(|k| k.encode()), Some("1"));
		assert!(set.find("1").is_some());
	}

	#[test]
	fn test_keyset_serde_round_trip() {
		let key1 = create_test_key(Some("1"));
		let key2 = create_test_key(Some("2"));
		let set = KeySet::new(vec![Arc::new(key1), Arc::new(key2)]).unwrap();

		let json = set.to_json().unwrap();
		let deserialized = KeySet::from_str(&json).unwrap();

		assert_eq!(deserialized.keys.len(), 2);
		assert!(deserialized.find("1").is_some());
		assert!(deserialized.find("2").is_some());
	}

	#[test]
	fn test_find_key_missing() {
		let key = create_test_key(Some("my-key"));
		let set = KeySet::new(vec![Arc::new(key)]).unwrap();

		let found = set.find("other-key");
		assert!(found.is_none());
	}

	#[test]
	fn find_picks_each_kid_in_a_large_set_and_its_public_copy() {
		let keys: Vec<Key> = (0..32).map(|i| create_test_key(Some(&format!("k{i}")))).collect();
		let set = KeySet::new(keys.into_iter().chain([create_test_key(None)])).unwrap();
		let public = set.public().unwrap();
		for i in 0..32 {
			let kid = format!("k{i}");
			for set in [&set, &public] {
				let key = set.find(&kid).unwrap();
				assert_eq!(key.kid.as_ref().map(|kid| kid.encode()), Some(kid.as_str()));
			}
		}
		assert!(set.find("k32").is_none());
	}

	#[test]
	fn test_find_key_no_kid() {
		let key = create_test_key(None);
		let set = KeySet::new(vec![Arc::new(key)]).unwrap();

		let found = set.find("any-key");
		assert!(found.is_none());
	}

	#[kio::test]
	async fn test_sign_skips_public_only_key() {
		let private = create_test_key(Some("active"));
		let public = create_test_key(Some("old"))
			.public()
			.unwrap()
			.with_operations([KeyOperation::Sign, KeyOperation::Verify]);

		let set = KeySet::new(vec![Arc::new(public), Arc::new(private)]).unwrap();

		let token = set.sign(&create_test_claims()).unwrap();
		let header = jsonwebtoken::decode_header(&token).unwrap();
		assert_eq!(header.kid.as_deref(), Some("active"));
	}

	#[test]
	fn test_public() {
		// Use asymmetric key (ES256) so we can separate public/private
		let key = create_test_key(Some("1"));

		let set = KeySet::new(vec![Arc::new(key)]).unwrap();

		let public_set = set.public().expect("failed to convert to public set");
		assert_eq!(public_set.keys.len(), 1);

		let public_key = &public_set.keys[0];
		assert_eq!(public_key.kid.as_ref().map(|k| k.encode()), Some("1"));
		assert!(public_key.operations.contains(&KeyOperation::Verify));
		assert!(!public_key.operations.contains(&KeyOperation::Sign));
	}

	#[test]
	fn test_public_fails_for_symmetric() {
		let key = Key::generate(Algorithm::HS256, Some(crate::KeyId::decode("sym").unwrap())).unwrap();
		let set = KeySet::new(vec![Arc::new(key)]).unwrap();

		let result = set.public();
		assert!(result.is_err());
	}

	#[kio::test]
	async fn test_encode_no_signing_key() {
		let key = create_test_key(Some("1")).with_operations([KeyOperation::Verify]);
		let set = KeySet::new(vec![Arc::new(key)]).unwrap();
		let claims = create_test_claims();

		let result = set.sign(&claims);
		assert!(result.is_err());
		assert!(result.unwrap_err().to_string().contains("cannot find signing key"));
	}

	/// A set of several keys verifies only a token naming its key, so it never signs one
	/// that cannot, and a lone key without a `kid` still signs.
	#[kio::test]
	async fn a_set_of_several_keys_signs_with_a_kid() {
		let claims = create_test_claims();
		let anonymous = Arc::new(create_test_key(None));
		let set = KeySet::new(vec![anonymous.clone(), Arc::new(create_test_key(Some("1")))]).unwrap();
		set.verify(&set.sign(&claims).unwrap()).unwrap();

		let set = KeySet::new(vec![anonymous.clone(), Arc::new(create_test_key(None))]).unwrap();
		assert!(set.sign(&claims).is_err());

		let set = KeySet::new(vec![anonymous]).unwrap();
		set.verify(&set.sign(&claims).unwrap()).unwrap();
	}

	#[kio::test]
	async fn test_decode_success_with_kid() {
		let key = create_test_key(Some("1"));
		let set = KeySet::new(vec![Arc::new(key)]).unwrap();
		let claims = create_test_claims();

		let token = set.sign(&claims).unwrap();
		let decoded = set.verify(&token).unwrap();

		assert_eq!(decoded.root, claims.root);
	}

	#[kio::test]
	async fn test_decode_success_single_key_no_kid() {
		// Create a key without KID
		let key = create_test_key(None);
		let claims = create_test_claims();

		// Encode using the key directly
		let token = key.sign(&claims).unwrap();

		let set = KeySet::new(vec![Arc::new(key)]).unwrap();

		// Decode using the set
		let decoded = set.verify(&token).unwrap();
		assert_eq!(decoded.root, claims.root);
	}

	#[kio::test]
	async fn test_decode_fail_multiple_keys_no_kid() {
		let key1 = create_test_key(None);
		let key2 = create_test_key(None);

		let set = KeySet::new(vec![Arc::new(key1), Arc::new(key2)]).unwrap();

		let claims = create_test_claims();
		// Encode with one of the keys directly
		let token = set.keys[0].sign(&claims).unwrap();

		let result = set.verify(&token);
		assert!(result.is_err());
		assert!(result.unwrap_err().to_string().contains("missing kid"));
	}

	#[kio::test]
	async fn test_decode_fail_unknown_kid() {
		let key1 = create_test_key(Some("1"));
		let key2 = create_test_key(Some("2"));

		let set1 = KeySet::new(vec![Arc::new(key1)]).unwrap();
		let set2 = KeySet::new(vec![Arc::new(key2)]).unwrap();

		let claims = create_test_claims();
		let token = set1.sign(&claims).unwrap();

		let result = set2.verify(&token);
		assert!(result.is_err());
		assert!(result.unwrap_err().to_string().contains("cannot find key with kid 1"));
	}

	#[test]
	fn test_file_io() {
		let key = create_test_key(Some("1"));
		let set = KeySet::new(vec![Arc::new(key)]).unwrap();

		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("keyset.json");

		set.to_file(&path).expect("failed to write to file");

		let loaded = KeySet::from_file(&path).expect("failed to read from file");
		assert_eq!(loaded.keys.len(), 1);
		assert_eq!(loaded.keys[0].kid.as_ref().map(|k| k.encode()), Some("1"));
	}

	#[cfg(unix)]
	#[test]
	fn test_file_io_permissions() {
		use std::os::unix::fs::PermissionsExt;

		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("keyset.json");

		let set = KeySet::new(vec![Arc::new(create_test_key(Some("1")))]).unwrap();
		set.to_file(&path).expect("failed to write to file");

		let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
		assert_eq!(mode, 0o600, "a set holding a private key must be owner-only");
	}
}
