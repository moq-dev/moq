//! Cross-language observations of the existing wire targets. Selectors stay in the
//! fuzzer, so Bun only needs the negotiated version, message name and raw body.
use super::*;
use serde::Serialize;

#[derive(Serialize)]
#[serde(tag = "target", rename_all = "snake_case")]
enum Record {
	MissingSelector {
		hex: String,
	},
	Wire {
		version: crate::Version,
		message: &'static str,
		hex: String,
		integers: &'static str,
		comparison: Comparison,
		result: Option<Decoded>,
	},
	Announce {
		hex: String,
		events: Vec<Event>,
		consumed: usize,
	},
	Path {
		hex: String,
		paths: Option<Paths>,
	},
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Comparison {
	Exact,
	Routing,
	RustOnly,
	DecodeOnly(&'static str),
	Projected { field: &'static str, hex: Option<String> },
}

#[derive(Serialize)]
struct Decoded {
	consumed: usize,
	reencoded: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Event {
	Start(Path, Vec<String>),
	Update(String, Vec<String>),
	End(String),
}

#[derive(Serialize)]
struct Paths {
	target: Option<Path>,
	base: Option<Path>,
	operations: Option<Operations>,
}

#[derive(Serialize)]
struct Operations {
	parts: Vec<String>,
	hidden: bool,
	prefix: bool,
	stripped: Option<Path>,
	joined: Option<Path>,
	relative: Option<Relative>,
	resolved: Option<Path>,
	checked: Option<Path>,
	lite: Option<String>,
	namespace: Option<String>,
}

fn hex(bytes: &[u8]) -> String {
	bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn wire(
	version: crate::Version,
	message: &'static str,
	data: &[u8],
	comparison: Comparison,
	result: Option<Decoded>,
) -> Record {
	Record::Wire {
		version,
		message,
		hex: hex(data),
		integers: match message {
			"Varint" | "ClientSetup" | "ServerSetup" => "bigint",
			_ => "u53",
		},
		comparison,
		result,
	}
}

fn observe<'a, T, V>(
	data: &'a [u8],
	version: V,
	message: &'static str,
	mut comparison: Comparison,
	project: impl FnOnce(&mut T) -> Option<&'static str>,
) -> Record
where
	T: Decode<'a, V> + Encode<V>,
	V: Copy + Into<Form> + Into<crate::Version>,
{
	let result = T::decode_slice(data, version).ok().map(|(mut value, consumed)| {
		let reencoded = value.encode_bytes(version).ok().map(|b| hex(&b));
		if let Some(field) = project(&mut value) {
			comparison = Comparison::Projected {
				field,
				hex: value.encode_bytes(version).ok().map(|b| hex(&b)),
			};
		}
		Decoded { consumed, reencoded }
	});
	wire(version.into(), message, data, comparison, result)
}

fn lite_record(data: &[u8], v: lite::Version, kind: u8) -> Record {
	macro_rules! emit {
		(datagram) => {{
			let result = lite::Datagram::decode(Bytes::copy_from_slice(data), v)
				.ok()
				.map(|d| Decoded {
					consumed: data.len(),
					reencoded: d.encode_bytes(v).ok().map(|b| hex(&b)),
				});
			wire(v.into(), "Datagram", data, Comparison::Exact, result)
		}};
		($ty:ty,"Setup",$v:expr) => {
			observe::<$ty, _>(data, $v, "Setup", Comparison::Exact, |s| {
				let empty = s.implementation.as_deref() == Some("");
				if empty {
					s.implementation = None;
				}
				let changed = s.node.take().is_some() || s.ietf || empty;
				s.ietf = false;
				changed.then_some("node/ietf/empty implementation")
			})
		};
		($ty:ty,$name:tt,$v:expr) => {{
			let comparison = match $name {
				"Parameters" | "TrackProperties" => Comparison::RustOnly,
				"SessionInfo" => Comparison::DecodeOnly("no session info encoder"),
				"AnnounceBroadcast" if lite::AnnounceBroadcast::routing(data, v) => Comparison::Routing,
				_ => Comparison::Exact,
			};
			observe::<$ty, _>(data, $v, $name, comparison, |s| endpoint!(s, $name))
		}};
	}
	macro_rules! endpoint {
		($s:ident,"Track") => {
			$s.node.take().map(|_| "forwarding node")
		};
		($s:ident,"Tracks") => {
			$s.node.take().map(|_| "forwarding node")
		};
		($s:ident,"Datagrams") => {
			$s.node.take().map(|_| "forwarding node")
		};
		($s:ident,"Subscribe") => {
			$s.node.take().map(|_| "forwarding node")
		};
		($s:ident,"AnnounceBroadcast") => {
			match $s {
				lite::AnnounceBroadcast::Ended { hops, .. } if !hops.is_empty() => {
					*hops = Hops::new();
					Some("retired hops")
				}
				_ => None,
			}
		};
		($s:ident,"ClientSetup") => {
			parameters(&mut $s.parameters)
		};
		($s:ident,"ServerSetup") => {
			parameters(&mut $s.parameters)
		};
		($s:ident,$name:tt) => {{
			let _ = $s;
			None
		}};
	}
	fn parameters(p: &mut Bytes) -> Option<&'static str> {
		if p.as_ref() == [0] {
			return None;
		}
		*p = Bytes::from_static(&[0]);
		Some("opaque parameters")
	}
	lite_message!(kind, v, emit)
}

fn properties(p: &mut ietf::Properties) -> Option<&'static str> {
	if p.unknown.is_empty() && !p.dynamic_groups && !p.compress {
		return None;
	}
	p.unknown.clear();
	p.dynamic_groups = false;
	p.compress = false;
	Some("relay track properties")
}

fn ietf_record(data: &[u8], v: ietf::Version, kind: u8) -> Record {
	macro_rules! emit {
		(setup) => {{
			let outer = crate::Version::ietf(v);
			let result = crate::setup::Setup::decode_slice(data, outer)
				.ok()
				.and_then(|(s, consumed)| {
					ietf::Parameters::decode_slice(&s.parameters, v).ok()?;
					Some(Decoded {
						consumed,
						reencoded: s.encode_bytes(outer).ok().map(|b| hex(&b)),
					})
				});
			wire(
				outer,
				"Setup",
				data,
				Comparison::DecodeOnly("inline setup options"),
				result,
			)
		}};
		($ty:ty,$name:tt,$v:expr) => {{
			let comparison = match $name {
				"SubscribeTracks" | "PublishSkipped" | "PublishOk" => Comparison::RustOnly,

				"FetchObject" => Comparison::DecodeOnly("fetch stream position"),
				_ => Comparison::Exact,
			};
			observe::<$ty, _>(data, $v, $name, comparison, |s| token!(s, $name))
		}};
	}
	macro_rules! token {
		($s:ident,"Parameters") => {
			$s.endpoint_options().then_some("repeated unknown setup options")
		};
		($s:ident,"Subscribe") => {{
			let auth = token!($s);
			$s.new_group.take().map(|_| "new group request").or(auth)
		}};
		($s:ident,"SubscribeUpdate") => {
			token!($s)
		};
		($s:ident,"SubscribeNamespace") => {
			token!($s)
		};
		($s:ident,"Publish") => {{
			let auth = token!($s);
			properties(&mut $s.properties).or(auth)
		}};
		($s:ident,"SubscribeOk") => {
			properties(&mut $s.properties)
		};
		($s:ident,"FetchOk") => {
			properties(&mut $s.properties)
		};
		($s:ident,"PublishNamespace") => {
			token!($s)
		};
		($s:ident,"PublishNamespaceUpdate") => {
			token!($s)
		};
		($s:ident,"TrackStatus") => {
			token!($s)
		};
		($s:ident,"Fetch") => {
			token!($s)
		};
		($s:ident) => {
			$s.authorization_token.take().map(|_| "authorization_token")
		};
		($s:ident,$name:tt) => {{
			let _ = $s;
			None
		}};
	}
	ietf_message!(kind, v, emit)
}

fn paths(text: &str) -> Paths {
	let (target, base) = text.split_once('\n').unwrap_or((text, ""));
	let target = Path::new(target).ok();
	let base = Path::new(base).ok();
	let operations = target.as_ref().zip(base.as_ref()).map(|(t, b)| {
		let rel = Relative::new(b.as_str()).unwrap();
		let mut tuple = Vec::new();
		let namespace = ietf::namespace::encode_namespace(&mut Encoder::new(&mut tuple, Form::LeadingOnes), t)
			.ok()
			.map(|()| hex(&tuple));
		Operations {
			parts: t.parts().map(str::to_owned).collect(),
			hidden: t.is_hidden(),
			prefix: t.has_prefix(b),
			stripped: t.strip_prefix(b),
			joined: t.join(b).ok(),
			relative: t.relative(b),
			resolved: t.resolve(&rel).ok(),
			checked: t.try_resolve(&rel),
			lite: t.encode_bytes(lite::Version::Lite05).ok().map(|b| hex(&b)),
			namespace,
		}
	});
	Paths {
		target,
		base,
		operations,
	}
}

/// Observe one corpus input, resolving the fuzzer selectors to a version and message name.
#[expect(clippy::panic, reason = "fuzzing must report invariant violations as crashes")]
pub fn record(target: &str, data: &[u8]) -> impl Serialize {
	match (target, data) {
		("lite", [s, k, rest @ ..]) => {
			lite_record(rest, LITE_VERSIONS[*s as usize % LITE_VERSIONS.len()], k % LITE_KINDS)
		}
		("ietf", [s, k, rest @ ..]) => ietf_record(rest, ietf_version(*s), k % IETF_KINDS),
		("varint", [s, rest @ ..]) => {
			let v = varint_version(*s);
			let mut d = Decoder::new(rest, v.into());
			let result = d.varint().ok().map(|n| {
				let mut buf = Vec::new();
				Encoder::new(&mut buf, v.into()).varint(n).unwrap();
				Decoded {
					consumed: rest.len() - d.remaining(),
					reencoded: Some(hex(&buf)),
				}
			});
			wire(v, "Varint", rest, Comparison::Exact, result)
		}
		("announce", _) => {
			let (resolved, consumed) = resolve_announces(data, lite::Version::Lite07, true);
			let ids = |h: Vec<u64>| h.into_iter().map(|id| id.to_string()).collect();
			let events = resolved
				.into_iter()
				.map(|event| match event {
					Announced::Start(p, h) => Event::Start(p, ids(h)),
					Announced::Update(id, h) => Event::Update(id.to_string(), ids(h)),
					Announced::End(id) => Event::End(id.to_string()),
				})
				.collect();
			Record::Announce {
				hex: hex(data),
				events,
				consumed,
			}
		}
		("path", _) => Record::Path {
			hex: hex(data),
			paths: std::str::from_utf8(data).ok().map(paths),
		},
		("lite" | "ietf" | "varint", _) => Record::MissingSelector { hex: hex(data) },
		_ => panic!("unknown wire target: {target}"),
	}
}
