//! Reads the certificate fields TLS identities report.

#[cfg(test)]
mod test;

use x509_cert::attr::AttributeTypeAndValue;
use x509_cert::der::asn1::{AnyRef, BitStringRef, ObjectIdentifier};
use x509_cert::der::oid::AssociatedOid;
use x509_cert::der::oid::db::rfc4519::COMMON_NAME;
use x509_cert::der::{self, Decode, Reader, SliceReader, Tag, TagNumber, Tagged};
use x509_cert::ext::{Extension, pkix::SubjectAltName};
use x509_cert::spki::{AlgorithmIdentifierRef, SubjectPublicKeyInfoRef};
use x509_cert::time::Time;

/// The fields of a certificate, borrowed from its DER.
///
/// Not `x509_cert::Certificate`, which refuses certificates webpki accepts (a long serial, a
/// date before 1970, an OID arc past 32 bits) and cannot give back the bytes it read: it sorts
/// the attributes of an RDN, and drops an explicit default such as `critical = FALSE`.
pub(super) struct Certificate<'a> {
	/// The signed bytes.
	tbs: &'a [u8],
	/// Big endian.
	serial: &'a [u8],
	issuer: &'a [u8],
	/// Seconds from the Unix epoch to `notAfter`, or 0 when it is earlier.
	not_after: u64,
	subject: &'a [u8],
	/// The subjectPublicKeyInfo.
	key: &'a [u8],
	extensions: Vec<AnyRef<'a>>,
	algorithm: &'a [u8],
	signature: BitStringRef<'a>,
}

impl<'a> Certificate<'a> {
	pub(super) fn parse(der: &'a [u8]) -> der::Result<Self> {
		let mut reader = SliceReader::new(der)?;
		let (tbs, algorithm, signature) =
			reader.sequence(|cert| Ok::<_, der::Error>((cert.tlv_bytes()?, cert.tlv_bytes()?, cert.decode()?)))?;
		reader.finish()?;

		SliceReader::new(tbs)?.sequence(|fields| {
			if matches!(Tag::peek(fields)?, Tag::ContextSpecific { .. }) {
				fields.tlv_bytes()?; // version
			}
			let serial = fields.decode::<AnyRef<'_>>()?;
			serial.tag().assert_eq(Tag::Integer)?;
			fields.tlv_bytes()?; // signature
			let issuer = fields.tlv_bytes()?;
			let not_after = fields.sequence(|validity| {
				validity.tlv_bytes()?; // notBefore
				validity.decode()
			})?;
			let subject = fields.tlv_bytes()?;
			let key = fields.tlv_bytes()?;
			let mut extensions = Vec::new();
			while !fields.is_finished() {
				let field = fields.decode::<AnyRef<'_>>()?;
				// issuerUniqueID and subjectUniqueID come first, at 1 and 2.
				if field.tag().number() == TagNumber(3) {
					extensions = Vec::from_der(field.value())?;
				}
			}
			Ok(Self {
				tbs,
				serial: serial.value(),
				issuer,
				not_after: unix_seconds(not_after)?,
				subject,
				key,
				extensions,
				algorithm,
				signature,
			})
		})
	}

	/// The serial in lowercase hex without leading zeros, or "0" for zero.
	pub(super) fn serial(&self) -> String {
		let hex = hex::encode(self.serial);
		match hex.trim_start_matches('0') {
			"" => "0".into(),
			serial => serial.into(),
		}
	}

	/// The issuer's distinguished name, in the format auth servers already receive: RDNs in
	/// encoded order joined by ", ", and the attributes of one RDN by " + ".
	pub(super) fn issuer(&self) -> String {
		// What `x509-parser` printed for a name holding text that does not decode.
		format_name(self.issuer).unwrap_or_else(|| "<X509Error: Invalid X.509 name>".into())
	}

	/// The first SAN DNS name, else the CN.
	pub(super) fn subject_name(&self) -> Option<String> {
		self.dns_name().or_else(|| self.common_name())
	}

	/// The first SAN DNS name. `None` when the extension is missing, repeated, or malformed.
	fn dns_name(&self) -> Option<String> {
		const DNS_NAME: Tag = Tag::ContextSpecific {
			constructed: false,
			number: TagNumber(2),
		};
		let mut sans = self
			.extensions
			.iter()
			// Skip one that does not decode, such as for an OID arc past 32 bits.
			.filter_map(|ext| ext.decode_as::<Extension>().ok())
			.filter(|ext| ext.extn_id == SubjectAltName::OID);
		let (Some(san), None) = (sans.next(), sans.next()) else {
			return None;
		};
		// Not `SubjectAltName`, which fails as a whole on one name of a kind it cannot decode.
		let names = Vec::<AnyRef<'_>>::from_der(san.extn_value.as_bytes()).ok()?;
		names
			.iter()
			.filter(|name| name.tag() == DNS_NAME)
			.find_map(|name| utf8(name.value()))
	}

	fn common_name(&self) -> Option<String> {
		let cn = rdns(self.subject)
			.ok()?
			.into_iter()
			.flatten()
			.find(|attr| attr.oid == COMMON_NAME)?;
		match cn.value.tag() {
			Tag::NumericString | Tag::PrintableString | Tag::Utf8String | Tag::Ia5String => utf8(cn.value.value()),
			_ => None,
		}
	}

	/// Seconds from the Unix epoch to `notAfter`, or 0 when it is earlier.
	pub(super) fn not_after(&self) -> u64 {
		self.not_after
	}

	/// Whether `issuer`'s key signed this, and this names it as the issuer.
	pub(super) fn signed_by(&self, provider: &rustls::crypto::CryptoProvider, issuer: &Certificate<'_>) -> bool {
		if self.issuer != issuer.subject {
			return false;
		}
		let (Ok(algorithm), Ok(key)) = (
			AlgorithmIdentifierRef::from_der(self.algorithm),
			SubjectPublicKeyInfoRef::from_der(issuer.key),
		) else {
			return false;
		};
		let oid = algorithm.oid.as_bytes();
		provider
			.signature_verification_algorithms
			.all
			.iter()
			// The identifier's DER opens with the OID's own tag and length.
			.filter(|alg| alg.signature_alg_id().get(2..).is_some_and(|id| id.starts_with(oid)))
			.any(|alg| {
				alg.verify_signature(key.subject_public_key.raw_bytes(), self.tbs, self.signature.raw_bytes())
					.is_ok()
			})
	}
}

/// Seconds from the Unix epoch to `time`, or 0 for the years before it, which [`Time`] refuses.
fn unix_seconds(time: AnyRef<'_>) -> der::Result<u64> {
	let before_1970 = match (time.tag(), time.value()) {
		// RFC 5280 reads a two digit year from 50 as 19YY.
		(Tag::UtcTime, [tens, ones, ..]) => (b"50"..b"70").contains(&&[*tens, *ones]),
		(Tag::GeneralizedTime, value) => value < b"1970".as_slice(),
		_ => false,
	};
	if before_1970 {
		return Ok(0);
	}
	Ok(time.decode_as::<Time>()?.to_unix_duration().as_secs())
}

/// The attributes of each RDN in a DER `Name`, in encoded order.
fn rdns(name: &[u8]) -> der::Result<Vec<Vec<AttributeTypeAndValue>>> {
	Vec::<AnyRef<'_>>::from_der(name)?
		.into_iter()
		.map(|rdn| {
			rdn.tag().assert_eq(Tag::Set)?;
			let mut attrs = SliceReader::new(rdn.value())?;
			let mut rdn = Vec::new();
			while !attrs.is_finished() {
				rdn.push(attrs.decode()?);
			}
			Ok(rdn)
		})
		.collect()
}

/// `None` when an attribute's text does not decode.
fn format_name(name: &[u8]) -> Option<String> {
	let rdns: Option<Vec<_>> = rdns(name)
		.ok()?
		.iter()
		.map(|rdn| {
			let attrs: Option<Vec<_>> = rdn.iter().map(format_attribute).collect();
			Some(attrs?.join(" + "))
		})
		.collect();
	Some(rdns?.join(", "))
}

fn format_attribute(attr: &AttributeTypeAndValue) -> Option<String> {
	let value = attr.value.value();
	let text = match attr.value.tag() {
		Tag::NumericString
		| Tag::VisibleString
		| Tag::PrintableString
		| Tag::GeneralString
		| Tag::TeletexString
		| Tag::VideotexString
		| Tag::Utf8String
		| Tag::Ia5String => utf8(value)?,
		Tag::BmpString => {
			// `x509-parser` read an odd last byte as a whole unit.
			let units: Vec<_> = value
				.chunks(2)
				.map(|unit| unit.iter().fold(0, |acc, byte| acc << 8 | u16::from(*byte)))
				.collect();
			String::from_utf16(&units).ok()?
		}
		_ => hex::encode_upper(value),
	};
	Some(match label(&attr.oid) {
		Some(label) => format!("{label}={text}"),
		None => format!("OID({})={text}", attr.oid),
	})
}

/// The label `x509-parser` gave an attribute type: its own abbreviation, else the short name in
/// `oid-registry`. An auth server may match on these, so they must not change.
fn label(oid: &ObjectIdentifier) -> Option<&'static str> {
	const LABELS: &[(ObjectIdentifier, &str)] = &[
		(ObjectIdentifier::new_unwrap("2.5.4.3"), "CN"),
		(ObjectIdentifier::new_unwrap("2.5.4.6"), "C"),
		(ObjectIdentifier::new_unwrap("2.5.4.7"), "L"),
		(ObjectIdentifier::new_unwrap("2.5.4.8"), "ST"),
		(ObjectIdentifier::new_unwrap("2.5.4.10"), "O"),
		(ObjectIdentifier::new_unwrap("2.5.4.11"), "OU"),
		(ObjectIdentifier::new_unwrap("0.9.2342.19200300.100.1.25"), "DC"),
		(ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.1"), "Email"),
		(ObjectIdentifier::new_unwrap("0.9.2342.19200300.100.1.1"), "uid"),
		(ObjectIdentifier::new_unwrap("2.5.4.0"), "objectClass"),
		(ObjectIdentifier::new_unwrap("2.5.4.1"), "aliasedEntryName"),
		(ObjectIdentifier::new_unwrap("2.5.4.2"), "knowledgeInformation"),
		(ObjectIdentifier::new_unwrap("2.5.4.4"), "surname"),
		(ObjectIdentifier::new_unwrap("2.5.4.5"), "serialNumber"),
		(ObjectIdentifier::new_unwrap("2.5.4.9"), "streetAddress"),
		(ObjectIdentifier::new_unwrap("2.5.4.12"), "title"),
		(ObjectIdentifier::new_unwrap("2.5.4.13"), "description"),
		(ObjectIdentifier::new_unwrap("2.5.4.14"), "searchGuide"),
		(ObjectIdentifier::new_unwrap("2.5.4.15"), "businessCategory"),
		(ObjectIdentifier::new_unwrap("2.5.4.16"), "postalAddress"),
		(ObjectIdentifier::new_unwrap("2.5.4.17"), "postalCode"),
		(ObjectIdentifier::new_unwrap("2.5.4.41"), "name"),
		(ObjectIdentifier::new_unwrap("2.5.4.42"), "givenName"),
		(ObjectIdentifier::new_unwrap("2.5.4.43"), "initials"),
		(ObjectIdentifier::new_unwrap("2.5.4.44"), "generationQualifier"),
		(ObjectIdentifier::new_unwrap("2.5.4.45"), "uniqueIdentifier"),
		(ObjectIdentifier::new_unwrap("2.5.4.46"), "dnQualifier"),
		(ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.2"), "unstructuredName"),
		(ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.3"), "contentType"),
		(ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.4"), "id-messageDigest"),
		(ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.5"), "signing-time"),
		(
			ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.7"),
			"challengePassword",
		),
		(
			ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.14"),
			"extensionRequest",
		),
		(
			ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.15"),
			"smimeCapabilities",
		),
		(ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.20"), "friendlyName"),
		(
			ObjectIdentifier::new_unwrap("1.3.6.1.4.1.311.60.2.1.1"),
			"msJurisdictionLocality",
		),
		(
			ObjectIdentifier::new_unwrap("1.3.6.1.4.1.311.60.2.1.2"),
			"msJurisdictionStateOrProvince",
		),
		(
			ObjectIdentifier::new_unwrap("1.3.6.1.4.1.311.60.2.1.3"),
			"msJurisdictionCountry",
		),
	];
	LABELS.iter().find(|(known, _)| known == oid).map(|(_, label)| *label)
}

fn utf8(value: &[u8]) -> Option<String> {
	std::str::from_utf8(value).ok().map(str::to_string)
}
