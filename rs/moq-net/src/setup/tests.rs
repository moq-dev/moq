use super::*;

/// The moq-transport SETUP's Length is 16 bits through draft-22 and a varint from
/// draft-23 (section 9.1).
#[test]
fn ietf_setup_length_follows_the_draft() {
	let setup = Setup {
		parameters: Bytes::from_static(&[0x00]),
	};
	let draft22 = Version::ietf(crate::ietf::Version::Draft22);
	let draft23 = Version::ietf(crate::ietf::Version::Draft23);
	let mut kind = Vec::new();
	Encoder::new(&mut kind, draft22.into()).varint(SETUP).unwrap();

	for (version, length) in [(draft22, &[0x00, 0x01][..]), (draft23, &[0x01][..])] {
		let wire = setup.encode_bytes(version).unwrap();
		assert_eq!(wire, [&kind[..], length, &[0x00]].concat(), "{version}");
		let (decoded, _) = Setup::decode_slice(&wire, version).unwrap();
		assert_eq!(decoded.parameters, setup.parameters, "{version}");
	}

	// A length past the default MAX_CONTROL_MESSAGE_SIZE is refused at the prefix.
	let mut wire = kind.clone();
	Encoder::new(&mut wire, draft23.into())
		.varint(MAX_SETUP_SIZE as u64 + 1)
		.unwrap();
	assert!(matches!(
		Setup::decode_slice(&wire, draft23),
		Err(DecodeError::MessageTooLarge { .. })
	));
}

#[test]
fn credentials_stay_out_of_traces() {
	let secret = "credential-that-must-not-be-logged";
	let logs = crate::test_tracing::capture(tracing::Level::TRACE, || {
		let token = Token {
			kind: Token::OUT_OF_BAND,
			value: secret.as_bytes().to_vec(),
		};
		let setup = lite::Setup {
			path: Some(format!("/room?jwt={secret}")),
			token: Some(token.clone()),
			..Default::default()
		};
		let wire = setup.encode_bytes(lite::Version::Lite07).unwrap();
		assert_eq!(
			lite::Setup::decode_slice(&wire, lite::Version::Lite07).unwrap().0,
			setup
		);
		let auth = lite::Auth {
			token: Bytes::copy_from_slice(secret.as_bytes()),
		};
		let wire = auth.encode_bytes(lite::Version::Lite07).unwrap();
		assert_eq!(lite::Auth::decode_slice(&wire, lite::Version::Lite07).unwrap().0, auth);

		let version = crate::ietf::Version::Draft22;
		let mut params = crate::ietf::Parameters::default();
		crate::ietf::token::into_setup(&mut params, &token, version).unwrap();
		params.set_bytes(
			crate::ietf::ParameterBytes::Path,
			format!("/room?jwt={secret}").into_bytes(),
		);
		let setup = Setup {
			parameters: params.encode_bytes(version).unwrap(),
		};
		let wire = setup.encode_bytes(crate::Version::ietf(version)).unwrap();
		let decoded = Setup::decode_slice(&wire, crate::Version::ietf(version)).unwrap().0;
		let (params, _) = crate::ietf::Parameters::decode_slice(&decoded.parameters, version).unwrap();
		assert_eq!(crate::ietf::token::from_setup(&params, version).unwrap(), Some(token));
		tracing::trace!(?setup, ?decoded, ?params, "SETUP diagnostics");

		let uri = format!("https://relay.example/room?jwt={secret}");
		let goaway = lite::Goaway {
			uri: uri.as_str().into(),
		};
		let wire = goaway.encode_bytes(lite::Version::Lite07).unwrap();
		lite::Goaway::decode_slice(&wire, lite::Version::Lite07).unwrap();
		let goaway = crate::ietf::GoAway {
			new_session_uri: uri.as_str().into(),
			timeout: 0,
			request_id: Some(crate::ietf::RequestId(0)),
		};
		let wire = goaway.encode_bytes(version).unwrap();
		crate::ietf::GoAway::decode_slice(&wire, version).unwrap();
		tracing::trace!(goaway = ?crate::goaway::Goaway::redirect(uri), "GOAWAY diagnostics");
	})
	.join("\n");
	let logs_contain = |needle: &str| logs.contains(needle);

	assert!(logs_contain("encoding"));
	assert!(logs_contain("decoded"));
	assert!(logs_contain("SETUP diagnostics"));
	assert!(logs_contain("GOAWAY diagnostics"));
	assert!(!logs_contain(secret));
	let decimal = format!("{:?}", secret.as_bytes());
	assert!(!logs_contain(&decimal[1..decimal.len() - 1]));
}

/// Deployed lite-01/02 peers frame both halves with draft-14's u16 size, not a varint.
#[test]
fn the_moql_setup_has_a_u16_size() {
	for v in [lite::Version::Lite01, lite::Version::Lite02] {
		let v = Version::lite(v);
		let client = Client {
			versions: coding::Versions::from([v.into()]),
			parameters: Bytes::from_static(&[0]),
		};
		let buf = client.encode_bytes(v).unwrap();
		assert_eq!(buf[..3], [CLIENT_SETUP, 0, (buf.len() - 3) as u8], "{v}");
		assert_eq!(Client::decode_slice(&buf, v).unwrap().0.versions, client.versions);

		let server = Server {
			version: v.into(),
			parameters: Bytes::from_static(&[0]),
		};
		let buf = server.encode_bytes(v).unwrap();
		assert_eq!(buf[..3], [SERVER_SETUP, 0, (buf.len() - 3) as u8], "{v}");
		assert_eq!(Server::decode_slice(&buf, v).unwrap().0.version, server.version);
	}
}

/// Never emit a legacy SETUP our own receiver would refuse.
#[test]
fn encode_enforces_the_setup_limit() {
	let v = Version::lite(lite::Version::Lite01);
	let parameters = Bytes::from(vec![0; MAX_SETUP_SIZE]);

	let client = Client {
		versions: coding::Versions::from([v.into()]),
		parameters: parameters.clone(),
	};
	let mut buf = Vec::new();
	assert!(matches!(
		client.encode(&mut Encoder::new(&mut buf, v.into()), v),
		Err(EncodeError::TooLarge)
	));

	let server = Server {
		version: v.into(),
		parameters,
	};
	let mut buf = Vec::new();
	assert!(matches!(
		server.encode(&mut Encoder::new(&mut buf, v.into()), v),
		Err(EncodeError::TooLarge)
	));
}

/// A CLIENT_SETUP offers at most 128 versions, however small its body, and we never send more.
#[test]
fn client_setup_caps_its_versions() {
	let version = Version::lite(crate::lite::Version::Lite02);
	let decode = |count: usize| {
		let mut body = Vec::new();
		let mut w = Encoder::new(&mut body, version.into());
		w.varint(count as u64).unwrap();
		for _ in 0..count {
			w.varint(1).unwrap();
		}
		w.varint(0).unwrap();
		let mut wire = vec![CLIENT_SETUP];
		wire.extend_from_slice(&(body.len() as u16).to_be_bytes());
		wire.extend_from_slice(&body);
		Client::decode(&mut Decoder::new(&wire, version.into()), version)
	};
	let encode = |count: usize| {
		Client {
			versions: vec![coding::Version(1); count].into(),
			parameters: Bytes::from_static(&[0]),
		}
		.encode_bytes(version)
	};
	assert_eq!(decode(128).unwrap().versions.len(), 128);
	assert!(encode(128).is_ok());
	assert!(matches!(decode(129), Err(DecodeError::TooMany)));
	assert!(matches!(encode(129), Err(EncodeError::TooLarge)));
}
