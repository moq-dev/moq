use super::*;
use segments::{At, Id};

#[test]
fn parses_multisegment_broadcast_and_encoded_rendition() {
	assert_eq!(
		Route::parse("/project/live/@run/video/cam%231%2Fmain%3Falt/media.m3u8"),
		Some(Route {
			broadcast: moq_net::Path::from_static("project/live"),
			include: None,
			resource: Resource::Media {
				token: "run".to_string(),
				kind: Kind::Video,
				rendition: "cam#1/main?alt".to_string(),
			},
		})
	);
}

#[test]
fn parses_encoded_dash_rendition_as_one_segment() {
	let parsed = |path| {
		let route = Route::parse(path)?;
		let rendition = match &route.resource {
			Resource::Media { rendition, .. }
			| Resource::Init { rendition, .. }
			| Resource::Segment { rendition, .. } => rendition.clone(),
			Resource::Master | Resource::Manifest => return None,
		};
		Some((route.broadcast.to_string(), rendition))
	};

	// The manifest for broadcast `live` and rendition `video/1080p` emits these paths.
	// Unencoded, the same name names no identity.
	let cases = [
		("/live/@run/video/video%2F1080p/init.0123abcd.mp4", "video/1080p"),
		("/live/@run/video/video%2F1080p/seg/ab12cd34.t2000.m4s", "video/1080p"),
		("/live/@run/video/cam%3F1/init.0123abcd.mp4", "cam?1"),
		("/live/@run/video/cam%231/media.m3u8", "cam#1"),
		("/live/@run/audio/100%25/init.0123abcd.mp4", "100%"),
		("/live/@run/video/price%249/seg/ab12cd34.t0.m4s", "price$9"),
	];
	for (path, rendition) in cases {
		assert_eq!(parsed(path), Some(("live".into(), rendition.into())), "{path}");
	}
	assert_eq!(parsed("/live/@run/video/video/1080p/init.0123abcd.mp4"), None);
}

#[test]
fn parses_all_resource_routes() {
	let resource = |path| Route::parse(path).map(|route| route.resource);
	let segment = |generation: Option<&str>, at| Resource::Segment {
		token: "run".to_string(),
		kind: Kind::Video,
		rendition: "main".to_string(),
		segment: Id {
			generation: generation.map(str::to_string),
			tag: "ab12cd34".to_string(),
			at,
		},
	};
	assert_eq!(resource("/project/live/master.m3u8"), Some(Resource::Master));
	assert_eq!(resource("/project/live/manifest.mpd"), Some(Resource::Manifest));
	assert_eq!(
		resource("/project/live/@run/audio/main/init.0123abcd.mp4"),
		Some(Resource::Init {
			token: "run".to_string(),
			kind: Kind::Audio,
			rendition: "main".to_string(),
			hash: "0123abcd".to_string(),
		})
	);
	assert_eq!(
		resource("/project/live/@run/video/main/seg/ab12cd34.42.m4s"),
		Some(segment(None, At::Sequence(42)))
	);
	assert_eq!(
		resource("/project/live/@run/video/main/seg/run-1.ab12cd34.42.m4s"),
		Some(segment(Some("run-1"), At::Sequence(42)))
	);
	assert_eq!(
		resource("/project/live/@run/video/main/seg/ab12cd34.t2000.m4s"),
		Some(segment(None, At::Pts(2000)))
	);
	assert_eq!(
		resource("/project/live/@run/video/main/seg/init.ab12cd34.t2000.m4s"),
		Some(segment(Some("init"), At::Pts(2000)))
	);
	assert!(Route::parse("/master.m3u8").is_none());
	assert!(
		Route::parse("/project/live/video/main/media.m3u8").is_none(),
		"a rendition URL names its identity"
	);
	assert!(Route::parse("/project/live/@/video/main/media.m3u8").is_none());
	assert!(Route::parse("/project/live/@run/video/main/unknown").is_none());
	assert!(Route::parse("/project/live/@run/data/main/media.m3u8").is_none());
	assert!(Route::parse("/project/live/@run/video/main/init.mp4").is_none());
	assert!(Route::parse("/project/live/@run/video/main/init..mp4").is_none());
	assert!(Route::parse("/project/live/@run/video/main/seg/ab12cd34.tx.m4s").is_none());
	assert!(
		Route::parse("/project/live/@run/video/main/seg/42.m4s").is_none(),
		"a segment URL names its record track"
	);
	assert!(Route::parse("/project/live/@run/video/main/seg/1.ts").is_none());
}

#[test]
fn rejects_empty_path_segments() {
	assert!(Route::parse("/project//live/master.m3u8").is_none());
}

#[test]
fn an_encoded_separator_stays_in_its_broadcast_segment() {
	for (url, broadcast) in [
		("/project/private%2F/master.m3u8", r"project/private\/"),
		("/project%2Fprivate/master.m3u8", r"project\/private"),
		("/a%5Cb/master.m3u8", r"a\\b"),
	] {
		// Until the previous release is gone, a trailing escaped `/` is refused as a path,
		// which reaches `project/private` no more than a whole segment does.
		let Some(route) = Route::parse(url) else {
			assert!(moq_net::Path::new(broadcast).is_err(), "{url}");
			continue;
		};
		assert_eq!(route.broadcast.as_str(), broadcast, "{url}");
		assert!(
			!route
				.broadcast
				.has_prefix(&moq_net::Path::from_static("project/private")),
			"{url}"
		);
	}
}

#[test]
fn include_resources_keep_the_parent_policy_path() {
	for suffix in ["media.m3u8", "init.abcd.mp4", "seg/abcd.7.m4s"] {
		let route = Route::parse(&format!(
			"/room/live/@parent/include/a%2Fb/video/same%2Fname/@child/{suffix}"
		))
		.unwrap();
		assert_eq!(route.broadcast.as_str(), "room/live");
		assert_eq!(
			route.include,
			Some(Include {
				id: "a/b".into(),
				token: "child".into()
			})
		);
		let token = match route.resource {
			Resource::Media { token, .. } | Resource::Init { token, .. } | Resource::Segment { token, .. } => token,
			_ => panic!("wrong resource"),
		};
		assert_eq!(token, "parent");
	}
	let own = Route::parse("/room/@parent/include/id/@child/video/main/media.m3u8").unwrap();
	assert_eq!(own.broadcast.as_str(), "room/@parent/include/id");
	assert!(own.include.is_none());
	let escaped = Route::parse("/room%2Flive/@parent/include/id/video/main/@child/media.m3u8").unwrap();
	assert_eq!(escaped.broadcast.as_str(), r"room\/live");
	// Include-shaped but for the child slot: an ordinary URL on a longer broadcast path.
	let own = Route::parse("/room/@parent/include/id/video/@run/audio/seg/media.m3u8").unwrap();
	assert_eq!(own.broadcast.as_str(), "room/@parent/include/id/video");
	assert!(own.include.is_none());
	match own.resource {
		Resource::Media { token, kind, rendition } => {
			assert_eq!(token, "run");
			assert_eq!(kind, Kind::Audio);
			assert_eq!(rendition, "seg");
		}
		_ => panic!("wrong resource"),
	}
}

#[test]
fn a_playlist_names_the_whole_path_before_it() {
	for (file, resource) in [("master.m3u8", Resource::Master), ("manifest.mpd", Resource::Manifest)] {
		// The second broadcast has an include's shape, which only a rendition's resource can name.
		for broadcast in ["live/seg", "room/@parent/include/id/video/main/@child/seg"] {
			assert_eq!(
				Route::parse(&format!("/{broadcast}/{file}")),
				Some(Route {
					broadcast: moq_net::Path::from_static(broadcast),
					include: None,
					resource: resource.clone(),
				}),
				"{broadcast}/{file}"
			);
		}
	}
}
