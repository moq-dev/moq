use super::*;
use rcgen::{CertificateParams, DistinguishedName, DnType, PublicKeyData, SigningKey};
use x509_cert::der::Encode;

/// A DER element: `tag`, the length, then `parts` joined.
fn tlv(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
	let value = parts.concat();
	let mut der = vec![tag];
	match value.len() {
		len @ 0..128 => der.push(len as u8),
		len @ 128..256 => der.extend([0x81, len as u8]),
		len => {
			der.push(0x82);
			der.extend((len as u16).to_be_bytes());
		}
	}
	der.extend(value);
	der
}

fn attribute(oid: &str, tag: u8, value: &[u8]) -> Vec<u8> {
	let oid = ObjectIdentifier::new_unwrap(oid).to_der().unwrap();
	tlv(0x30, &[&oid, &tlv(tag, &[value])])
}

/// A `Name` of `rdns`, each the attributes it holds in the order given.
fn name(rdns: &[&[&[u8]]]) -> Vec<u8> {
	let rdns: Vec<_> = rdns.iter().map(|attrs| tlv(0x31, attrs)).collect();
	tlv(0x30, &rdns.iter().map(Vec::as_slice).collect::<Vec<_>>())
}

const UTF8: u8 = 0x0c;
const PRINTABLE: u8 = 0x13;

/// A P-256 certificate signed by `key`, for what rcgen refuses to encode.
fn certificate(key: &rind_rcgen::KeyPair, serial: &[u8], issuer: &[u8], subject: &[u8], extension: &[u8]) -> Vec<u8> {
	let ecdsa_sha256 = tlv(0x30, &[&[0x06, 8, 0x2a, 0x86, 0x48, 0xce, 0x3d, 4, 3, 2]]);
	let tbs = tlv(
		0x30,
		&[
			&[0xa0, 3, 2, 1, 2],
			&tlv(2, &[serial]),
			&ecdsa_sha256,
			issuer,
			&tlv(
				0x30,
				&[&tlv(0x17, &[b"200101000000Z"]), &tlv(0x17, &[b"400101000000Z"])],
			),
			subject,
			&key.subject_public_key_info(),
			&tlv(0xa3, &[&tlv(0x30, &[extension])]),
		],
	);
	let signature = key.sign(&tbs).unwrap();
	tlv(0x30, &[&tbs, &ecdsa_sha256, &tlv(3, &[&[0], &signature])])
}

fn keypair() -> rind_rcgen::KeyPair {
	rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap()
}

/// A subjectAltName extension holding `names`.
fn san(names: &[&[u8]]) -> Vec<u8> {
	tlv(0x30, &[&[0x06, 3, 0x55, 0x1d, 0x11], &tlv(4, &[&tlv(0x30, names)])])
}

#[test]
fn the_issuer_keeps_its_encoded_order() {
	let mut params = CertificateParams::default();
	params.serial_number = Some(1u64.into());
	params.distinguished_name = DistinguishedName::new();
	params.distinguished_name.push(DnType::CountryName, "US");
	params.distinguished_name.push(DnType::OrganizationName, "Example");
	params.distinguished_name.push(DnType::CommonName, "Edge CA");
	let cert = params.self_signed(&keypair()).unwrap();
	let cert = Certificate::parse(cert.der()).unwrap();
	assert_eq!(cert.issuer(), "C=US, O=Example, CN=Edge CA");
}

/// Every expected string is what `x509-parser` 0.18.1 printed for the same bytes.
#[test]
fn names_format_as_auth_servers_know_them() {
	let cn = |tag, value: &[u8]| name(&[&[&attribute("2.5.4.3", tag, value)]]);
	for (name, expected) in [
		(name(&[]), ""),
		// The attributes of one RDN, encoded out of DER order.
		(
			name(&[&[
				&attribute("2.5.4.11", UTF8, b"z"),
				&attribute("2.5.4.3", UTF8, b"b"),
				&attribute("2.5.4.3", UTF8, b"a"),
			]]),
			"OU=z + CN=b + CN=a",
		),
		(
			name(&[
				&[&attribute("0.9.2342.19200300.100.1.25", 0x16, b"example")],
				&[&attribute("2.5.4.7", UTF8, b"Paris")],
				&[&attribute("2.5.4.8", UTF8, b"IDF")],
				&[&attribute("2.5.4.9", UTF8, b"1 Rue")],
				&[&attribute("2.5.4.5", PRINTABLE, b"42")],
				&[&attribute("0.9.2342.19200300.100.1.1", UTF8, b"me")],
				&[&attribute("1.2.840.113549.1.9.1", 0x16, b"a@b.c")],
				&[&attribute("2.5.4.97", UTF8, b"VATFR-1")],
			]),
			"DC=example, L=Paris, ST=IDF, streetAddress=1 Rue, serialNumber=42, uid=me, Email=a@b.c, \
			 OID(2.5.4.97)=VATFR-1",
		),
		// No escaping, nor a check of PrintableString's character set.
		(cn(PRINTABLE, b"*.a, O=b + c"), "CN=*.a, O=b + c"),
		(cn(0x1e, &[0, b'h', 0x20, 0xac]), "CN=h\u{20ac}"),
		// Not text, so hex.
		(cn(0x04, &[0xab, 0x01]), "CN=AB01"),
		(cn(UTF8, &[0xff]), "<X509Error: Invalid X.509 name>"),
	] {
		let der = certificate(&keypair(), &[1], &name, &name, &san(&[]));
		assert_eq!(Certificate::parse(&der).unwrap().issuer(), expected);
	}
}

#[test]
fn a_signature_covers_the_bytes_as_encoded() {
	let (key, ca) = (keypair(), name(&[&[&attribute("2.5.4.3", UTF8, b"ca")]]));
	let key_usage = |critical: &[u8]| tlv(0x30, &[&[0x06, 3, 0x55, 0x1d, 0x0f], critical, &[4, 4, 3, 2, 2, 4]]);
	// `critical` spelled out as FALSE, its default.
	let der = certificate(&key, &[1], &ca, &ca, &key_usage(&[1, 1, 0]));
	let cert = Certificate::parse(&der).unwrap();
	assert_ne!(
		x509_cert::Certificate::from_der(&der).unwrap().to_der().unwrap(),
		der,
		"the default was kept, so this proves nothing"
	);

	let provider = crate::provider::provider();
	assert!(cert.signed_by(&provider, &cert));

	let other = certificate(&keypair(), &[1], &ca, &ca, &key_usage(&[]));
	let other = Certificate::parse(&other).unwrap();
	assert!(!cert.signed_by(&provider, &other), "another key under the same name");

	let renamed = name(&[&[&attribute("2.5.4.3", UTF8, b"other")]]);
	let renamed = certificate(&key, &[1], &ca, &renamed, &key_usage(&[]));
	let renamed = Certificate::parse(&renamed).unwrap();
	assert!(!cert.signed_by(&provider, &renamed), "the same key under another name");
}

#[test]
fn a_serial_may_exceed_rfc_5280() {
	let empty = name(&[]);
	let der = certificate(&keypair(), &[0x7f; 32], &empty, &empty, &san(&[]));
	assert_eq!(Certificate::parse(&der).unwrap().serial(), "7f".repeat(32));
}

#[test]
fn the_subject_name_prefers_a_dns_name() {
	let subject = name(&[&[
		&attribute("2.5.4.3", UTF8, b"second"),
		&attribute("2.5.4.3", UTF8, b"first"),
	]]);
	let read = |extensions: &[u8]| {
		let der = certificate(&keypair(), &[1], &subject, &subject, extensions);
		Certificate::parse(&der).unwrap().subject_name()
	};
	let dns = |host: &[u8]| tlv(0x82, &[host]);
	let (a, b) = (dns(b"a.test"), dns(b"b.test"));
	let ip = tlv(0x87, &[&[127, 0, 0, 1]]);
	// An extension whose OID has a 33 bit arc, 2.25.2^32.
	let wide = tlv(0x30, &[&[0x06, 6, 0x69, 0x90, 0x80, 0x80, 0x80, 0x00], &[4, 0]]);
	assert_eq!(read(&[wide, san(&[&a])].concat()).as_deref(), Some("a.test"));
	// x400Address, which `x509-cert` has no type for.
	let x400 = tlv(0xa3, &[]);
	assert_eq!(read(&san(&[&ip, &x400, &a, &b])).as_deref(), Some("a.test"));
	assert_eq!(read(&san(&[&dns(&[0xff]), &b])).as_deref(), Some("b.test"));
	// The CN as encoded, not as sorted.
	assert_eq!(read(&san(&[&ip])).as_deref(), Some("second"));
	let repeated = [san(&[&a]), san(&[&b])].concat();
	assert_eq!(read(&repeated).as_deref(), Some("second"));
}
