use crate::error::KeyError;
use crate::generate::generate;
use crate::{Algorithm, Claims};
use base64::Engine;
use jsonwebtoken::{DecodingKey, EncodingKey, Header};
use pkcs1::der::Encode;
use rind::{ecdsa, ed25519};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::str::FromStr;
use std::sync::OnceLock;
use std::{collections::HashSet, fmt, path::Path as StdPath};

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
/// This is the serialized form of a key, with plain fields you can build and edit. It is not
/// usable on its own: call [`import`](Self::import) to validate it and get a usable [`Key`], and
/// [`Key::export`] to go back the other way. What that key may do is whatever `key_ops` allows,
/// so a verify-only JWK imports fine and simply cannot sign. `kty` is required; a missing value
/// is refused rather than defaulted to `oct`.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Jwk {
	/// The algorithm used by the key.
	#[serde(rename = "alg")]
	pub algorithm: Algorithm,

	/// The permitted operations, defaulting to sign and verify when `key_ops` is absent
	/// (optional per RFC 7517 section 4.3). [`import`](Self::import) refuses an empty set, and
	/// serializing one fails, so no file is written that would not load.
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

/// Matches the minimum `@moq/auth` enforces, so a key that loads in one loads in the other.
const MIN_OCT_SECRET_BYTES: usize = 32;

impl Jwk {
	/// A key that can both sign and verify, with no key ID or scope.
	///
	/// Set the remaining fields on the returned value. The struct is `#[non_exhaustive]`, so
	/// building it this way keeps working as JWK parameters are added.
	pub fn new(algorithm: Algorithm, material: KeyMaterial) -> Self {
		Self {
			algorithm,
			operations: sign_verify(),
			material,
			kid: None,
			scope: None,
		}
	}

	/// Validate the parameters and import this as a usable [`Key`].
	///
	/// The inverse of [`Key::export`]. Named rather than only a `TryFrom` impl so the conversion
	/// is discoverable from here, and `import`/`export` rather than `validate` because the
	/// `validate` methods elsewhere in this crate check without converting.
	pub fn import(self) -> crate::Result<Key> {
		crate::crypto::init();

		// An explicit `key_ops: []` permits nothing, so it is refused as `@moq/auth` refuses it.
		if self.operations.is_empty() {
			return Err(KeyError::VerifyUnsupported.into());
		}

		if let Some(scope) = &self.scope {
			scope.validate()?;
		}

		self.validate_material()?;

		Ok(Key {
			jwk: self,
			decode: Default::default(),
			encode: Default::default(),
		})
	}
}

impl Jwk {
	/// Refuse a key whose algorithm, curve, or material can never sign or verify, so a bad key fails
	/// at parse rather than at first use.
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

/// A validated key, ready to sign and verify tokens.
///
/// The fields are fixed at construction: derived crypto material is cached on first use, so a key
/// that could be mutated would sign with stale material. Build one from a [`Jwk`], from
/// [`Key::generate`], or by parsing a string with [`str::parse`], then use the builders to derive a new
/// key rather than editing an existing one.
#[derive(Clone)]
pub struct Key {
	jwk: Jwk,

	// Cached for performance reasons, unfortunately.
	decode: OnceLock<DecodingKey>,
	encode: OnceLock<EncodingKey>,
}

/// Read-only access to the underlying [`Jwk`] fields (`key.algorithm`, `key.kid`, ...).
///
/// Deliberately no `DerefMut`: handing out `&mut Jwk` would let a caller change the algorithm or
/// key material behind the cached crypto material, which is the bug this split exists to prevent.
impl std::ops::Deref for Key {
	type Target = Jwk;

	fn deref(&self) -> &Self::Target {
		&self.jwk
	}
}

impl TryFrom<Jwk> for Key {
	type Error = crate::Error;

	fn try_from(jwk: Jwk) -> crate::Result<Self> {
		jwk.import()
	}
}

impl From<&Key> for Jwk {
	fn from(key: &Key) -> Self {
		key.export()
	}
}

impl<'de> Deserialize<'de> for Key {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: Deserializer<'de>,
	{
		let jwk = Jwk::deserialize(deserializer)?;
		Key::try_from(jwk).map_err(serde::de::Error::custom)
	}
}

impl Serialize for Key {
	fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
	where
		S: Serializer,
	{
		Serialize::serialize(&Jwk::from(self), serializer)
	}
}

impl fmt::Debug for Key {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Key")
			.field("algorithm", &self.algorithm)
			.field("operations", &self.operations)
			.field("kid", &self.kid)
			.field("scope", &self.scope)
			.finish()
	}
}

impl FromStr for Key {
	type Err = crate::Error;

	/// Parse a key from a string, auto-detecting JSON or base64url encoding.
	fn from_str(s: &str) -> crate::Result<Self> {
		let s = s.trim();
		if s.starts_with('{') {
			Ok(serde_json::from_str(s)?)
		} else {
			let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s)?;
			let json = String::from_utf8(decoded)?;
			Ok(serde_json::from_str(&json)?)
		}
	}
}

impl Key {
	/// The serializable [`Jwk`] behind this key, cloned so editing it can't reach the original.
	///
	/// The inverse of [`Jwk::import`]. Use it to derive a variant: export, edit, import again.
	/// Reading a single field needs no clone, since a [`Key`] derefs to its [`Jwk`].
	pub fn export(&self) -> Jwk {
		self.jwk.clone()
	}

	/// Load a key from a file, auto-detecting JSON or base64url encoding.
	pub fn from_file<P: AsRef<StdPath>>(path: P) -> crate::Result<Self> {
		std::fs::read_to_string(&path)?.parse()
	}

	/// Encode the key as base64url-encoded JSON, the form [`to_file`](Self::to_file) writes.
	pub fn to_base64(&self) -> crate::Result<String> {
		let json = serde_json::to_string(self)?;
		Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json.as_bytes()))
	}

	/// Write the key to a file as base64url-encoded JSON.
	///
	/// A key carrying private material is written owner-only (mode `0600` on Unix), including when
	/// it overwrites a file that was more permissive.
	pub fn to_file<P: AsRef<StdPath>>(&self, path: P) -> crate::Result<()> {
		let encoded = self.to_base64()?;
		crate::fs::write(path.as_ref(), &encoded, self.is_private())?;
		Ok(())
	}

	/// Derive a verify-only copy of this key, dropping the private material.
	///
	/// Fails for symmetric (`oct`) keys, which have no public half, and for a key that cannot
	/// verify in the first place.
	pub fn public(&self) -> crate::Result<Self> {
		if !self.operations.contains(&KeyOperation::Verify) {
			return Err(KeyError::VerifyUnsupported.into());
		}

		let material = match self.material {
			KeyMaterial::RSA { ref public, .. } => KeyMaterial::RSA {
				public: public.clone(),
				private: None,
			},
			KeyMaterial::EC {
				ref x,
				ref y,
				ref curve,
				..
			} => KeyMaterial::EC {
				x: x.clone(),
				y: y.clone(),
				curve: curve.clone(),
				d: None,
			},
			KeyMaterial::OCT { .. } => return Err(KeyError::NoPublicKey.into()),
			KeyMaterial::OKP { ref x, ref curve, .. } => KeyMaterial::OKP {
				x: x.clone(),
				curve: curve.clone(),
				d: None,
			},
		};

		Ok(Self {
			jwk: Jwk {
				algorithm: self.algorithm,
				operations: [KeyOperation::Verify].into(),
				material,
				kid: self.kid.clone(),
				scope: self.scope.clone(),
			},
			decode: Default::default(),
			encode: Default::default(),
		})
	}

	/// Whether the key carries private material: the half signing needs, and the half that must
	/// not leak to another user on disk.
	///
	/// `key_ops` says what a key is *permitted* to do, which a public JWK can still advertise, so
	/// this asks about the material rather than the declared operations.
	pub(crate) fn is_private(&self) -> bool {
		match &self.material {
			KeyMaterial::OCT { .. } => true,
			KeyMaterial::EC { d, .. } | KeyMaterial::OKP { d, .. } => d.is_some(),
			KeyMaterial::RSA { private, .. } => private.is_some(),
		}
	}

	fn to_decoding_key(&self) -> crate::Result<&DecodingKey> {
		if let Some(key) = self.decode.get() {
			return Ok(key);
		}

		// `Jwk::import` already matched the algorithm, curve, and coordinates to the material.
		let decoding_key = match self.material {
			KeyMaterial::OCT { ref secret } => DecodingKey::from_secret(secret)?,
			KeyMaterial::EC { ref x, ref y, .. } => DecodingKey::from_ec_components(
				base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(x).as_ref(),
				base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(y).as_ref(),
			)?,
			KeyMaterial::OKP { ref x, .. } => {
				DecodingKey::from_ed_components(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(x).as_ref())?
			}
			KeyMaterial::RSA { ref public, .. } => {
				DecodingKey::from_rsa_raw_components(public.n.as_ref(), public.e.as_ref())
			}
		};

		Ok(self.decode.get_or_init(|| decoding_key))
	}

	pub(crate) fn to_encoding_key(&self) -> crate::Result<&EncodingKey> {
		if let Some(key) = self.encode.get() {
			return Ok(key);
		}

		let encoding_key = match self.material {
			KeyMaterial::OCT { ref secret } => EncodingKey::from_secret(secret)?,
			KeyMaterial::EC {
				ref curve,
				ref x,
				ref y,
				ref d,
			} => {
				let d = d.as_ref().ok_or(KeyError::MissingPrivateKey)?;
				let algorithm = match curve {
					EllipticCurve::P256 => &ecdsa::sign::P256_SHA256_FIXED,
					EllipticCurve::P384 => &ecdsa::sign::P384_SHA384_FIXED,
					_ => return Err(KeyError::InvalidCurve("EC").into()),
				};

				// rind refuses a `d` whose public key is not this `x` and `y`.
				let point = [&[0x04][..], x.as_slice(), y.as_slice()].concat();
				let pair =
					ecdsa::KeyPair::from_scalar_and_public_key(algorithm, d, &point).map_err(crate::Error::crypto)?;
				EncodingKey::from_ec_der(pair.to_pkcs8().as_ref())
			}
			KeyMaterial::OKP { ref d, ref x, .. } => {
				let d = d.as_ref().ok_or(KeyError::MissingPrivateKey)?;

				let pair = ed25519::KeyPair::from_seed_and_public_key(d, x).map_err(crate::Error::crypto)?;
				EncodingKey::from_ed_der(pair.to_pkcs8().as_ref())
			}
			KeyMaterial::RSA {
				ref public,
				ref private,
			} => {
				let private = private.as_ref().ok_or(KeyError::MissingPrivateKey)?;
				EncodingKey::from_rsa_der(&private.to_der(public)?)
			}
		};

		Ok(self.encode.get_or_init(|| encoding_key))
	}

	/// Verify a token's signature and this crate's strict claims, expiry, not-before, and key scope.
	///
	/// Scoping the claims to a connection path is a separate step; see
	/// [`Claims::authorize`].
	pub fn verify(&self, token: &str) -> crate::Result<Claims> {
		let claims = self.verify_claims(token)?;
		validate_times(&claims, kio::clock::wall())?;
		Ok(claims)
	}

	/// Verify the signature, claims, and key scope but not the times, so an expired
	/// token's root is still known to be genuine.
	pub(crate) fn verify_claims(&self, token: &str) -> crate::Result<Claims> {
		self.check_kid(token)?;

		let mut validation = jsonwebtoken::Validation::new(self.algorithm.jwt());
		validation.required_spec_claims = Default::default();
		validation.validate_exp = false;
		validation.validate_nbf = false;
		validation.validate_aud = false;
		let claims: Claims = jsonwebtoken::decode(token, self.to_decoding_key()?, &validation)?.claims;
		claims.validate()?;
		self.validate_scope(&claims)?;
		Ok(claims)
	}

	/// Refuse a key that cannot verify, or a token whose `kid` header names another key.
	fn check_kid(&self, token: &str) -> crate::Result<()> {
		if !self.operations.contains(&KeyOperation::Verify) {
			return Err(KeyError::VerifyUnsupported.into());
		}
		let header = jsonwebtoken::decode_header(token)?;
		match (self.kid.as_ref(), header.kid.as_deref()) {
			(Some(expected), Some(actual)) if expected.encode() == actual => Ok(()),
			(Some(_), None) => Err(KeyError::MissingKid.into()),
			(_, Some(actual)) => Err(KeyError::KeyNotFound(actual.to_string()).into()),
			(None, None) => Ok(()),
		}
	}

	/// Sign the claims with this key, returning the encoded token.
	///
	/// Fails with [`Error::InvalidRoot`](crate::Error::InvalidRoot) on a root `moq_net::Path::new`
	/// refuses, so a token is never minted for a root no session can dial. Verifying never
	/// checks the root, so tokens minted before stay valid.
	pub fn sign(&self, payload: &Claims) -> crate::Result<String> {
		if !self.operations.contains(&KeyOperation::Sign) {
			return Err(KeyError::SignUnsupported.into());
		}

		crate::path::signable(&payload.root)?;
		payload.validate()?;
		self.validate_scope(payload)?;

		let encode = self.to_encoding_key()?;

		let mut header = Header::new(self.algorithm.jwt());
		header.kid = self.kid.as_ref().map(|k| k.to_string());
		let token = jsonwebtoken::encode(&header, &payload, encode)?;
		Ok(token)
	}

	/// Generate a key pair for the given algorithm, returning the private and public keys.
	pub fn generate(algorithm: Algorithm, id: Option<crate::KeyId>) -> crate::Result<Self> {
		generate(algorithm, id)
	}

	/// Derive a key with an authorization scope attached, capping what its tokens may grant.
	///
	/// The scope is validated here, and it is the only way to set one, so a key can never carry a
	/// scope that permits nothing, nor a root [`sign`](Self::sign) would refuse.
	pub fn with_scope(mut self, scope: crate::Scope) -> crate::Result<Self> {
		crate::path::signable(&scope.root)?;
		scope.validate()?;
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
mod tests {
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

	#[test]
	fn test_key_from_str_valid() {
		let key = create_test_key();
		let json = key.to_base64().unwrap();
		let loaded_key = Key::from_str(&json).unwrap();

		assert_eq!(loaded_key.algorithm, key.algorithm);
		assert_eq!(loaded_key.operations, key.operations);
		match (&loaded_key.material, &key.material) {
			(KeyMaterial::OCT { secret: loaded_secret }, KeyMaterial::OCT { secret }) => {
				assert_eq!(loaded_secret, secret);
			}
			_ => panic!("Expected OCT key"),
		}
		assert_eq!(loaded_key.kid, key.kid);
	}

	/// An oct JWK without `kty` is refused; JS already did, and so does this crate.
	#[test]
	fn test_key_oct_without_kty_is_refused() {
		let json = r#"{"alg":"HS256","key_ops":["sign","verify"],"k":"Fp8kipWUJeUFqeSqWym_tRC_tyI8z-QpqopIGrbrD68"}"#;
		assert!(Key::from_str(json).is_err());
	}

	#[kio::test]
	async fn test_key_without_key_ops_defaults_sign_verify() {
		let json = r#"{"kty":"oct","alg":"HS256","k":"Fp8kipWUJeUFqeSqWym_tRC_tyI8z-QpqopIGrbrD68","kid":"no-ops"}"#;
		let key = Key::from_str(json).unwrap();

		assert_eq!(key.operations, sign_verify());

		let claims = create_test_claims();
		let token = key.sign(&claims).unwrap();
		let verified = key.verify(&token).unwrap();
		assert_eq!(verified.root, claims.root);
	}

	#[test]
	fn test_key_without_key_ops_round_trip() {
		let json = r#"{"kty":"oct","alg":"HS256","k":"Fp8kipWUJeUFqeSqWym_tRC_tyI8z-QpqopIGrbrD68"}"#;
		let key = Key::from_str(json).unwrap();

		let serialized = serde_json::to_string(&key).unwrap();
		let parsed: serde_json::Value = serde_json::from_str(&serialized).unwrap();
		let ops = parsed["key_ops"].as_array().unwrap();
		assert_eq!(ops.len(), 2);

		let reloaded = Key::from_str(&serialized).unwrap();
		assert_eq!(reloaded.operations, sign_verify());
		assert_eq!(reloaded.algorithm, key.algorithm);
	}

	// Defaulting key_ops must not let a weak or truncated file parse into a working key.
	#[test]
	fn test_key_oct_secret_required_and_min_length() {
		// Missing k entirely, the truncated-file case.
		assert!(Key::from_str(r#"{"kty":"oct","alg":"HS256"}"#).is_err());
		assert!(Key::from_str(r#"{"kty":"oct","alg":"HS256","k":""}"#).is_err());

		// 16-byte secret, below the 32-byte minimum.
		assert!(Key::from_str(r#"{"kty":"oct","alg":"HS256","k":"AAAAAAAAAAAAAAAAAAAAAA"}"#).is_err());

		// A short secret is rejected however the Jwk was built, not just when deserialized.
		let short = Jwk::new(Algorithm::HS256, KeyMaterial::OCT { secret: vec![0; 16] });
		assert!(short.import().is_err());

		// Exactly 32 bytes.
		let key =
			Key::from_str(r#"{"kty":"oct","alg":"HS256","k":"Fp8kipWUJeUFqeSqWym_tRC_tyI8z-QpqopIGrbrD68"}"#).unwrap();
		let KeyMaterial::OCT { ref secret } = key.material else {
			panic!("Expected OCT key");
		};
		assert_eq!(secret.len(), 32);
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
	fn test_key_without_key_ops_to_public() {
		let json = r#"{"kty":"OKP","alg":"EdDSA","crv":"Ed25519","x":"UiU9fT_SdBBpkFtJPRCY0gX1jK_Dr9syYLFuEz4QUM4","d":"lm-L_PV3ksuQ-KrFBgFMDJqAZC3_Z6Z5UC4ZQY5OoDQ","kid":"defaulted"}"#;
		let key = Key::from_str(json).unwrap();
		assert_eq!(key.operations, sign_verify());

		let public = key.public().unwrap();
		assert_eq!(public.operations, [KeyOperation::Verify].into());
	}

	#[test]
	fn test_key_from_str_invalid_json() {
		let result = Key::from_str("invalid json");
		assert!(result.is_err());
	}

	#[test]
	fn test_key_to_base64() {
		let key = create_test_key();
		let encoded = key.to_base64().unwrap();

		// Should be base64url, not raw JSON
		assert!(!encoded.contains('{'));

		// Round-trip through from_str
		let loaded = Key::from_str(&encoded).unwrap();
		assert_eq!(loaded.algorithm, Algorithm::HS256);
		assert_eq!(loaded.kid, key.kid);
		assert!(loaded.operations.contains(&KeyOperation::Sign));
		assert!(loaded.operations.contains(&KeyOperation::Verify));
	}

	#[kio::test]
	async fn test_key_sign_success() {
		let key = create_test_key();
		let claims = create_test_claims();
		let token = key.sign(&claims).unwrap();

		assert!(!token.is_empty());
		assert_eq!(token.matches('.').count(), 2); // JWT format: header.payload.signature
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

	#[kio::test]
	async fn test_key_sign_no_permission() {
		let key = create_test_key().with_operations([KeyOperation::Verify]);
		let claims = create_test_claims();

		let result = key.sign(&claims);
		assert!(result.is_err());
		assert!(result.unwrap_err().to_string().contains("key does not support signing"));
	}

	#[test]
	fn test_key_sign_invalid_claims() {
		let key = create_test_key();
		let invalid_claims = Claims {
			root: "test-path".to_string(),
			publish: prefixes(&[]).into(),
			subscribe: prefixes(&[]).into(),
			expires: None,
			issued: None,
			not_before: None,
			id: None,
		};

		let result = key.sign(&invalid_claims);
		assert!(result.is_err());
		assert!(
			result
				.unwrap_err()
				.to_string()
				.contains("no publish or subscribe allowed; token is useless")
		);
	}

	#[kio::test]
	async fn test_key_verify_success() {
		let key = create_test_key();
		let claims = create_test_claims();
		let token = key.sign(&claims).unwrap();

		let verified_claims = key.verify(&token).unwrap();
		assert_eq!(verified_claims.root, claims.root);
		assert_eq!(verified_claims.publish, claims.publish);
		assert_eq!(verified_claims.subscribe, claims.subscribe);
	}

	#[test]
	fn test_key_verify_no_permission() {
		let key = create_test_key().with_operations([KeyOperation::Sign]);

		let result = key.verify("some.jwt.token");
		assert!(result.is_err());
		assert!(
			result
				.unwrap_err()
				.to_string()
				.contains("key does not support verification")
		);
	}

	#[test]
	fn test_key_verify_invalid_token() {
		let key = create_test_key();
		let result = key.verify("invalid-token");
		assert!(result.is_err());
	}

	#[kio::test]
	async fn test_key_verify_path_mismatch() {
		let key = create_test_key();
		let claims = create_test_claims();
		let token = key.sign(&claims).unwrap();

		// This test was expecting a path mismatch error, but now decode succeeds
		let result = key.verify(&token);
		assert!(result.is_ok());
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
	async fn test_key_verify_expired_token() {
		let key = create_test_key();
		let mut claims = create_test_claims();
		claims.expires = Some(kio::clock::wall() - Duration::from_secs(3600)); // 1 hour ago
		let token = key.sign(&claims).unwrap();

		let result = key.verify(&token);
		assert!(result.is_err());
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

	#[kio::test]
	async fn test_key_verify_token_without_exp() {
		let key = create_test_key();
		let claims = Claims {
			root: "test-path".to_string(),
			publish: prefixes(&[""]).into(),
			subscribe: prefixes(&[""]).into(),
			expires: None,
			issued: None,
			not_before: None,
			id: None,
		};
		let token = key.sign(&claims).unwrap();

		let verified_claims = key.verify(&token).unwrap();
		assert_eq!(verified_claims.root, claims.root);
		assert_eq!(verified_claims.publish, claims.publish);
		assert_eq!(verified_claims.subscribe, claims.subscribe);
		assert_eq!(verified_claims.expires, None);
	}

	#[kio::test]
	async fn test_key_round_trip() {
		let key = create_test_key();
		let original_claims = Claims {
			root: "test-path".to_string(),
			publish: prefixes(&["test-pub"]).into(),
			subscribe: prefixes(&["test-sub"]).into(),
			expires: Some(kio::clock::wall() + Duration::from_secs(3600)),
			issued: Some(kio::clock::wall()),
			not_before: None,
			id: None,
		};

		let token = key.sign(&original_claims).unwrap();
		let verified_claims = key.verify(&token).unwrap();

		assert_eq!(verified_claims.root, original_claims.root);
		assert_eq!(verified_claims.publish, original_claims.publish);
		assert_eq!(verified_claims.subscribe, original_claims.subscribe);
	}

	#[test]
	fn test_key_generate_hs256() {
		let key = Key::generate(Algorithm::HS256, Some(crate::KeyId::decode("test-id").unwrap()));
		assert!(key.is_ok());
		let key = key.unwrap();

		assert_eq!(key.algorithm, Algorithm::HS256);
		assert_eq!(key.kid, Some(crate::KeyId::decode("test-id").unwrap()));
		assert_eq!(key.operations, [KeyOperation::Sign, KeyOperation::Verify].into());

		match &key.material {
			KeyMaterial::OCT { secret } => assert_eq!(secret.len(), 32),
			_ => panic!("Expected OCT key"),
		}
	}

	#[test]
	fn test_key_generate_hs384() {
		let key = Key::generate(Algorithm::HS384, Some(crate::KeyId::decode("test-id").unwrap()));
		assert!(key.is_ok());
		let key = key.unwrap();

		assert_eq!(key.algorithm, Algorithm::HS384);

		match &key.material {
			KeyMaterial::OCT { secret } => assert_eq!(secret.len(), 48),
			_ => panic!("Expected OCT key"),
		}
	}

	#[test]
	fn test_key_generate_hs512() {
		let key = Key::generate(Algorithm::HS512, Some(crate::KeyId::decode("test-id").unwrap()));
		assert!(key.is_ok());
		let key = key.unwrap();

		assert_eq!(key.algorithm, Algorithm::HS512);

		match &key.material {
			KeyMaterial::OCT { secret } => assert_eq!(secret.len(), 64),
			_ => panic!("Expected OCT key"),
		}
	}

	#[test]
	fn test_key_generate_rs512() {
		let key = Key::generate(Algorithm::RS512, Some(crate::KeyId::decode("test-id").unwrap()));
		assert!(key.is_ok());
		let key = key.unwrap();

		assert_eq!(key.algorithm, Algorithm::RS512);
		assert!(matches!(key.material, KeyMaterial::RSA { .. }));
		match &key.material {
			KeyMaterial::RSA { public, private } => {
				assert!(private.is_some());
				assert_eq!(public.n.len(), 256);
				assert_eq!(public.e.len(), 3);
			}
			_ => panic!("Expected RSA key"),
		}
	}

	#[test]
	fn test_key_generate_without_id() {
		let key = Key::generate(Algorithm::HS256, None);
		assert!(key.is_ok());
		let key = key.unwrap();

		assert_eq!(key.algorithm, Algorithm::HS256);
		assert_eq!(key.kid, None);
		assert_eq!(key.operations, [KeyOperation::Sign, KeyOperation::Verify].into());
	}

	#[test]
	fn test_public_key_conversion_hmac() {
		let key = Key::generate(Algorithm::HS256, Some(crate::KeyId::decode("test-id").unwrap()))
			.expect("HMAC key generation failed");

		assert!(key.public().is_err());
	}

	#[test]
	fn test_public_key_conversion_rsa() {
		let key = Key::generate(Algorithm::RS256, Some(crate::KeyId::decode("test-id").unwrap()));
		assert!(key.is_ok());
		let key = key.unwrap();

		let public_key = key.public().unwrap();
		assert_eq!(key.kid, public_key.kid);
		assert_eq!(public_key.operations, [KeyOperation::Verify].into());
		assert!(public_key.encode.get().is_none());
		assert!(public_key.decode.get().is_none());
		assert!(matches!(public_key.material, KeyMaterial::RSA { .. }));

		if let KeyMaterial::RSA { public, private } = &public_key.material {
			assert!(private.is_none());

			if let KeyMaterial::RSA { public: src_public, .. } = &key.material {
				assert_eq!(public.e, src_public.e);
				assert_eq!(public.n, src_public.n);
			} else {
				unreachable!("Expected RSA key")
			}
		} else {
			unreachable!("Expected RSA key");
		}
	}

	#[test]
	fn test_public_key_conversion_es() {
		let key = Key::generate(Algorithm::ES256, Some(crate::KeyId::decode("test-id").unwrap()));
		assert!(key.is_ok());
		let key = key.unwrap();

		let public_key = key.public().unwrap();
		assert_eq!(key.kid, public_key.kid);
		assert_eq!(public_key.operations, [KeyOperation::Verify].into());
		assert!(public_key.encode.get().is_none());
		assert!(public_key.decode.get().is_none());
		assert!(matches!(public_key.material, KeyMaterial::EC { .. }));

		if let KeyMaterial::EC { x, y, d, curve } = &public_key.material {
			assert!(d.is_none());

			if let KeyMaterial::EC {
				x: src_x,
				y: src_y,
				curve: src_curve,
				..
			} = &key.material
			{
				assert_eq!(x, src_x);
				assert_eq!(y, src_y);
				assert_eq!(curve, src_curve);
			} else {
				unreachable!("Expected EC key")
			}
		} else {
			unreachable!("Expected EC key");
		}
	}

	#[test]
	fn test_public_key_conversion_ed() {
		let key = Key::generate(Algorithm::EdDSA, Some(crate::KeyId::decode("test-id").unwrap()));
		assert!(key.is_ok());
		let key = key.unwrap();

		let public_key = key.public().unwrap();
		assert_eq!(key.kid, public_key.kid);
		assert_eq!(public_key.operations, [KeyOperation::Verify].into());
		assert!(public_key.encode.get().is_none());
		assert!(public_key.decode.get().is_none());
		assert!(matches!(public_key.material, KeyMaterial::OKP { .. }));

		if let KeyMaterial::OKP { x, d, curve } = &public_key.material {
			assert!(d.is_none());

			if let KeyMaterial::OKP {
				x: src_x,
				curve: src_curve,
				..
			} = &key.material
			{
				assert_eq!(x, src_x);
				assert_eq!(curve, src_curve);
			} else {
				unreachable!("Expected OKP key")
			}
		} else {
			unreachable!("Expected OKP key");
		}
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
	fn test_key_operations_serde() {
		let operations = [KeyOperation::Sign, KeyOperation::Verify];
		let json = serde_json::to_string(&operations).unwrap();
		assert!(json.contains("\"sign\""));
		assert!(json.contains("\"verify\""));

		let deserialized: Vec<KeyOperation> = serde_json::from_str(&json).unwrap();
		assert_eq!(deserialized, operations);
	}

	#[test]
	fn test_key_serde() {
		let key = create_test_key();
		let json = serde_json::to_string(&key).unwrap();
		let deserialized: Key = serde_json::from_str(&json).unwrap();

		assert_eq!(deserialized.algorithm, key.algorithm);
		assert_eq!(deserialized.operations, key.operations);
		assert_eq!(deserialized.kid, key.kid);

		if let (
			KeyMaterial::OCT {
				secret: original_secret,
			},
			KeyMaterial::OCT {
				secret: deserialized_secret,
			},
		) = (&key.material, &deserialized.material)
		{
			assert_eq!(deserialized_secret, original_secret);
		} else {
			panic!("Expected both keys to be OCT variant");
		}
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

	#[kio::test]
	async fn test_hmac_algorithms() {
		let key_256 = Key::generate(Algorithm::HS256, Some(crate::KeyId::decode("test-id").unwrap()));
		let key_384 = Key::generate(Algorithm::HS384, Some(crate::KeyId::decode("test-id").unwrap()));
		let key_512 = Key::generate(Algorithm::HS512, Some(crate::KeyId::decode("test-id").unwrap()));

		let claims = create_test_claims();

		// Test that each algorithm can sign and verify
		for key in [key_256, key_384, key_512] {
			assert!(key.is_ok());
			let key = key.unwrap();

			let token = key.sign(&claims).unwrap();
			let verified_claims = key.verify(&token).unwrap();
			assert_eq!(verified_claims.root, claims.root);
		}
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

	#[test]
	fn private_rsa_rejects_other_primes() {
		let key = Key::generate(Algorithm::RS256, None).unwrap();
		let mut json = serde_json::to_value(&key).unwrap();
		json["oth"] = serde_json::json!([]);
		assert!(
			serde_json::from_value::<Key>(json)
				.expect_err("oth must be refused")
				.to_string()
				.contains("oth")
		);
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
	async fn test_rsa_pkcs1_asymmetric_algorithms() {
		let key_rs256 = Key::generate(Algorithm::RS256, Some(crate::KeyId::decode("test-id").unwrap()));
		let key_rs384 = Key::generate(Algorithm::RS384, Some(crate::KeyId::decode("test-id").unwrap()));
		let key_rs512 = Key::generate(Algorithm::RS512, Some(crate::KeyId::decode("test-id").unwrap()));

		for key in [key_rs256, key_rs384, key_rs512] {
			test_asymmetric_key(key);
		}
	}

	#[kio::test]
	async fn test_rsa_pss_asymmetric_algorithms() {
		let key_ps256 = Key::generate(Algorithm::PS256, Some(crate::KeyId::decode("test-id").unwrap()));
		let key_ps384 = Key::generate(Algorithm::PS384, Some(crate::KeyId::decode("test-id").unwrap()));
		let key_ps512 = Key::generate(Algorithm::PS512, Some(crate::KeyId::decode("test-id").unwrap()));

		for key in [key_ps256, key_ps384, key_ps512] {
			test_asymmetric_key(key);
		}
	}

	#[kio::test]
	async fn test_ec_asymmetric_algorithms() {
		let key_es256 = Key::generate(Algorithm::ES256, Some(crate::KeyId::decode("test-id").unwrap()));
		let key_es384 = Key::generate(Algorithm::ES384, Some(crate::KeyId::decode("test-id").unwrap()));

		for key in [key_es256, key_es384] {
			test_asymmetric_key(key);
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
	async fn test_ed_asymmetric_algorithms() {
		let key_eddsa = Key::generate(Algorithm::EdDSA, Some(crate::KeyId::decode("test-id").unwrap()));

		test_asymmetric_key(key_eddsa);
	}

	fn test_asymmetric_key(key: crate::Result<Key>) {
		assert!(key.is_ok());
		let key = key.unwrap();

		let claims = create_test_claims();
		let token = key.sign(&claims).unwrap();

		let private_verified_claims = key.verify(&token).unwrap();
		assert_eq!(
			private_verified_claims.root, claims.root,
			"validation using private key"
		);

		let public_verified_claims = key.public().unwrap().verify(&token).unwrap();
		assert_eq!(public_verified_claims.root, claims.root, "validation using public key");
	}

	#[kio::test]
	async fn test_cross_algorithm_verification_fails() {
		let key_256 = Key::generate(Algorithm::HS256, Some(crate::KeyId::decode("test-id").unwrap()));
		assert!(key_256.is_ok());
		let key_256 = key_256.unwrap();

		let key_384 = Key::generate(Algorithm::HS384, Some(crate::KeyId::decode("test-id").unwrap()));
		assert!(key_384.is_ok());
		let key_384 = key_384.unwrap();

		let claims = create_test_claims();
		let token = key_256.sign(&claims).unwrap();

		// Different algorithm should fail verification
		let result = key_384.verify(&token);
		assert!(result.is_err());
	}

	#[kio::test]
	async fn test_asymmetric_cross_algorithm_verification_fails() {
		let key_rs256 = Key::generate(Algorithm::RS256, Some(crate::KeyId::decode("test-id").unwrap()));
		assert!(key_rs256.is_ok());
		let key_rs256 = key_rs256.unwrap();

		let key_ps256 = Key::generate(Algorithm::PS256, Some(crate::KeyId::decode("test-id").unwrap()));
		assert!(key_ps256.is_ok());
		let key_ps256 = key_ps256.unwrap();

		let claims = create_test_claims();
		let token = key_rs256.sign(&claims).unwrap();

		// Different algorithm should fail verification
		let private_result = key_ps256.verify(&token);
		let public_result = key_ps256.public().unwrap().verify(&token);
		assert!(private_result.is_err());
		assert!(public_result.is_err());
	}

	#[test]
	fn test_rsa_pkcs1_public_key_conversion() {
		let key = Key::generate(Algorithm::RS256, Some(crate::KeyId::decode("test-id").unwrap()));
		assert!(key.is_ok());
		let key = key.unwrap();

		assert!(key.operations.contains(&KeyOperation::Sign));
		assert!(key.operations.contains(&KeyOperation::Verify));

		let public_key = key.public().unwrap();
		assert!(!public_key.operations.contains(&KeyOperation::Sign));
		assert!(public_key.operations.contains(&KeyOperation::Verify));

		match &key.material {
			KeyMaterial::RSA { public, private } => {
				assert!(private.is_some());
				assert_eq!(public.n.len(), 256);
				assert_eq!(public.e.len(), 3);

				match &public_key.material {
					KeyMaterial::RSA {
						public: guest_public,
						private: public_private,
					} => {
						assert!(public_private.is_none());
						assert_eq!(public.n, guest_public.n);
						assert_eq!(public.e, guest_public.e);
					}
					_ => panic!("Expected public key to be an RSA key"),
				}
			}
			_ => panic!("Expected private key to be an RSA key"),
		}
	}

	#[test]
	fn test_rsa_pss_public_key_conversion() {
		let key = Key::generate(Algorithm::PS384, Some(crate::KeyId::decode("test-id").unwrap()));
		assert!(key.is_ok());
		let key = key.unwrap();

		assert!(key.operations.contains(&KeyOperation::Sign));
		assert!(key.operations.contains(&KeyOperation::Verify));

		let public_key = key.public().unwrap();
		assert!(!public_key.operations.contains(&KeyOperation::Sign));
		assert!(public_key.operations.contains(&KeyOperation::Verify));

		match &key.material {
			KeyMaterial::RSA { public, private } => {
				assert!(private.is_some());
				assert_eq!(public.n.len(), 256);
				assert_eq!(public.e.len(), 3);

				match &public_key.material {
					KeyMaterial::RSA {
						public: guest_public,
						private: public_private,
					} => {
						assert!(public_private.is_none());
						assert_eq!(public.n, guest_public.n);
						assert_eq!(public.e, guest_public.e);
					}
					_ => panic!("Expected public key to be an RSA key"),
				}
			}
			_ => panic!("Expected private key to be an RSA key"),
		}
	}

	#[test]
	fn test_base64url_serialization() {
		let key = create_test_key();
		let json = serde_json::to_string(&key).unwrap();

		// Check that the secret is base64url encoded without padding
		let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
		let k_value = parsed["k"].as_str().unwrap();

		// Base64url should not contain padding characters
		assert!(!k_value.contains('='));
		assert!(!k_value.contains('+'));
		assert!(!k_value.contains('/'));

		// Verify it decodes correctly
		let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
			.decode(k_value)
			.unwrap();

		if let KeyMaterial::OCT {
			secret: original_secret,
		} = &key.material
		{
			assert_eq!(decoded, *original_secret);
		} else {
			panic!("Expected both keys to be OCT variant");
		}
	}

	#[test]
	fn test_backwards_compatibility_unpadded_base64url() {
		// Create a JSON with unpadded base64url (new format)
		let unpadded_json = r#"{"kty":"oct","alg":"HS256","key_ops":["sign","verify"],"k":"dGVzdC1zZWNyZXQtdGhhdC1pcy1sb25nLWVub3VnaC1mb3ItaG1hYy1zaGEyNTY","kid":"test-key-1"}"#;

		// Should be able to deserialize new format
		let key: Key = serde_json::from_str(unpadded_json).unwrap();
		assert_eq!(key.algorithm, Algorithm::HS256);
		assert_eq!(key.kid, Some(crate::KeyId::decode("test-key-1").unwrap()));

		if let KeyMaterial::OCT { secret } = &key.material {
			assert_eq!(secret, b"test-secret-that-is-long-enough-for-hmac-sha256");
		} else {
			panic!("Expected key to be OCT variant");
		}
	}

	#[test]
	fn test_backwards_compatibility_padded_base64url() {
		// Create a JSON with padded base64url (old format) - same secret but with padding
		let padded_json = r#"{"kty":"oct","alg":"HS256","key_ops":["sign","verify"],"k":"dGVzdC1zZWNyZXQtdGhhdC1pcy1sb25nLWVub3VnaC1mb3ItaG1hYy1zaGEyNTY=","kid":"test-key-1"}"#;

		// Should be able to deserialize old format for backwards compatibility
		let key: Key = serde_json::from_str(padded_json).unwrap();
		assert_eq!(key.algorithm, Algorithm::HS256);
		assert_eq!(key.kid, Some(crate::KeyId::decode("test-key-1").unwrap()));

		if let KeyMaterial::OCT { secret } = &key.material {
			assert_eq!(secret, b"test-secret-that-is-long-enough-for-hmac-sha256");
		} else {
			panic!("Expected key to be OCT variant");
		}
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

	#[test]
	fn test_file_io_base64url() {
		let key = create_test_key();
		let temp_dir = tempfile::tempdir().unwrap();
		let temp_path = temp_dir.path().join("test_jwk.key");

		// Write key to file as base64url
		key.to_file(&temp_path).unwrap();

		// Read file contents
		let contents = std::fs::read_to_string(&temp_path).unwrap();

		// Should be base64url encoded
		assert!(!contents.contains('{'));
		assert!(!contents.contains('}'));
		assert!(!contents.contains('"'));

		// Decode and verify it's valid JSON
		let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
			.decode(&contents)
			.unwrap();
		let json_str = String::from_utf8(decoded).unwrap();
		let _: serde_json::Value = serde_json::from_str(&json_str).unwrap();

		// Read key back from file
		let loaded_key = Key::from_file(&temp_path).unwrap();
		assert_eq!(loaded_key.algorithm, key.algorithm);
		assert_eq!(loaded_key.operations, key.operations);
		assert_eq!(loaded_key.kid, key.kid);

		if let (
			KeyMaterial::OCT {
				secret: original_secret,
			},
			KeyMaterial::OCT { secret: loaded_secret },
		) = (&key.material, &loaded_key.material)
		{
			assert_eq!(loaded_secret, original_secret);
		} else {
			panic!("Expected both keys to be OCT variant");
		}
	}

	#[test]
	fn test_file_io_raw_json() {
		let key = create_test_key();
		let temp_dir = tempfile::tempdir().unwrap();
		let temp_path = temp_dir.path().join("test_jwk_raw_json.key");

		// Write key as raw JSON (backwards compat format)
		let json = serde_json::to_string(&key).unwrap();
		std::fs::write(&temp_path, &json).unwrap();

		// Verify it looks like JSON
		assert!(json.starts_with('{'));

		// Load via from_file (should auto-detect JSON)
		let loaded_key = Key::from_file(&temp_path).unwrap();
		assert_eq!(loaded_key.algorithm, key.algorithm);
		assert_eq!(loaded_key.operations, key.operations);
		assert_eq!(loaded_key.kid, key.kid);

		if let (
			KeyMaterial::OCT {
				secret: original_secret,
			},
			KeyMaterial::OCT { secret: loaded_secret },
		) = (&key.material, &loaded_key.material)
		{
			assert_eq!(loaded_secret, original_secret);
		} else {
			panic!("Expected both keys to be OCT variant");
		}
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
}
