use crate::error::KeyError;
use crate::generate::generate;
use crate::{Algorithm, Claims};
use base64::Engine;
use jsonwebtoken::{DecodingKey, EncodingKey, Header};
use pkcs1::der::Encode;
use rind::{ecdsa, ed25519};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::str::FromStr;
use std::{collections::HashSet, fmt, path::Path as StdPath};

/// The most bytes a token may hold: room for lists of 1,024 realistic prefixes, within the 2 MiB
/// body an auth server reads. The shared corpus holds it to `@moq/auth`'s.
pub(crate) const MAX_TOKEN_BYTES: usize = 1024 * 1024;

/// Refuse a token longer than [`MAX_TOKEN_BYTES`].
fn bound_token(token: &str) -> crate::Result<()> {
	match token.len() > MAX_TOKEN_BYTES {
		true => Err(crate::Error::Jwt(format!(
			"token is longer than {MAX_TOKEN_BYTES} bytes"
		))),
		false => Ok(()),
	}
}

/// A token's header, unverified. Every read of a token starts here, so one that is too long is
/// refused before any of it is decoded or hashed.
pub(crate) fn header(token: &str) -> crate::Result<Header> {
	bound_token(token)?;
	Ok(jsonwebtoken::decode_header(token)?)
}

/// Cryptographic operations that a key can perform.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub enum KeyOperation {
	/// Compute a signature.
	Sign,
	/// Verify a signature.
	Verify,
}

/// <https://datatracker.ietf.org/doc/html/rfc7518#section-6>
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kty")]
#[non_exhaustive]
pub enum KeyMaterial {
	/// <https://datatracker.ietf.org/doc/html/rfc7518#section-6.2>
	EC {
		/// The curve the point lies on.
		#[serde(rename = "crv")]
		curve: EllipticCurve,
		/// The X-coordinate of an EC key
		#[serde(serialize_with = "serialize_base64url", deserialize_with = "deserialize_base64url")]
		x: Vec<u8>,
		/// The Y-coordinate of an EC key
		#[serde(serialize_with = "serialize_base64url", deserialize_with = "deserialize_base64url")]
		y: Vec<u8>,
		/// The private value of an EC key
		#[serde(
			default,
			skip_serializing_if = "Option::is_none",
			serialize_with = "serialize_base64url_optional",
			deserialize_with = "deserialize_base64url_optional"
		)]
		d: Option<Vec<u8>>,
	},
	/// <https://datatracker.ietf.org/doc/html/rfc7518#section-6.3>
	RSA {
		/// The public modulus and exponent.
		#[serde(flatten)]
		public: RsaPublicKey,
		/// The private parameters, absent for a public key.
		#[serde(
			flatten,
			skip_serializing_if = "Option::is_none",
			deserialize_with = "deserialize_rsa_private"
		)]
		private: Option<RsaPrivateKey>,
	},
	/// <https://datatracker.ietf.org/doc/html/rfc7518#section-6.4>
	#[serde(rename = "oct")]
	OCT {
		/// The secret key as base64url (unpadded). Must be at least 32 bytes once decoded.
		#[serde(
			rename = "k",
			serialize_with = "serialize_base64url",
			deserialize_with = "deserialize_base64url"
		)]
		secret: Vec<u8>,
	},
	/// <https://datatracker.ietf.org/doc/html/rfc8037#section-2>
	OKP {
		/// The curve the key belongs to.
		#[serde(rename = "crv")]
		curve: EllipticCurve,
		/// The public key bytes, base64url encoded in the JWK.
		#[serde(serialize_with = "serialize_base64url", deserialize_with = "deserialize_base64url")]
		x: Vec<u8>,
		/// The private key bytes, base64url encoded in the JWK, absent for a public key.
		#[serde(
			rename = "d",
			default,
			skip_serializing_if = "Option::is_none",
			serialize_with = "serialize_base64url_optional",
			deserialize_with = "deserialize_base64url_optional"
		)]
		d: Option<Vec<u8>>,
	},
}

/// Supported elliptic curves for EC and OKP key types.
///
/// See <https://datatracker.ietf.org/doc/html/rfc7518#section-6.2.1.1>
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub enum EllipticCurve {
	/// NIST P-256.
	#[serde(rename = "P-256")]
	P256,
	/// NIST P-384.
	#[serde(rename = "P-384")]
	P384,
	// jsonwebtoken doesn't support the ES512 algorithm, so we can't implement this
	// #[serde(rename = "P-521")]
	// P521,
	/// Ed25519, for OKP keys.
	#[serde(rename = "Ed25519")]
	Ed25519,
}

/// RSA public key parameters.
///
/// See <https://datatracker.ietf.org/doc/html/rfc7518#section-6.3.1>
#[derive(Clone, Serialize, Deserialize)]
pub struct RsaPublicKey {
	/// The modulus.
	#[serde(serialize_with = "serialize_base64url", deserialize_with = "deserialize_base64url")]
	pub n: Vec<u8>,
	/// The public exponent.
	#[serde(serialize_with = "serialize_base64url", deserialize_with = "deserialize_base64url")]
	pub e: Vec<u8>,
}

/// RSA private key parameters.
///
/// See <https://datatracker.ietf.org/doc/html/rfc7518#section-6.3.2>
#[derive(Clone, Serialize, Deserialize)]
pub struct RsaPrivateKey {
	/// The private exponent.
	#[serde(serialize_with = "serialize_base64url", deserialize_with = "deserialize_base64url")]
	pub d: Vec<u8>,
	/// The first prime factor.
	#[serde(serialize_with = "serialize_base64url", deserialize_with = "deserialize_base64url")]
	pub p: Vec<u8>,
	/// The second prime factor.
	#[serde(serialize_with = "serialize_base64url", deserialize_with = "deserialize_base64url")]
	pub q: Vec<u8>,
	/// The first factor's CRT exponent.
	#[serde(serialize_with = "serialize_base64url", deserialize_with = "deserialize_base64url")]
	pub dp: Vec<u8>,
	/// The second factor's CRT exponent.
	#[serde(serialize_with = "serialize_base64url", deserialize_with = "deserialize_base64url")]
	pub dq: Vec<u8>,
	/// The first CRT coefficient.
	#[serde(serialize_with = "serialize_base64url", deserialize_with = "deserialize_base64url")]
	pub qi: Vec<u8>,
}

const RSA_PRIVATE_FIELDS: [&str; 6] = ["d", "p", "q", "dp", "dq", "qi"];

// Flattening Option<RsaPrivateKey> otherwise swallows missing-field errors and turns
// malformed private keys into public keys. Decide whether private material exists first.
fn deserialize_rsa_private<'de, D>(deserializer: D) -> Result<Option<RsaPrivateKey>, D::Error>
where
	D: Deserializer<'de>,
{
	// The leftover members, refusing a repeated private one as every other field does, so its
	// value never depends on which copy a parser keeps. Unread members may repeat.
	struct Fields;

	impl<'de> serde::de::Visitor<'de> for Fields {
		type Value = serde_json::Map<String, serde_json::Value>;

		fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
			f.write_str("a JWK object")
		}

		fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
			let mut fields = serde_json::Map::new();
			while let Some((key, value)) = map.next_entry::<String, serde_json::Value>()? {
				if RSA_PRIVATE_FIELDS.contains(&key.as_str()) && fields.contains_key(&key) {
					return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
				}
				fields.insert(key, value);
			}
			Ok(fields)
		}
	}

	let fields = deserializer.deserialize_map(Fields)?;
	if fields.contains_key("oth") {
		return Err(serde::de::Error::custom("multi-prime RSA (oth) is unsupported"));
	}
	if RSA_PRIVATE_FIELDS.iter().any(|field| fields.contains_key(*field)) {
		serde_json::from_value(serde_json::Value::Object(fields))
			.map(Some)
			.map_err(serde::de::Error::custom)
	} else {
		Ok(None)
	}
}

impl RsaPrivateKey {
	fn to_der(&self, public: &RsaPublicKey) -> crate::Result<Vec<u8>> {
		use pkcs1::UintRef;
		let encode = || -> Result<_, pkcs1::der::Error> {
			pkcs1::RsaPrivateKey {
				modulus: UintRef::new(&public.n)?,
				public_exponent: UintRef::new(&public.e)?,
				private_exponent: UintRef::new(&self.d)?,
				prime1: UintRef::new(&self.p)?,
				prime2: UintRef::new(&self.q)?,
				exponent1: UintRef::new(&self.dp)?,
				exponent2: UintRef::new(&self.dq)?,
				coefficient: UintRef::new(&self.qi)?,
				other_prime_infos: None,
			}
			.to_der()
		};
		encode().map_err(|e| crate::Error::Crypto(e.to_string()))
	}
}

/// JWK, almost to spec (<https://datatracker.ietf.org/doc/html/rfc7517>) but not quite the same
/// because it's annoying to implement.
///
/// This is the inspectable and serializable form of a key. It contains no cached crypto state.
/// Convert it with [`Jwk::into_signing`] or [`Jwk::into_verifying`] before using it.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Jwk {
	/// The algorithm used by the key.
	#[serde(rename = "alg")]
	pub algorithm: Algorithm,
	/// The permitted operations, defaulting to sign and verify when `key_ops` is absent.
	#[serde(rename = "key_ops", default = "sign_verify", serialize_with = "serialize_operations")]
	pub operations: HashSet<KeyOperation>,
	/// The key material.
	#[serde(flatten)]
	pub material: KeyMaterial,
	/// The key ID, useful for rotating keys.
	#[serde(
		default,
		skip_serializing_if = "Option::is_none",
		deserialize_with = "crate::wire::present"
	)]
	pub kid: Option<crate::KeyId>,
	/// Optional authorization limits for tokens signed by this key.
	#[serde(
		default,
		skip_serializing_if = "Option::is_none",
		deserialize_with = "crate::wire::present"
	)]
	pub scope: Option<crate::Scope>,
}

fn sign_verify() -> HashSet<KeyOperation> {
	[KeyOperation::Sign, KeyOperation::Verify].into()
}

fn serialize_operations<S: Serializer>(operations: &HashSet<KeyOperation>, serializer: S) -> Result<S::Ok, S::Error> {
	if operations.is_empty() {
		return Err(serde::ser::Error::custom(
			"a key with no key_ops permits nothing and would not load",
		));
	}
	operations.serialize(serializer)
}

const MIN_OCT_SECRET_BYTES: usize = 32;

impl Jwk {
	/// Construct a JWK with both signing and verification permitted.
	pub fn new(algorithm: Algorithm, material: KeyMaterial) -> Self {
		Self {
			algorithm,
			operations: sign_verify(),
			material,
			kid: None,
			scope: None,
		}
	}

	/// Parse a JWK from JSON or base64url-encoded JSON.
	pub fn parse(text: &str) -> crate::Result<Self> {
		let text = text.trim();
		if text.starts_with('{') {
			Ok(serde_json::from_str(text)?)
		} else {
			let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(text)?;
			Ok(serde_json::from_slice(&bytes)?)
		}
	}

	/// Load a JWK from a file, auto-detecting JSON or base64url encoding.
	pub fn from_file<P: AsRef<StdPath>>(path: P) -> crate::Result<Self> {
		Self::parse(&std::fs::read_to_string(path)?)
	}

	/// Encode this JWK as base64url-encoded JSON.
	pub fn to_base64(&self) -> crate::Result<String> {
		let json = serde_json::to_string(self)?;
		Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json.as_bytes()))
	}

	/// Write this JWK as base64url-encoded JSON.
	pub fn to_file<P: AsRef<StdPath>>(&self, path: P) -> crate::Result<()> {
		let encoded = self.to_base64()?;
		crate::fs::write(path.as_ref(), &encoded, self.is_private())?;
		Ok(())
	}

	/// Remove private material and signing permission from an asymmetric JWK.
	pub fn public(&self) -> crate::Result<Self> {
		self.clone().validate()?;
		if !self.operations.contains(&KeyOperation::Verify) {
			return Err(KeyError::VerifyUnsupported.into());
		}
		let material = match &self.material {
			KeyMaterial::RSA { public, .. } => KeyMaterial::RSA {
				public: public.clone(),
				private: None,
			},
			KeyMaterial::EC { curve, x, y, .. } => KeyMaterial::EC {
				curve: curve.clone(),
				x: x.clone(),
				y: y.clone(),
				d: None,
			},
			KeyMaterial::OKP { curve, x, .. } => KeyMaterial::OKP {
				curve: curve.clone(),
				x: x.clone(),
				d: None,
			},
			KeyMaterial::OCT { .. } => return Err(KeyError::NoPublicKey.into()),
		};
		Ok(Self {
			algorithm: self.algorithm,
			operations: [KeyOperation::Verify].into(),
			material,
			kid: self.kid.clone(),
			scope: self.scope.clone(),
		})
	}

	/// Whether this JWK contains private or symmetric material.
	pub(crate) fn is_private(&self) -> bool {
		match &self.material {
			KeyMaterial::OCT { .. } => true,
			KeyMaterial::EC { d, .. } | KeyMaterial::OKP { d, .. } => d.is_some(),
			KeyMaterial::RSA { private, .. } => private.is_some(),
		}
	}

	/// Validate and import this JWK as a signing key.
	pub fn into_signing(self) -> crate::Result<SigningKey> {
		let jwk = self.validate()?;
		if !jwk.operations.contains(&KeyOperation::Sign) {
			return Err(KeyError::SignUnsupported.into());
		}
		if !jwk.is_private() {
			return Err(KeyError::MissingPrivateKey.into());
		}
		SigningKey::from_jwk(jwk)
	}

	/// Validate and import this JWK as a verification key.
	pub fn into_verifying(self) -> crate::Result<VerifyingKey> {
		let jwk = self.validate()?;
		if !jwk.operations.contains(&KeyOperation::Verify) {
			return Err(KeyError::VerifyUnsupported.into());
		}
		// A verifier never retains asymmetric private fields. HMAC has no public half,
		// so its secret is necessarily retained for verification.
		let jwk = if matches!(jwk.material, KeyMaterial::OCT { .. }) {
			jwk
		} else {
			jwk.public()?
		};
		VerifyingKey::from_jwk(jwk)
	}

	fn validate(self) -> crate::Result<Self> {
		crate::crypto::init();
		if self.operations.is_empty() {
			return Err(KeyError::VerifyUnsupported.into());
		}
		if let Some(scope) = &self.scope {
			scope.validate()?;
		}
		self.validate_material()?;
		Ok(self)
	}

	fn validate_material(&self) -> crate::Result<()> {
		use Algorithm::*;
		match &self.material {
			KeyMaterial::OCT { secret } => {
				if !matches!(self.algorithm, HS256 | HS384 | HS512) {
					return Err(KeyError::InvalidAlgorithm.into());
				}
				if secret.len() < MIN_OCT_SECRET_BYTES {
					return Err(KeyError::SecretTooShort(MIN_OCT_SECRET_BYTES).into());
				}
			}
			KeyMaterial::RSA { .. } => {
				if !matches!(self.algorithm, RS256 | RS384 | RS512 | PS256 | PS384 | PS512) {
					return Err(KeyError::InvalidAlgorithm.into());
				}
			}
			KeyMaterial::EC { curve, x, y, .. } => {
				let (name, alg, len) = match curve {
					EllipticCurve::P256 => ("P-256", ES256, 32),
					EllipticCurve::P384 => ("P-384", ES384, 48),
					_ => return Err(KeyError::InvalidCurve("EC").into()),
				};
				if self.algorithm != alg {
					return Err(KeyError::InvalidAlgorithmForCurve(name).into());
				}
				if x.len() != len || y.len() != len {
					return Err(KeyError::InvalidCoordinateLength(name).into());
				}
			}
			KeyMaterial::OKP { curve, .. } => {
				if *curve != EllipticCurve::Ed25519 {
					return Err(KeyError::InvalidCurve("OKP").into());
				}
				if self.algorithm != EdDSA {
					return Err(KeyError::InvalidAlgorithmForCurve("Ed25519").into());
				}
			}
		}
		Ok(())
	}
}

impl FromStr for Jwk {
	type Err = crate::Error;
	fn from_str(text: &str) -> crate::Result<Self> {
		Self::parse(text)
	}
}

/// A validated immutable key that can sign tokens.
#[derive(Clone)]
pub struct SigningKey {
	jwk: Jwk,
	encode: EncodingKey,
}

/// A validated immutable key that can verify tokens.
#[derive(Clone)]
pub struct VerifyingKey {
	jwk: Jwk,
	decode: DecodingKey,
}

macro_rules! deref_jwk {
	($ty:ident) => {
		impl std::ops::Deref for $ty {
			type Target = Jwk;
			fn deref(&self) -> &Self::Target {
				&self.jwk
			}
		}
	};
}
deref_jwk!(SigningKey);
deref_jwk!(VerifyingKey);

impl fmt::Debug for SigningKey {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("SigningKey")
			.field("algorithm", &self.algorithm)
			.field("operations", &self.operations)
			.field("kid", &self.kid)
			.field("scope", &self.scope)
			.finish()
	}
}
impl fmt::Debug for VerifyingKey {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("VerifyingKey")
			.field("algorithm", &self.algorithm)
			.field("operations", &self.operations)
			.field("kid", &self.kid)
			.field("scope", &self.scope)
			.finish()
	}
}

impl TryFrom<Jwk> for SigningKey {
	type Error = crate::Error;
	fn try_from(jwk: Jwk) -> crate::Result<Self> {
		jwk.into_signing()
	}
}
impl TryFrom<Jwk> for VerifyingKey {
	type Error = crate::Error;
	fn try_from(jwk: Jwk) -> crate::Result<Self> {
		jwk.into_verifying()
	}
}

impl FromStr for SigningKey {
	type Err = crate::Error;
	fn from_str(text: &str) -> crate::Result<Self> {
		Jwk::parse(text)?.into_signing()
	}
}
impl FromStr for VerifyingKey {
	type Err = crate::Error;
	fn from_str(text: &str) -> crate::Result<Self> {
		Jwk::parse(text)?.into_verifying()
	}
}

impl SigningKey {
	fn from_jwk(jwk: Jwk) -> crate::Result<Self> {
		let encode = encoding_key(&jwk)?;
		let provider = jsonwebtoken::crypto::CryptoProvider::try_get_default()
			.ok_or_else(|| crate::Error::Crypto("no jsonwebtoken crypto provider installed".into()))?;
		(provider.signer_factory)(&jwk.algorithm.jwt(), &encode).map_err(crate::Error::crypto)?;
		Ok(Self { jwk, encode })
	}

	/// Generate a signing key for `algorithm`.
	pub fn generate(algorithm: Algorithm, id: Option<crate::KeyId>) -> crate::Result<Self> {
		generate(algorithm, id)
	}

	/// Return the serializable JWK DTO.
	pub fn to_jwk(&self) -> Jwk {
		self.jwk.clone()
	}

	/// The key identifier, when configured.
	pub fn kid(&self) -> Option<&crate::KeyId> {
		self.kid.as_ref()
	}
	/// The authorization scope, when configured.
	pub fn scope(&self) -> Option<&crate::Scope> {
		self.scope.as_ref()
	}
	/// Load a signing key from a file.
	pub fn from_file<P: AsRef<StdPath>>(path: P) -> crate::Result<Self> {
		Jwk::from_file(path)?.into_signing()
	}
	/// Encode this signing key as base64url JSON.
	pub fn to_base64(&self) -> crate::Result<String> {
		self.jwk.to_base64()
	}
	/// Write this signing key as base64url JSON.
	pub fn to_file<P: AsRef<StdPath>>(&self, path: P) -> crate::Result<()> {
		self.jwk.to_file(path)
	}

	/// Derive the corresponding verification key. HMAC keys retain their secret because they have no public half.
	pub fn verifying(&self) -> crate::Result<VerifyingKey> {
		if !self.operations.contains(&KeyOperation::Verify) {
			return Err(KeyError::VerifyUnsupported.into());
		}
		let jwk = match self.jwk.public() {
			Ok(public) => public,
			Err(crate::Error::Key(KeyError::NoPublicKey)) => {
				let mut jwk = self.to_jwk();
				jwk.operations = [KeyOperation::Verify].into();
				jwk
			}
			Err(err) => return Err(err),
		};
		jwk.into_verifying()
	}

	/// Sign claims with this key.
	pub fn sign(&self, payload: &Claims) -> crate::Result<String> {
		if !self.operations.contains(&KeyOperation::Sign) {
			return Err(KeyError::SignUnsupported.into());
		}
		crate::path::signable(&payload.root)?;
		payload.validate()?;
		self.validate_scope(payload)?;
		let mut header = Header::new(self.algorithm.jwt());
		header.kid = self.kid.as_ref().map(|k| k.to_string());
		let token = jsonwebtoken::encode(&header, payload, &self.encode)?;
		bound_token(&token)?;
		Ok(token)
	}

	#[cfg(test)]
	pub(crate) fn to_encoding_key(&self) -> crate::Result<&EncodingKey> {
		Ok(&self.encode)
	}

	/// Derive a key with a scope no wider than its current one.
	pub fn with_scope(mut self, scope: crate::Scope) -> crate::Result<Self> {
		crate::path::signable(&scope.root)?;
		scope.validate()?;
		if let Some(parent) = self.scope()
			&& !parent.covers(
				&scope.root,
				&scope.publish,
				&scope.subscribe,
				&scope.push,
				&scope.listen,
			) {
			return Err(crate::Error::ScopeExceeded);
		}
		self.jwk.scope = Some(scope);
		Ok(self)
	}

	/// Derive a key restricted to the given operations.
	pub fn with_operations(mut self, operations: impl IntoIterator<Item = KeyOperation>) -> Self {
		self.jwk.operations = operations.into_iter().collect();
		self
	}

	fn validate_scope(&self, claims: &Claims) -> crate::Result<()> {
		if let Some(scope) = &self.scope {
			scope.validate()?;
			if !scope.allows(claims) {
				return Err(crate::Error::ScopeExceeded);
			}
		}
		Ok(())
	}
}

impl From<&SigningKey> for Jwk {
	fn from(key: &SigningKey) -> Self {
		key.to_jwk()
	}
}

impl Serialize for SigningKey {
	fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		self.jwk.serialize(serializer)
	}
}
impl<'de> Deserialize<'de> for SigningKey {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		Jwk::deserialize(deserializer)?
			.into_signing()
			.map_err(serde::de::Error::custom)
	}
}
impl Serialize for VerifyingKey {
	fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		self.jwk.serialize(serializer)
	}
}
impl<'de> Deserialize<'de> for VerifyingKey {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		Jwk::deserialize(deserializer)?
			.into_verifying()
			.map_err(serde::de::Error::custom)
	}
}

impl VerifyingKey {
	fn from_jwk(jwk: Jwk) -> crate::Result<Self> {
		let decode = decoding_key(&jwk)?;
		let provider = jsonwebtoken::crypto::CryptoProvider::try_get_default()
			.ok_or_else(|| crate::Error::Crypto("no jsonwebtoken crypto provider installed".into()))?;
		(provider.verifier_factory)(&jwk.algorithm.jwt(), &decode).map_err(crate::Error::crypto)?;
		Ok(Self { jwk, decode })
	}

	/// Return the serializable JWK DTO.
	pub fn to_jwk(&self) -> Jwk {
		self.jwk.clone()
	}

	/// The key identifier, when configured.
	pub fn kid(&self) -> Option<&crate::KeyId> {
		self.kid.as_ref()
	}
	/// The authorization scope, when configured.
	pub fn scope(&self) -> Option<&crate::Scope> {
		self.scope.as_ref()
	}
	/// Load a verification key from a file.
	pub fn from_file<P: AsRef<StdPath>>(path: P) -> crate::Result<Self> {
		Jwk::from_file(path)?.into_verifying()
	}
	/// Encode this verification key as base64url JSON.
	pub fn to_base64(&self) -> crate::Result<String> {
		self.jwk.to_base64()
	}
	/// Write this verification key as base64url JSON.
	pub fn to_file<P: AsRef<StdPath>>(&self, path: P) -> crate::Result<()> {
		self.jwk.to_file(path)
	}

	/// Verify a token's signature, claims, expiry, not-before, and key scope.
	pub fn verify(&self, token: &str) -> crate::Result<Claims> {
		let claims = self.verify_claims(token)?;
		validate_times(&claims, kio::clock::wall())?;
		Ok(claims)
	}

	pub(crate) fn verify_claims(&self, token: &str) -> crate::Result<Claims> {
		self.check_kid(token)?;
		let mut validation = jsonwebtoken::Validation::new(self.algorithm.jwt());
		validation.required_spec_claims = Default::default();
		validation.validate_exp = false;
		validation.validate_nbf = false;
		validation.validate_aud = false;
		let claims: Claims = jsonwebtoken::decode(token, &self.decode, &validation)?.claims;
		claims.validate()?;
		self.validate_scope(&claims)?;
		Ok(claims)
	}

	fn check_kid(&self, token: &str) -> crate::Result<()> {
		if !self.operations.contains(&KeyOperation::Verify) {
			return Err(KeyError::VerifyUnsupported.into());
		}
		let header = header(token)?;
		match (self.kid.as_ref(), header.kid.as_deref()) {
			(Some(expected), Some(actual)) if expected.encode() == actual => Ok(()),
			(Some(_), None) => Err(KeyError::MissingKid.into()),
			(_, Some(actual)) => Err(KeyError::KeyNotFound(actual.to_string()).into()),
			(None, None) => Ok(()),
		}
	}

	fn validate_scope(&self, claims: &Claims) -> crate::Result<()> {
		if let Some(scope) = &self.scope {
			scope.validate()?;
			if !scope.allows(claims) {
				return Err(crate::Error::ScopeExceeded);
			}
		}
		Ok(())
	}
}
impl From<&VerifyingKey> for Jwk {
	fn from(key: &VerifyingKey) -> Self {
		key.to_jwk()
	}
}

fn decoding_key(jwk: &Jwk) -> crate::Result<DecodingKey> {
	match &jwk.material {
		KeyMaterial::OCT { secret } => Ok(DecodingKey::from_secret(secret)?),
		KeyMaterial::EC { x, y, .. } => Ok(DecodingKey::from_ec_components(
			&base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(x),
			&base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(y),
		)?),
		KeyMaterial::OKP { x, .. } => Ok(DecodingKey::from_ed_components(
			&base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(x),
		)?),
		KeyMaterial::RSA { public, .. } => Ok(DecodingKey::from_rsa_raw_components(&public.n, &public.e)),
	}
}

fn encoding_key(jwk: &Jwk) -> crate::Result<EncodingKey> {
	match &jwk.material {
		KeyMaterial::OCT { secret } => Ok(EncodingKey::from_secret(secret)?),
		KeyMaterial::EC { curve, x, y, d } => {
			let d = d.as_ref().ok_or(KeyError::MissingPrivateKey)?;
			let algorithm = match curve {
				EllipticCurve::P256 => &ecdsa::sign::P256_SHA256_FIXED,
				EllipticCurve::P384 => &ecdsa::sign::P384_SHA384_FIXED,
				_ => return Err(KeyError::InvalidCurve("EC").into()),
			};
			let point = [&[0x04][..], x.as_slice(), y.as_slice()].concat();
			let pair =
				ecdsa::KeyPair::from_scalar_and_public_key(algorithm, d, &point).map_err(crate::Error::crypto)?;
			Ok(EncodingKey::from_ec_der(pair.to_pkcs8().as_ref()))
		}
		KeyMaterial::OKP { d, x, .. } => {
			let d = d.as_ref().ok_or(KeyError::MissingPrivateKey)?;
			let pair = ed25519::KeyPair::from_seed_and_public_key(d, x).map_err(crate::Error::crypto)?;
			Ok(EncodingKey::from_ed_der(pair.to_pkcs8().as_ref()))
		}
		KeyMaterial::RSA { public, private } => {
			let private = private.as_ref().ok_or(KeyError::MissingPrivateKey)?;
			Ok(EncodingKey::from_rsa_der(&private.to_der(public)?))
		}
	}
}

/// Refuse claims expired at `now` (`exp <= now`) or not yet valid (`nbf > now`), as `jose` does.
pub(crate) fn validate_times(claims: &Claims, now: kio::clock::Wall) -> crate::Result<()> {
	if claims.expires.is_some_and(|exp| exp <= now) {
		return Err(crate::Error::TokenExpired);
	}
	if claims.not_before.is_some_and(|nbf| nbf > now) {
		return Err(crate::Error::TokenNotYetValid);
	}
	Ok(())
}

/// Serialize bytes as base64url without padding
fn serialize_base64url<S>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error>
where
	S: Serializer,
{
	let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
	serializer.serialize_str(&encoded)
}

fn serialize_base64url_optional<S>(bytes: &Option<Vec<u8>>, serializer: S) -> Result<S::Ok, S::Error>
where
	S: Serializer,
{
	match bytes {
		Some(b) => serialize_base64url(b, serializer),
		None => serializer.serialize_none(),
	}
}

/// Deserialize base64url string to bytes, supporting both padded and unpadded formats for backwards compatibility
fn deserialize_base64url<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
where
	D: Deserializer<'de>,
{
	decode_base64url(&String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
}

fn deserialize_base64url_optional<'de, D>(deserializer: D) -> Result<Option<Vec<u8>>, D::Error>
where
	D: Deserializer<'de>,
{
	// A present field: `null` is refused, as `@moq/auth` does, rather than read as absent.
	let s = String::deserialize(deserializer)?;
	decode_base64url(&s).map(Some).map_err(serde::de::Error::custom)
}

/// A key field: unpadded base64url, or padded for backwards compatibility. Empty is refused,
/// as `@moq/auth` does, since no key material is empty.
fn decode_base64url(s: &str) -> Result<Vec<u8>, String> {
	if s.is_empty() {
		return Err("empty key field".to_string());
	}
	base64::engine::general_purpose::URL_SAFE_NO_PAD
		.decode(s)
		.or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(s))
		.map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests;
