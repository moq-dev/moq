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
		let header = header(token)?;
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
		// Nothing verifies a longer one.
		bound_token(&token)?;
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
mod tests;
