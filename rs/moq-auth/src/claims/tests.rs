use super::*;

use std::time::Duration;

fn prefixes(texts: &[&str]) -> Prefixes {
	texts.iter().map(|text| text.parse().unwrap()).collect()
}

/// A fractional expiry writes earlier and a fractional not-before later, so neither
/// widens the window the claims asked for.
#[test]
fn fractional_times_narrow_the_window() {
	let at = kio::clock::Wall::UNIX_EPOCH + Duration::from_millis(1500);
	let claims = Claims {
		publish: prefixes(&[""]).into(),
		expires: Some(at),
		not_before: Some(at),
		..Default::default()
	};
	let json = serde_json::to_value(&claims).unwrap();
	assert_eq!((json["exp"].as_u64(), json["nbf"].as_u64()), (Some(1), Some(2)));
}

/// The builder sets what a literal does, and whole-second claims round-trip equal.
#[test]
fn builder_round_trips_equal() {
	let at = kio::clock::Wall::UNIX_EPOCH + Duration::from_secs(1_000);
	let claims = Claims::default()
		.with_publish(prefixes(&["room"]))
		.with_not_before(at)
		.with_expires(at + Duration::from_secs(60))
		.with_id(crate::TokenId::decode("abc-123").unwrap());
	assert_eq!(claims.not_before, Some(at));
	assert_eq!(claims.id, Some(crate::TokenId::decode("abc-123").unwrap()));
	let json = serde_json::to_string(&claims).unwrap();
	assert_eq!(serde_json::from_str::<Claims>(&json).unwrap(), claims);
}

fn claims(root: &str, publish: &[&str], subscribe: &[&str]) -> Claims {
	Claims {
		root: root.into(),
		publish: prefixes(publish).into(),
		subscribe: prefixes(subscribe).into(),
		..Default::default()
	}
}

/// `algebra` checks one prefix per role; a scope also has to cover every one of several, however
/// the root is spelled.
#[test]
fn a_scope_covers_every_requested_prefix() {
	let scope = Scope {
		root: "project".into(),
		publish: prefixes(&["live"]),
		..Default::default()
	};
	for (claims, allowed) in [
		(claims("project", &["live/room", "live/cam"], &[]), true),
		(claims("project", &["live/room", "other"], &[]), false),
		(claims("project", &["live/room"], &["live/room"]), false),
		(claims("/project/live/", &["room"], &[]), true),
	] {
		assert_eq!(scope.allows(&claims), allowed, "{claims:?}");
	}
}

#[test]
fn a_grant_of_nothing_is_useless() {
	assert!(matches!(Scope::default().validate(), Err(crate::Error::UselessScope)));
	let err = claims("room", &[], &[]).validate().unwrap_err().to_string();
	assert!(
		err.contains("no publish, subscribe, push, or listen allowed; token is useless"),
		"{err}"
	);
	claims("room", &["a"], &[]).validate().unwrap();
	claims("room", &[], &["a"]).validate().unwrap();
}

/// What authorizing `(root, publish, subscribe)` at a path leaves of each grant. `algebra` covers
/// one prefix per role.
#[test]
fn authorize_rebases_every_prefix_onto_the_path() {
	for (claims, path, publish, subscribe) in [
		(
			claims("", &[""], &["room/a", "room/b/c", "lobby"]),
			"room",
			&[""][..],
			&["a", "b/c"][..],
		),
		// Slashes around a root or a path are implicit.
		(
			claims("/room/123/", &["alice"], &["bob"]),
			"//room/123//",
			&["alice"],
			&["bob"],
		),
		(claims("demo", &["alice"], &[""]), "/", &["demo/alice"], &["demo"]),
		// `a\/b` is one segment holding a `/`, the spelling of a moq-transport field.
		(claims("room", &[r"a\/b"], &[r"a\/b/c"]), r"room/a\/b", &[""], &["c"]),
	] {
		let permissions = claims.authorize(path).unwrap();
		assert_eq!(permissions.publish, prefixes(publish), "{claims:?} at {path}");
		assert_eq!(permissions.subscribe, prefixes(subscribe), "{claims:?} at {path}");
	}
}

/// A path outside the root is told apart from one inside it that no grant reaches.
#[test]
fn authorize_names_what_the_path_missed() {
	for (root, path) in [("demo", "other"), ("foo", "foobar"), (r"a\/b", r"a\")] {
		let err = claims(root, &[""], &[""]).authorize(path).unwrap_err();
		assert!(matches!(err, crate::Error::RootMismatch(_)), "{root} at {path}: {err}");
	}
	let err = claims("", &[], &["demo"]).authorize("other").unwrap_err();
	assert!(matches!(err, crate::Error::NoAccess(_)), "{err}");
}

/// TEMPORARY MIGRATION (see `wire::alias`): prefixes are written as the subtree patterns a
/// release before 0.22 reads.
#[test]
fn grants_are_written_as_subtree_patterns() {
	let mut token = claims("live", &["camera1"], &["camera1", "camera2"]);
	for (id, json) in [
		(
			None,
			r#"{"root":"live","publish":["camera1/**"],"subscribe":["camera1/**","camera2/**"]}"#,
		),
		(
			Some("abc-123"),
			r#"{"root":"live","publish":["camera1/**"],"subscribe":["camera1/**","camera2/**"],"jti":"abc-123"}"#,
		),
	] {
		token.id = id.map(|id| crate::TokenId::decode(id).unwrap());
		assert_eq!(serde_json::to_string(&token).unwrap(), json);
		assert_eq!(serde_json::from_str::<Claims>(json).unwrap(), token);
	}
	for (subscribe, json) in [
		(&[""][..], r#"{"root":"demo","publish":["room/**"],"subscribe":["**"]}"#),
		(&[], r#"{"root":"demo","publish":["room/**"]}"#),
	] {
		let scope = Scope {
			root: "demo".into(),
			publish: prefixes(&["room"]),
			subscribe: prefixes(subscribe),
			..Default::default()
		};
		assert_eq!(serde_json::to_string(&scope).unwrap(), json);
		assert_eq!(serde_json::from_str::<Scope>(json).unwrap(), scope);
	}
}

/// Each spelling issuers have used reads as the same prefixes: released subtree patterns, bare
/// prefixes, and the legacy `put` and `get`, whose slashes were loose.
#[test]
fn every_released_spelling_reads_as_prefixes() {
	for json in [
		r#"{"root":"demo","publish":["a/b/**","c"],"subscribe":["**"]}"#,
		r#"{"root":"demo","publish":["a/b","c"],"subscribe":[""]}"#,
		r#"{"root":"demo","put":["/a//b/","c"],"get":[""]}"#,
	] {
		let token: Claims = serde_json::from_str(json).unwrap();
		assert_eq!(token, claims("demo", &["a/b", "c"], &[""]), "{json}");
		let scope: Scope = serde_json::from_str(json).unwrap();
		assert_eq!(
			scope,
			Scope::new("demo", token.publish.path, token.subscribe.path),
			"{json}"
		);
	}
	// Released claims, unlike a scope, also wrote one path as a bare string.
	let token: Claims = serde_json::from_str(r#"{"put":["a"],"get":"","exp":1700000000}"#).unwrap();
	assert_eq!(token.subscribe.path, prefixes(&[""]));
	assert!(token.expires.is_some());
	let token: Claims = serde_json::from_str(r#"{"subscribe":{"path":["**"],"rate":1000}}"#).unwrap();
	assert_eq!(token.subscribe.path, prefixes(&[""]));
}

/// A grant that would read wider than its issuer meant is refused rather than narrowed.
#[test]
fn ambiguous_grants_are_refused() {
	let long = format!(r#"{{"publish":[""],"jti":"{}"}}"#, "x".repeat(129));
	for (json, reason) in [
		// Legacy and current names together, unknown names, and nulls.
		(r#"{"publish":["a"],"get":["b"]}"#, ""),
		(r#"{"put":[],"subscribe":["b"]}"#, ""),
		(r#"{"put":["a"],"cluster":true}"#, ""),
		(r#"{"put":["a"],"push":["b"]}"#, "legacy"),
		(r#"{"get":["a"],"listen":["b"]}"#, "legacy"),
		(r#"{"put":null,"publish":["a"]}"#, ""),
		(r#"{"publish":null,"subscribe":["b"]}"#, ""),
		// Any wildcard but a trailing subtree.
		(r#"{"put":["a/*"]}"#, ""),
		(r#"{"publish":["*"]}"#, "wildcard"),
		(r#"{"publish":["cam-*.hang"]}"#, "wildcard"),
		(r#"{"publish":["a/**/b"]}"#, "wildcard"),
		(r#"{"publish":["a/*/**"]}"#, "wildcard"),
		(r#"{"publish":["/**"]}"#, "wildcard"),
		(r#"{"subscribe":["*/chat"]}"#, "wildcard"),
		// Roles no older release reads take not even that, nor a cap.
		(r#"{"push":["a/**"]}"#, "wildcard"),
		(r#"{"listen":["**"]}"#, "wildcard"),
		(r#"{"push":{"path":["a"],"rate":1000}}"#, ""),
		(r#"{"publish":["a"],"listen":null}"#, ""),
		(r#"{"publish":["/a"]}"#, ""),
		(r#"{"publish":["a/"]}"#, ""),
		(r#"{"publish":["a//b"]}"#, ""),
	] {
		for err in [
			serde_json::from_str::<Claims>(json).unwrap_err(),
			serde_json::from_str::<Scope>(json).unwrap_err(),
		] {
			assert!(err.to_string().contains(reason), "{json}: {err}");
		}
	}
	// Only a token carries a rate or an id.
	for json in [
		r#"{"publish":{"path":["*/a"],"rate":1000}}"#,
		r#"{"publish":[""],"jti":7}"#,
		r#"{"publish":[""],"jti":null}"#,
		r#"{"publish":[""],"jti":""}"#,
		r#"{"publish":[""],"jti":"has space"}"#,
		long.as_str(),
	] {
		assert!(serde_json::from_str::<Claims>(json).is_err(), "{json}");
	}
}

/// Sets one role of a token, a key scope, and the permissions a path leaves.
type Role = (
	fn(Claims, Prefixes) -> Claims,
	fn(Scope, Prefixes) -> Scope,
	fn(Permissions, Prefixes) -> Permissions,
);

const ROLES: [Role; 4] = [
	(
		|claims, at| claims.with_publish(at),
		|scope, at| Scope { publish: at, ..scope },
		|permissions, at| Permissions {
			publish: at,
			..permissions
		},
	),
	(
		|claims, at| claims.with_subscribe(at),
		|scope, at| Scope { subscribe: at, ..scope },
		|permissions, at| Permissions {
			subscribe: at,
			..permissions
		},
	),
	(
		|claims, at| claims.with_push(at),
		|scope, at| scope.with_push(at),
		|permissions, at| permissions.with_push(at),
	),
	(
		|claims, at| claims.with_listen(at),
		|scope, at| scope.with_listen(at),
		|permissions, at| permissions.with_listen(at),
	),
];

/// Each role alone makes a useful token and scope, authorizes as itself, survives the wire, and
/// is allowed by a scope of the same role only.
#[test]
fn every_role_stands_alone() {
	for (at, (claim, scope, permit)) in ROLES.into_iter().enumerate() {
		let token = claim(Claims::default().with_root("room"), prefixes(&["a/b"]));
		token.validate().unwrap();
		let json = serde_json::to_string(&token).unwrap();
		assert_eq!(serde_json::from_str::<Claims>(&json).unwrap(), token, "{json}");
		for (path, left) in [("room", "a/b"), ("", "room/a/b"), ("room/a", "b"), ("room/a/b/c", "")] {
			let expected = permit(Permissions::default(), prefixes(&[left]));
			assert!(!expected.is_empty());
			assert_eq!(token.authorize(path).unwrap(), expected, "{json} at {path:?}");
		}
		assert!(matches!(token.authorize("room/x"), Err(crate::Error::NoAccess(_))));

		let own = scope(Scope::default(), prefixes(&["room/a"]));
		own.validate().unwrap();
		let json = serde_json::to_string(&own).unwrap();
		assert_eq!(serde_json::from_str::<Scope>(&json).unwrap(), own, "{json}");
		assert!(own.allows(&token));
		assert!(!scope(Scope::default(), prefixes(&["room/b"])).allows(&token));
		let others = ROLES.into_iter().enumerate().filter(|(other, _)| *other != at);
		let others = others.fold(Scope::default(), |all, (_, (_, scope, _))| scope(all, Prefixes::all()));
		assert!(!others.allows(&token), "{json}");
	}
}

/// Roles no older release reads are written bare, after the ones it does.
#[test]
fn push_and_listen_are_written_bare() {
	let token = claims("live", &["a"], &[])
		.with_push(prefixes(&["in"]))
		.with_listen(prefixes(&[""]));
	let json = r#"{"root":"live","publish":["a/**"],"push":["in"],"listen":[""]}"#;
	assert_eq!(serde_json::to_string(&token).unwrap(), json);
	assert_eq!(serde_json::from_str::<Claims>(json).unwrap(), token);
}

/// Claims and scopes built in process hold each role to the limit a parsed one does.
#[test]
fn too_many_prefixes_are_refused() {
	let list = |count: usize| -> Prefixes { (0..count).map(|i| format!("a{i}").parse().unwrap()).collect() };
	for (claim, scope, _) in ROLES {
		claim(Claims::default(), list(1024)).validate().unwrap();
		scope(Scope::default(), list(1024)).validate().unwrap();
		let refused = [
			claim(Claims::default(), list(1025)).validate(),
			scope(Scope::default(), list(1025)).validate(),
		];
		for result in refused {
			let err = result.unwrap_err().to_string();
			assert!(err.contains("more than 1024 prefixes"), "{err}");
		}
	}
}
