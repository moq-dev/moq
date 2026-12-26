use super::*;

const LINGER: Duration = Duration::from_secs(30);

fn remote(route: u64) -> Candidate {
	Candidate {
		route,
		local: false,
		carried: true,
		claim: false,
		draining: false,
	}
}

fn local(route: u64) -> Candidate {
	Candidate {
		route,
		local: true,
		carried: true,
		claim: false,
		draining: false,
	}
}

fn info() -> track::Info {
	track::Info::timed()
}

fn name(s: &str) -> track::Key {
	track::Key::from(s)
}

/// Actions compare by their debug form: `Error` has no equality.
#[track_caller]
fn assert_actions(actual: Vec<Action>, expected: &[Action]) {
	assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
}

/// The expiry index and next deadline agree with a full scan of the tracks.
#[track_caller]
fn assert_index_matches_scan(front: &Front) {
	let scanned: BTreeSet<_> = front
		.tracks
		.iter()
		.filter_map(|(name, track)| match track.state {
			TrackState::Parked { since } => Some((since.saturating_add(front.linger), name.clone())),
			_ => None,
		})
		.collect();
	assert_eq!(front.parked, scanned);
	assert_eq!(front.next_deadline(), scanned.first().map(|(at, _)| *at));
}

/// A front querying `source` through `candidate` for the read track `video`.
fn querying(candidate: Candidate, source: u64) -> Front {
	query_on(Front::new(LINGER), candidate, source)
}

/// [`querying`] on `front`.
fn query_on(mut front: Front, candidate: Candidate, source: u64) -> Front {
	assert_actions(
		front.step(Event::Selected {
			best: Some(candidate),
			serving_closing: false,
			superseded: false,
		}),
		&[Action::Request { route: candidate.route }],
	);
	assert_actions(
		front.step(Event::Resolved {
			route: candidate.route,
			result: Ok(source),
		}),
		&[Action::Resolve],
	);
	let t0 = Instant::now();
	assert_actions(
		front.step(Event::TrackAssigned {
			track: name("video"),
			now: t0,
		}),
		&[Action::Arm {
			at: Some(t0.saturating_add(LINGER)),
		}],
	);
	assert_actions(
		front.step(Event::Wanted { track: name("video") }),
		&[
			Action::Query {
				track: name("video"),
				source,
			},
			Action::Arm { at: None },
		],
	);
	front
}

/// A front serving `source` through `candidate`, with `video` spliced and read.
fn serving(candidate: Candidate, source: u64) -> Front {
	serve_on(Front::new(LINGER), candidate, source)
}

/// [`serving`] on `front`.
fn serve_on(front: Front, candidate: Candidate, source: u64) -> Front {
	let mut front = query_on(front, candidate, source);
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("video"),
			source,
			closing: false,
			result: Ok(info()),
		}),
		&[Action::Splice {
			track: name("video"),
			source,
		}],
	);
	front
}

/// A front with standbys on, serving `video` from source 100 on route 1 and watching it
/// from source 200 on the alternate route 2.
fn standing_by() -> Front {
	stand_by(serve_on(Front::new(LINGER).with_standby(true), remote(1), 100))
}

/// `front`, its `video` watching source 200 on the alternate route 2, which a standby
/// watches while it is still asked.
fn stand_by(mut front: Front) -> Front {
	assert_actions(
		front.step(Event::Alternates {
			routes: vec![remote(2)],
		}),
		&[
			Action::Watch {
				track: name("video"),
				route: 2,
				source: None,
				patience: 0,
			},
			Action::RequestAlternate { route: 2 },
		],
	);
	assert_actions(
		front.step(Event::AlternateResolved {
			route: 2,
			result: Ok(200),
		}),
		&[Action::Watch {
			track: name("video"),
			route: 2,
			source: Some(200),
			patience: 0,
		}],
	);
	front
}

/// [`standing_by`], with `video` moved to the alternate after its standby found it lagging,
/// and asking for a standby on the route it left.
fn moved() -> Front {
	let mut front = standing_by();
	assert_actions(
		front.step(Event::Lagged { track: name("video") }),
		&[
			Action::Unwatch { track: name("video") },
			Action::Query {
				track: name("video"),
				source: 200,
			},
			Action::Watch {
				track: name("video"),
				route: 1,
				source: None,
				patience: 0,
			},
			Action::RequestAlternate { route: 1 },
		],
	);
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 200,
			closing: false,
			result: Ok(info()),
		}),
		&[Action::Splice {
			track: name("video"),
			source: 200,
		}],
	);
	front
}

#[test]
fn standbys_stay_off_by_default() {
	let mut front = serving(remote(1), 100);
	assert_actions(
		front.step(Event::Alternates {
			routes: vec![remote(2)],
		}),
		&[],
	);
}

/// A lagging track moves alone to its standby's route, whose standby then watches the route
/// it left, last among the others: it moves back only once its new route lags that one.
#[test]
fn a_moved_track_watches_the_route_it_left_last() {
	let mut front = moved();
	assert_eq!(front.serving(), Some(100), "the front still serves route 1");
	assert_actions(
		front.step(Event::AlternateResolved {
			route: 1,
			result: Ok(101),
		}),
		&[Action::Watch {
			track: name("video"),
			route: 1,
			source: Some(101),
			patience: 0,
		}],
	);
	assert_actions(
		front.step(Event::Alternates {
			routes: vec![remote(2)],
		}),
		&[],
	);
	// A third route takes the standby ahead of the route the track left.
	assert_actions(
		front.step(Event::Alternates {
			routes: vec![remote(2), remote(3)],
		}),
		&[
			Action::Watch {
				track: name("video"),
				route: 3,
				source: None,
				patience: 0,
			},
			Action::RequestAlternate { route: 3 },
			Action::Detach {
				source: 101,
				drain: false,
			},
		],
	);
}

/// The alternate refusing the track returns it to the copy it left, and that alternate
/// is not asked for it again.
#[test]
fn a_refused_move_returns_to_the_copy_it_left() {
	let mut front = standing_by();
	front.step(Event::Lagged { track: name("video") });
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 200,
			closing: false,
			result: Err(Error::Stream(crate::StreamError::NotSupported).into()),
		}),
		&[
			Action::Unwatch { track: name("video") },
			Action::Detach {
				source: 200,
				drain: false,
			},
		],
	);
	assert_eq!(front.tracks[&name("video")].state, TrackState::Spliced { source: 100 });
	// Its route stays refused when the table moves, though its source was let go.
	assert_actions(
		front.step(Event::Alternates {
			routes: vec![remote(2), remote(3)],
		}),
		&[
			Action::Watch {
				track: name("video"),
				route: 3,
				source: None,
				patience: 0,
			},
			Action::RequestAlternate { route: 3 },
		],
	);
}

/// The alternate a track moved to closing returns it to the serving source.
#[test]
fn a_closed_alternate_returns_its_tracks_to_the_serving_source() {
	let mut front = moved();
	assert_actions(
		front.step(Event::SourceClosed { source: 200 }),
		&[
			Action::Detach {
				source: 200,
				drain: false,
			},
			Action::Query {
				track: name("video"),
				source: 100,
			},
			Action::Unwatch { track: name("video") },
		],
	);
}

/// A standby that saw no progress moves to the next alternate, with doubled patience.
#[test]
fn a_quiet_standby_moves_to_the_next_alternate() {
	let mut front = standing_by();
	assert_actions(
		front.step(Event::Alternates {
			routes: vec![remote(2), remote(3)],
		}),
		&[],
	);
	assert_actions(
		front.step(Event::Quiet { track: name("video") }),
		&[
			Action::Unwatch { track: name("video") },
			Action::Watch {
				track: name("video"),
				route: 3,
				source: None,
				patience: 1,
			},
			Action::RequestAlternate { route: 3 },
			Action::Detach {
				source: 200,
				drain: false,
			},
		],
	);
	assert_actions(
		front.step(Event::AlternateResolved {
			route: 3,
			result: Ok(300),
		}),
		&[Action::Watch {
			track: name("video"),
			route: 3,
			source: Some(300),
			patience: 1,
		}],
	);
	// Quiet again, with no other alternate standing: a fresh standby on the same route.
	assert_actions(
		front.step(Event::Alternates {
			routes: vec![remote(3)],
		}),
		&[],
	);
	assert_actions(
		front.step(Event::Quiet { track: name("video") }),
		&[
			Action::Unwatch { track: name("video") },
			Action::Watch {
				track: name("video"),
				route: 3,
				source: Some(300),
				patience: 2,
			},
		],
	);
}

/// A moved track keeps its alternate while nobody reads it, so a returning reader asks the
/// route it moved to rather than the one that stalled.
#[test]
fn a_parked_detour_keeps_its_alternate() {
	let mut front = moved();
	let now = Instant::now();
	assert_actions(
		front.step(Event::Unwanted {
			track: name("video"),
			now,
		}),
		&[
			Action::Park { track: name("video") },
			Action::Unwatch { track: name("video") },
			Action::Arm {
				at: Some(now.saturating_add(LINGER)),
			},
		],
	);
	assert_actions(
		front.step(Event::Wanted { track: name("video") }),
		&[
			Action::Query {
				track: name("video"),
				source: 200,
			},
			Action::Watch {
				track: name("video"),
				route: 1,
				source: None,
				patience: 0,
			},
			Action::RequestAlternate { route: 1 },
			Action::Arm { at: None },
		],
	);
}

/// A track moving on from one alternate to another keeps the one it leaves until the next
/// accepts, and returns to it, on its route, when the next refuses.
#[test]
fn a_refused_second_move_returns_to_the_alternate_it_left() {
	let mut front = moved();
	assert_actions(
		front.step(Event::Alternates {
			routes: vec![remote(2), remote(3)],
		}),
		&[
			Action::Watch {
				track: name("video"),
				route: 3,
				source: None,
				patience: 0,
			},
			Action::RequestAlternate { route: 3 },
		],
	);
	front.step(Event::AlternateResolved {
		route: 3,
		result: Ok(300),
	});
	front.step(Event::Lagged { track: name("video") });
	assert_eq!(front.tracks[&name("video")].state, TrackState::Querying { source: 300 });
	let refused = front.step(Event::TrackInfo {
		track: name("video"),
		source: 300,
		closing: false,
		result: Err(Error::Stream(crate::StreamError::NotSupported).into()),
	});
	assert!(
		!refused
			.iter()
			.any(|action| matches!(action, Action::Detach { source: 200, .. })),
		"{refused:?}"
	);
	let track = &front.tracks[&name("video")];
	assert_eq!(track.state, TrackState::Spliced { source: 200 });
	assert_eq!(track.detour, Some(2));
}

/// A move back whose alternate closes before answering leaves the track on the copy it was
/// reading, on that copy's route.
#[test]
fn a_move_back_whose_alternate_closes_stays_on_its_route() {
	let mut front = moved();
	front.step(Event::AlternateResolved {
		route: 1,
		result: Ok(101),
	});
	front.step(Event::Lagged { track: name("video") });
	assert_eq!(front.tracks[&name("video")].state, TrackState::Querying { source: 101 });
	let closed = front.step(Event::SourceClosed { source: 101 });
	assert!(
		!closed
			.iter()
			.any(|action| matches!(action, Action::Detach { source: 200, .. })),
		"{closed:?}"
	);
	let track = &front.tracks[&name("video")];
	assert_eq!(track.state, TrackState::Spliced { source: 200 });
	assert_eq!(track.detour, Some(2));
}

/// A track on a detour watches the serving route only until that drains, whether it is still
/// the best route or another replaces it, and reads on.
#[test]
fn a_detour_stops_watching_a_draining_serving_route() {
	let draining = Candidate {
		draining: true,
		..remote(1)
	};
	let events = [
		Event::Selected {
			best: Some(draining),
			serving_closing: false,
			superseded: false,
		},
		Event::Alternates {
			routes: vec![remote(2), draining],
		},
	];
	for event in events {
		let mut front = moved();
		front.step(Event::AlternateResolved {
			route: 1,
			result: Ok(101),
		});
		assert_actions(
			front.step(event),
			&[
				Action::Unwatch { track: name("video") },
				Action::Detach {
					source: 101,
					drain: false,
				},
			],
		);
		assert_eq!(front.tracks[&name("video")].state, TrackState::Spliced { source: 200 });
	}
}

/// [`moved`], with route 3 beating both routes and asked for `video` as source 300, while the
/// alternate's copy keeps feeding it.
fn moved_then_beaten() -> Front {
	let mut front = moved();
	front.step(Event::Alternates {
		routes: vec![remote(1), remote(2)],
	});
	front.step(Event::Selected {
		best: Some(remote(3)),
		serving_closing: false,
		superseded: false,
	});
	let attached = front.step(Event::Resolved {
		route: 3,
		result: Ok(300),
	});
	assert!(
		attached
			.iter()
			.any(|action| matches!(action, Action::Query { source: 300, .. })),
		"{attached:?}"
	);
	let track = &front.tracks[&name("video")];
	assert_eq!(track.draining, Some(200));
	assert_eq!(track.detour, None);
	front
}

/// A better route refusing a track returns it to the alternate copy it left, read again as that
/// route's own: once that copy fails and its source refuses too, the track reports the refusal
/// rather than wait on a copy that already ended.
#[test]
fn a_refused_takeover_reports_once_its_alternate_refuses() {
	let mut front = moved_then_beaten();
	front.step(Event::TrackInfo {
		track: name("video"),
		source: 300,
		closing: false,
		result: Err(Error::Stream(crate::StreamError::NotSupported).into()),
	});
	let track = &front.tracks[&name("video")];
	assert_eq!(track.state, TrackState::Spliced { source: 200 });
	assert_eq!(track.detour, Some(2));
	assert_eq!(track.draining, None, "the copy it reads again drains no longer");

	let failed = front.step(Event::TrackEnded {
		track: name("video"),
		source: 200,
		closing: false,
		result: Err(Error::Dropped),
		delivered: true,
	});
	assert!(
		failed
			.iter()
			.any(|action| matches!(action, Action::Query { source: 200, .. })),
		"{failed:?}"
	);
	let refused = front.step(Event::TrackInfo {
		track: name("video"),
		source: 200,
		closing: false,
		result: Err(Error::Stream(crate::StreamError::NotFound).into()),
	});
	assert!(
		refused.iter().any(|action| matches!(
			action,
			Action::Abort {
				refusal: track::Refusal::Failed {
					err: Error::Stream(crate::StreamError::NotSupported),
					..
				},
				..
			}
		)),
		"{refused:?}"
	);
}

/// A better route that lost a track once, then serves it when asked again, reads it off the
/// detour: the standby watches another route, which the track moves to once the better one stalls.
#[test]
fn a_takeover_serving_on_retry_keeps_a_standby() {
	let mut front = moved_then_beaten();
	front.step(Event::TrackInfo {
		track: name("video"),
		source: 300,
		closing: false,
		result: Err(Error::Stream(crate::StreamError::Unroutable).into()),
	});
	let track = &front.tracks[&name("video")];
	assert_eq!(track.state, TrackState::Spliced { source: 200 });
	assert_eq!(track.detour, Some(2));
	assert_eq!(track.draining, None);

	// The table moves: route 3 is asked again, the alternate's copy read until it answers.
	let asked = front.step(Event::Selected {
		best: Some(remote(3)),
		serving_closing: false,
		superseded: false,
	});
	assert!(
		asked
			.iter()
			.any(|action| matches!(action, Action::Query { source: 300, .. })),
		"{asked:?}"
	);
	let track = &front.tracks[&name("video")];
	assert_eq!(track.detour, None);
	assert_eq!(track.draining, Some(200));

	let served = front.step(Event::TrackInfo {
		track: name("video"),
		source: 300,
		closing: false,
		result: Ok(info()),
	});
	assert!(
		served
			.iter()
			.any(|action| matches!(action, Action::Splice { source: 300, .. })),
		"{served:?}"
	);
	let (route, source) = front.tracks[&name("video")].watching.expect("a standby");
	assert_eq!(
		(route, source),
		(2, Some(200)),
		"the standby watches a route other than 3"
	);

	let lagged = front.step(Event::Lagged { track: name("video") });
	assert!(
		lagged
			.iter()
			.any(|action| matches!(action, Action::Query { source: 200, .. })),
		"{lagged:?}"
	);
}

/// The copy a track drains dying while the better route is asked again leaves nothing to read once
/// that route loses the track again: it moves to an attached alternate rather than wait.
#[test]
fn a_track_stranded_without_a_copy_moves_to_an_alternate() {
	let mut front = moved_then_beaten();
	let unroutable = || Event::TrackInfo {
		track: name("video"),
		source: 300,
		closing: false,
		result: Err(Error::Stream(crate::StreamError::Unroutable).into()),
	};
	front.step(unroutable());
	front.step(Event::Selected {
		best: Some(remote(3)),
		serving_closing: false,
		superseded: false,
	});
	front.step(Event::TrackEnded {
		track: name("video"),
		source: 200,
		closing: false,
		result: Err(Error::Dropped),
		delivered: true,
	});
	let track = &front.tracks[&name("video")];
	assert_eq!(track.state, TrackState::Querying { source: 300 });
	assert_eq!(track.draining, None);

	let lost = front.step(unroutable());
	assert!(
		lost.iter()
			.any(|action| matches!(action, Action::Query { source: 200, .. })),
		"{lost:?}"
	);
	assert_eq!(front.tracks[&name("video")].detour, Some(2));
	// That alternate refusing too leaves it waiting for the table to move.
	let refused = front.step(Event::TrackInfo {
		track: name("video"),
		source: 200,
		closing: false,
		result: Err(Error::Stream(crate::StreamError::NotFound).into()),
	});
	assert!(
		!refused.iter().any(|action| matches!(action, Action::Query { .. })),
		"{refused:?}"
	);
	let asked = front.step(Event::Selected {
		best: Some(remote(3)),
		serving_closing: false,
		superseded: false,
	});
	assert!(
		asked
			.iter()
			.any(|action| matches!(action, Action::Query { source: 300, .. })),
		"{asked:?}"
	);
}

/// A content verdict from the alternate a track moved to ends the track, as from any copy.
#[test]
fn a_detour_ending_on_a_content_verdict_aborts_the_track() {
	let mut front = moved();
	let actions = front.step(Event::TrackEnded {
		track: name("video"),
		source: 200,
		closing: false,
		result: Err(Error::Stream(crate::StreamError::NotSupported)),
		delivered: true,
	});
	assert!(
		actions.iter().any(|action| matches!(
			action,
			Action::Abort {
				refusal: track::Refusal::Failed {
					err: Error::Stream(crate::StreamError::NotSupported),
					..
				},
				..
			}
		)),
		"{actions:?}"
	);
}

/// A track whose first query goes unanswered while its standby's route reports frames moves
/// its query there, and the answer to the abandoned query is ignored.
#[test]
fn an_unanswered_query_moves_to_the_standby() {
	let mut front = stand_by(query_on(Front::new(LINGER).with_standby(true), remote(1), 100));
	assert_actions(
		front.step(Event::Lagged { track: name("video") }),
		&[
			Action::Unwatch { track: name("video") },
			Action::Query {
				track: name("video"),
				source: 200,
			},
			Action::Watch {
				track: name("video"),
				route: 1,
				source: None,
				patience: 0,
			},
			Action::RequestAlternate { route: 1 },
		],
	);
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 100,
			closing: false,
			result: Ok(info()),
		}),
		&[],
	);
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 200,
			closing: false,
			result: Ok(info()),
		}),
		&[Action::Splice {
			track: name("video"),
			source: 200,
		}],
	);
}

/// A standby whose route never answers reports quiet like any other, and moves to the next.
#[test]
fn an_unanswered_alternate_gives_way_to_the_next() {
	let mut front = serve_on(Front::new(LINGER).with_standby(true), remote(1), 100);
	front.step(Event::Alternates {
		routes: vec![remote(2), remote(3)],
	});
	assert_actions(
		front.step(Event::Quiet { track: name("video") }),
		&[
			Action::Unwatch { track: name("video") },
			Action::Watch {
				track: name("video"),
				route: 3,
				source: None,
				patience: 1,
			},
			Action::RequestAlternate { route: 3 },
		],
	);
	assert!(!front.asking_alternate(2), "the unanswered request is dropped");
}

#[test]
fn first_source_resolves_and_serves_read_tracks() {
	let front = serving(remote(1), 100);
	assert_eq!(front.serving(), Some(100));
}

#[test]
fn nothing_routable_ends_an_unresolved_front() {
	let mut front = Front::new(LINGER);
	assert_actions(
		front.step(Event::Selected {
			best: None,
			serving_closing: false,
			superseded: false,
		}),
		&[Action::End {
			err: Error::Stream(crate::StreamError::Unroutable),
		}],
	);
	assert!(front.ended());
	assert_actions(front.step(Event::Closed), &[]);
}

#[test]
fn unchanged_selection_is_a_no_op() {
	let mut front = serving(remote(1), 100);
	assert_actions(
		front.step(Event::Selected {
			best: Some(remote(1)),
			serving_closing: false,
			superseded: false,
		}),
		&[],
	);
}

#[test]
fn better_route_takes_over_and_resplices() {
	let mut front = serving(remote(1), 100);
	assert_actions(
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		}),
		&[Action::Request { route: 2 }],
	);
	assert_actions(
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		}),
		&[
			Action::Detach {
				source: 100,
				drain: false,
			},
			Action::Query {
				track: name("video"),
				source: 200,
			},
		],
	);
	assert_eq!(front.serving, Some((200, remote(2))));
}

/// The serving source having no track of the name aborts the logical track as absent, so a
/// reader tells it from any other refusal without reading the error.
#[test]
fn a_serving_sources_absence_aborts_the_track_as_absent() {
	let mut front = querying(remote(1), 100);
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 100,
			closing: false,
			result: Err(track::Refusal::Absent),
		}),
		&[Action::Abort {
			track: name("video"),
			refusal: track::Refusal::Absent,
		}],
	);
}

#[test]
fn a_closing_source_answers_while_another_route_is_resolving() {
	let mut front = querying(remote(1), 100);
	front.step(Event::SourceClosed { source: 100 });
	front.step(Event::Selected {
		best: Some(remote(2)),
		serving_closing: false,
		superseded: false,
	});
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 100,
			closing: true,
			result: Ok(info()),
		}),
		&[Action::Splice {
			track: name("video"),
			source: 100,
		}],
	);
}

#[test]
fn a_stale_resolution_is_let_go() {
	let mut front = serving(remote(1), 100);
	front.step(Event::Selected {
		best: Some(remote(2)),
		serving_closing: false,
		superseded: false,
	});
	// The table moved back before the request landed.
	assert_actions(
		front.step(Event::Selected {
			best: Some(remote(1)),
			serving_closing: false,
			superseded: false,
		}),
		&[],
	);
	assert_actions(
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		}),
		&[Action::Detach {
			source: 200,
			drain: false,
		}],
	);
}

#[test]
fn dead_source_reselects_another_route() {
	let mut front = serving(remote(1), 100);
	assert_actions(
		front.step(Event::SourceClosed { source: 100 }),
		&[
			Action::Detach {
				source: 100,
				drain: true,
			},
			Action::Reselect,
		],
	);
	assert_eq!(front.excluded_routes(), &HashSet::from([1]));
	assert_actions(
		front.step(Event::Selected {
			best: Some(remote(3)),
			serving_closing: false,
			superseded: false,
		}),
		&[Action::Request { route: 3 }],
	);
	assert_actions(
		front.step(Event::Resolved {
			route: 3,
			result: Ok(300),
		}),
		&[Action::Query {
			track: name("video"),
			source: 300,
		}],
	);
}

/// A live source does not keep a front alive once its route is gone: nothing
/// new may be served from content nobody announces.
#[test]
fn retracted_route_with_no_replacement_ends_a_live_front() {
	let mut front = serving(local(1), 100);
	assert_actions(
		front.step(Event::Selected {
			best: None,
			serving_closing: false,
			superseded: false,
		}),
		&[Action::End {
			err: Error::Stream(crate::StreamError::Unroutable),
		}],
	);
}

#[test]
fn dead_source_with_no_replacement_ends() {
	let mut front = serving(remote(1), 100);
	front.step(Event::SourceClosed { source: 100 });
	assert_actions(
		front.step(Event::Selected {
			best: None,
			serving_closing: false,
			superseded: false,
		}),
		&[Action::End {
			err: Error::Stream(crate::StreamError::Unroutable),
		}],
	);
}

fn claim(route: u64) -> Candidate {
	Candidate {
		claim: true,
		..remote(route)
	}
}

/// A front whose claim's session closed under `video` before its copy failed, with no
/// other route yet: it waits on the claim the table still shows, never asking it again.
fn orphaned() -> Front {
	let mut front = serving(claim(1), 100);
	assert_actions(
		front.step(Event::SourceClosed { source: 100 }),
		&[
			Action::Detach {
				source: 100,
				drain: true,
			},
			Action::Reselect,
		],
	);
	assert_eq!(front.excluded_routes(), &HashSet::from([1]));
	assert!(front.waiting());
	assert_actions(
		front.step(Event::Selected {
			best: None,
			serving_closing: false,
			superseded: false,
		}),
		&[],
	);
	assert_actions(
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Err(Error::Session(crate::SessionError::Cancel)),
			delivered: true,
		}),
		&[],
	);
	front
}

/// The claim comes back on another session, a detour learned after the close: the
/// front resumes on it rather than end.
#[test]
fn a_closed_claim_resumes_on_the_session_that_serves_it_next() {
	let mut front = orphaned();
	assert_actions(
		front.step(Event::Selected {
			best: Some(claim(2)),
			serving_closing: false,
			superseded: false,
		}),
		&[Action::Request { route: 2 }],
	);
	assert_actions(
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		}),
		&[Action::Query {
			track: name("video"),
			source: 200,
		}],
	);
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 200,
			closing: false,
			result: Ok(info()),
		}),
		&[Action::Splice {
			track: name("video"),
			source: 200,
		}],
	);
	assert!(front.lost(&name("video")).is_none());
}

/// The session that serves the claim next frames the track differently: its verdict
/// ends the track, not the closed session's error.
#[test]
fn a_closed_claims_next_session_refusing_ends_with_its_verdict() {
	let mut front = orphaned();
	front.step(Event::Selected {
		best: Some(claim(2)),
		serving_closing: false,
		superseded: false,
	});
	front.step(Event::Resolved {
		route: 2,
		result: Ok(200),
	});
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 200,
			closing: false,
			result: Ok(info().with_compression(track::Compression::Deflate)),
		}),
		&[Action::Abort {
			track: name("video"),
			refusal: Error::Stream(crate::StreamError::NotSupported).into(),
		}],
	);
}

/// Nothing serves the claim again: the front ends, and its track with what ended the
/// copy, the session's error, not the later `Unroutable`.
#[test]
fn a_closed_claim_nothing_resumes_ends_with_the_sessions_error() {
	let mut front = orphaned();
	// The claim's debounce ran out: it left the table.
	front.retain_routes(|_| false);
	assert!(!front.waiting());
	assert_actions(
		front.step(Event::Selected {
			best: None,
			serving_closing: false,
			superseded: false,
		}),
		&[Action::End {
			err: Error::Stream(crate::StreamError::Unroutable),
		}],
	);
	assert_eq!(
		front.lost(&name("video")).map(|err| err.to_string()),
		Some(Error::Session(crate::SessionError::Cancel).to_string())
	);
}

/// The route that serves the claim next refuses the broadcast: every track ends with
/// that refusal, as its requesters do, not the closed session's error.
#[test]
fn a_closed_claims_next_route_refusing_ends_with_its_verdict() {
	let mut front = orphaned();
	front.step(Event::Selected {
		best: Some(claim(2)),
		serving_closing: false,
		superseded: false,
	});
	assert_actions(
		refuse(&mut front, 2),
		&[Action::End {
			err: Error::Stream(crate::StreamError::NotFound),
		}],
	);
	assert!(front.lost(&name("video")).is_none());
}

/// The closed source answers a query it was asked before its close, and the copy it
/// splices then dies while the front waits on its claim: the track waits too, and the
/// session that serves the claim next resumes it.
#[test]
fn a_copy_spliced_after_its_claim_closed_dying_waits_for_the_detour() {
	let mut front = querying(claim(1), 100);
	front.step(Event::SourceClosed { source: 100 });
	assert_actions(
		front.step(Event::Selected {
			best: None,
			serving_closing: false,
			superseded: false,
		}),
		&[],
	);
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 100,
			closing: true,
			result: Ok(info()),
		}),
		&[Action::Splice {
			track: name("video"),
			source: 100,
		}],
	);
	assert_actions(
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: true,
			result: Err(Error::Session(crate::SessionError::Cancel)),
			delivered: true,
		}),
		&[],
	);
	assert_eq!(
		front.lost(&name("video")).map(|err| err.to_string()),
		Some(Error::Session(crate::SessionError::Cancel).to_string())
	);
	assert_actions(
		front.step(Event::Selected {
			best: Some(claim(2)),
			serving_closing: false,
			superseded: false,
		}),
		&[Action::Request { route: 2 }],
	);
	assert_actions(
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		}),
		&[Action::Query {
			track: name("video"),
			source: 200,
		}],
	);
}

/// A front whose claim closed, asking the route that serves it next, with a copy the
/// closed source answered after its close spliced in and then dead.
fn late_copy_died_while_asking() -> Front {
	let mut front = querying(claim(1), 100);
	front.step(Event::SourceClosed { source: 100 });
	assert_actions(
		front.step(Event::Selected {
			best: Some(claim(2)),
			serving_closing: false,
			superseded: false,
		}),
		&[Action::Request { route: 2 }],
	);
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 100,
			closing: true,
			result: Ok(info()),
		}),
		&[Action::Splice {
			track: name("video"),
			source: 100,
		}],
	);
	assert_actions(
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: true,
			result: Err(Error::Session(crate::SessionError::Cancel)),
			delivered: true,
		}),
		&[],
	);
	front
}

/// The late copy dies while the next route is asked, and that route refuses the
/// broadcast: the track ends with the refusal, not the closed session's error.
#[test]
fn a_late_copy_dying_while_asking_yields_to_a_broadcast_refusal() {
	let mut front = late_copy_died_while_asking();
	assert_actions(
		refuse(&mut front, 2),
		&[Action::End {
			err: Error::Stream(crate::StreamError::NotFound),
		}],
	);
	assert!(front.lost(&name("video")).is_none());
}

/// The late copy dies while the next route is asked, whose source then refuses the
/// track: the track aborts with that refusal, not the closed session's error.
#[test]
fn a_late_copy_dying_while_asking_yields_to_a_track_refusal() {
	let mut front = late_copy_died_while_asking();
	assert_actions(
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		}),
		&[Action::Query {
			track: name("video"),
			source: 200,
		}],
	);
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 200,
			closing: false,
			result: Err(Error::Stream(crate::StreamError::NotSupported).into()),
		}),
		&[Action::Abort {
			track: name("video"),
			refusal: Error::Stream(crate::StreamError::NotSupported).into(),
		}],
	);
}

fn refuse(front: &mut Front, route: u64) -> Vec<Action> {
	front.step(Event::Resolved {
		route,
		result: Err(Refusal {
			err: Error::Stream(crate::StreamError::NotFound),
			standing: true,
		}),
	})
}

/// The winning route's refusal is the answer: no other route is asked.
#[test]
fn standing_refusal_ends_the_front() {
	let mut front = Front::new(LINGER);
	front.step(Event::Selected {
		best: Some(remote(1)),
		serving_closing: false,
		superseded: false,
	});
	assert_actions(
		refuse(&mut front, 1),
		&[Action::End {
			err: Error::Stream(crate::StreamError::NotFound),
		}],
	);
	assert!(front.ended());
}

/// The serving source died and its replacement refuses the path: the front ends with
/// that refusal rather than trying a third route.
#[test]
fn standing_refusal_after_the_source_died_ends_the_front() {
	let mut front = serving(remote(1), 100);
	front.step(Event::SourceClosed { source: 100 });
	front.step(Event::Selected {
		best: Some(remote(2)),
		serving_closing: false,
		superseded: false,
	});
	assert_actions(
		refuse(&mut front, 2),
		&[Action::End {
			err: Error::Stream(crate::StreamError::NotFound),
		}],
	);
}

/// A better route refusing ends the front even while another source serves: its read
/// tracks finish on the copies they are spliced from, and a new request gets the refusal.
#[test]
fn standing_refusal_while_serving_ends_the_front() {
	let mut front = serving(remote(1), 100);
	front.step(Event::Selected {
		best: Some(remote(2)),
		serving_closing: false,
		superseded: false,
	});
	assert_actions(
		refuse(&mut front, 2),
		&[Action::End {
			err: Error::Stream(crate::StreamError::NotFound),
		}],
	);
	assert!(front.excluded_routes().is_empty());
}

#[test]
fn retracted_route_is_not_a_refusal() {
	let mut front = Front::new(LINGER);
	front.step(Event::Selected {
		best: Some(remote(1)),
		serving_closing: false,
		superseded: false,
	});
	assert_actions(
		front.step(Event::Resolved {
			route: 1,
			result: Err(Refusal {
				err: Error::Stream(crate::StreamError::Unroutable),
				standing: false,
			}),
		}),
		&[Action::Reselect],
	);
	assert!(front.excluded_routes().is_empty());
	assert!(!front.ended());
}

#[test]
fn a_source_refusing_a_track_aborts_it_and_nothing_else() {
	let mut front = serving(remote(1), 100);
	front.step(Event::TrackAssigned {
		track: name("audio"),
		now: Instant::now(),
	});
	front.step(Event::Wanted { track: name("audio") });
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("audio"),
			source: 100,
			closing: false,
			result: Err(Error::Stream(crate::StreamError::NotFound).into()),
		}),
		&[Action::Abort {
			track: name("audio"),
			refusal: Error::Stream(crate::StreamError::NotFound).into(),
		}],
	);
	assert_eq!(front.tracks[&name("video")].state, TrackState::Spliced { source: 100 });
}

#[test]
fn a_closing_source_refusal_is_not_a_verdict() {
	let mut front = serving(remote(1), 100);
	front.step(Event::TrackAssigned {
		track: name("audio"),
		now: Instant::now(),
	});
	front.step(Event::Wanted { track: name("audio") });
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("audio"),
			source: 100,
			closing: true,
			result: Err(Error::Stream(crate::StreamError::NotFound).into()),
		}),
		&[],
	);
	assert!(front.tracks[&name("audio")].refused.is_empty());
	// The replacement is asked afresh.
	front.step(Event::SourceClosed { source: 100 });
	front.step(Event::Selected {
		best: Some(remote(2)),
		serving_closing: false,
		superseded: false,
	});
	let actions = front.step(Event::Resolved {
		route: 2,
		result: Ok(200),
	});
	assert!(
		actions
			.iter()
			.any(|action| matches!(action, Action::Query { track, source: 200 } if *track.name == *"audio"))
	);
}

#[test]
fn a_copy_dying_after_delivering_resplices() {
	let mut front = serving(remote(1), 100);
	assert_actions(
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Err(Error::Dropped),
			delivered: true,
		}),
		&[Action::Query {
			track: name("video"),
			source: 100,
		}],
	);
}

/// A copy reset before delivering, seen only once its source began closing, is no
/// refusal, yet ends the track with the reset rather than `Unroutable` when nothing
/// replaces the source, or when its replacement refuses. The driver reports it as the copy's end once spliced, or as the answer to
/// its query when the reset came before the metadata was read.
#[test]
fn a_closing_source_reset_reports_the_loss() {
	let reset = || Error::from(crate::StreamError::Session(crate::SessionError::Cancel));
	let ended = || {
		let mut front = serving(local(1), 100);
		let actions = front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: true,
			result: Err(reset()),
			delivered: false,
		});
		(front, actions)
	};
	let answered = || {
		let mut front = querying(local(1), 100);
		let actions = front.step(Event::TrackInfo {
			track: name("video"),
			source: 100,
			closing: true,
			result: Err(reset().into()),
		});
		(front, actions)
	};
	for (mut front, actions) in [ended(), answered()] {
		assert_actions(actions, &[]);
		assert!(front.tracks[&name("video")].refused.is_empty());
		front.step(Event::SourceClosed { source: 100 });

		let mut replaced = front.clone();
		replaced.step(Event::Selected {
			best: Some(local(2)),
			serving_closing: false,
			superseded: false,
		});
		replaced.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		});
		assert_actions(
			replaced.step(Event::TrackInfo {
				track: name("video"),
				source: 200,
				closing: false,
				result: Err(Error::Stream(crate::StreamError::NotFound).into()),
			}),
			&[Action::Abort {
				track: name("video"),
				refusal: reset().into(),
			}],
		);

		assert_actions(
			front.step(Event::Selected {
				best: None,
				serving_closing: false,
				superseded: false,
			}),
			&[Action::End {
				err: Error::Stream(crate::StreamError::Unroutable),
			}],
		);
		assert_eq!(
			front.lost(&name("video")).map(|err| err.to_string()),
			Some(reset().to_string())
		);
	}
}

/// A source that loses a copy mid-serve and then refuses its re-splice, such as a
/// closing publisher, ends the track with the loss, not the refusal.
#[test]
fn a_refused_resplice_reports_the_loss() {
	let mut front = serving(remote(1), 100);
	front.step(Event::TrackEnded {
		track: name("video"),
		source: 100,
		closing: false,
		result: Err(Error::Dropped),
		delivered: true,
	});
	assert!(matches!(front.lost(&name("video")), Some(Error::Dropped)));
	// A reader leaving abandons the recovery, so its loss is not reported later.
	let mut parked = front.clone();
	parked.step(Event::Unwanted {
		track: name("video"),
		now: Instant::now(),
	});
	assert!(parked.lost(&name("video")).is_none());
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 100,
			closing: false,
			result: Err(Error::Stream(crate::StreamError::NotFound).into()),
		}),
		&[Action::Abort {
			track: name("video"),
			refusal: Error::Dropped.into(),
		}],
	);
}

#[test]
fn a_copy_verdict_aborts_without_querying_again() {
	for candidate in [remote(1), local(1)] {
		for err in [
			Error::from(crate::StreamError::FrameTooLarge),
			Error::from(crate::StreamError::MalformedTrack),
			Error::Stream(crate::StreamError::App(7)),
			Error::Stream(crate::StreamError::NotFound),
			Error::Stream(crate::StreamError::NotSupported),
		] {
			let mut front = serving(candidate, 100);
			assert_actions(
				front.step(Event::TrackEnded {
					track: name("video"),
					source: 100,
					closing: false,
					result: Err(err.clone()),
					delivered: true,
				}),
				&[Action::Abort {
					track: name("video"),
					refusal: err.into(),
				}],
			);
			assert_actions(front.step(Event::Wanted { track: name("video") }), &[]);
		}
	}
}

/// A route losing the content judges the route, not the track: whether its copy fails
/// unroutable after delivering or it refuses the track so, the track waits for another
/// source rather than end, and asks the same one again only once the table moves.
#[test]
fn an_unroutable_route_strands_the_track_until_the_table_moves() {
	for err in [
		Error::Stream(crate::StreamError::Unroutable),
		Error::from(crate::StreamError::Unroutable),
	] {
		let mut front = serving(remote(1), 100);
		let lost = Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Err(err.clone()),
			delivered: true,
		};
		assert_actions(front.step(lost), &[]);
		// The table moved while the same route still wins: ask it again.
		let query = [Action::Query {
			track: name("video"),
			source: 100,
		}];
		let same = Event::Selected {
			best: Some(remote(1)),
			serving_closing: false,
			superseded: false,
		};
		assert_actions(front.step(same.clone()), &query);
		// Refused the same way: still waiting, and a reader returning asks nothing.
		let refused = Event::TrackInfo {
			track: name("video"),
			source: 100,
			closing: false,
			result: Err(err.clone().into()),
		};
		assert_actions(front.step(refused), &[]);
		assert_actions(front.step(Event::Wanted { track: name("video") }), &[]);
		// Another route serves it.
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		assert_actions(
			front.step(Event::Resolved {
				route: 2,
				result: Ok(200),
			}),
			&[
				Action::Detach {
					source: 100,
					drain: false,
				},
				Action::Query {
					track: name("video"),
					source: 200,
				},
			],
		);
		assert!(!front.ended());
		// With no route left the front ends, and the track with the route's loss.
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 200,
			closing: false,
			result: Err(err.clone().into()),
		});
		assert_actions(
			front.step(Event::Selected {
				best: None,
				serving_closing: false,
				superseded: false,
			}),
			&[Action::End {
				err: Error::Stream(crate::StreamError::Unroutable),
			}],
		);
		assert_eq!(
			front.lost(&name("video")).map(|err| err.to_string()),
			Some(err.to_string())
		);

		// A minted identity has no other route, and a local publisher's word is the track's
		// verdict with no news in flight to overtake it: either refusal ends the track, as
		// does a local copy failing so.
		for (local, carried) in [(false, false), (true, true)] {
			let candidate = Candidate {
				route: 1,
				local,
				carried,
				claim: false,
				draining: false,
			};
			let abort = [Action::Abort {
				track: name("video"),
				refusal: err.clone().into(),
			}];
			let mut front = querying(candidate, 100);
			let refused = Event::TrackInfo {
				track: name("video"),
				source: 100,
				closing: false,
				result: Err(err.clone().into()),
			};
			assert_actions(front.step(refused), &abort);
			if local {
				let mut front = serving(candidate, 100);
				let lost = Event::TrackEnded {
					track: name("video"),
					source: 100,
					closing: false,
					result: Err(err.clone()),
					delivered: true,
				};
				assert_actions(front.step(lost), &abort);
			}
		}
	}
}

/// A lite-07 claim carrying a minted identity (bridged from lite-06) still moves its table
/// across route updates and debounces, so an unroutable answer strands the track and asks
/// again once the table moves (or at once if the table already moved since the ask), rather
/// than aborting the track permanently while the claim stays online.
#[test]
fn a_minted_claim_strands_and_asks_again_on_unroutable() {
	let minted_claim = |route| Candidate {
		route,
		local: false,
		carried: false,
		claim: true,
		draining: false,
	};
	let same = |superseded| Event::Selected {
		best: Some(minted_claim(1)),
		serving_closing: false,
		superseded,
	};
	let refused = || Event::TrackInfo {
		track: name("video"),
		source: 100,
		closing: false,
		result: Err(Error::Stream(crate::StreamError::Unroutable).into()),
	};
	let query = [Action::Query {
		track: name("video"),
		source: 100,
	}];

	// Fresh subscribe refused before any move waits, then asks again once the table moves.
	let mut front = querying(minted_claim(1), 100);
	assert_actions(front.step(refused()), &[]);
	assert_actions(front.step(same(false)), &query);

	// Fresh subscribe refused after the table already moved asks again at once.
	let mut front = querying(minted_claim(1), 100);
	assert_actions(front.step(same(false)), &[]);
	assert_actions(front.step(refused()), &query);
	assert_actions(front.step(refused()), &[]);

	// A copy that delivered and lost its route to Unroutable asks again once the table moves.
	let mut front = serving(minted_claim(1), 100);
	assert_actions(front.step(same(false)), &[]);
	let lost = Event::TrackEnded {
		track: name("video"),
		source: 100,
		closing: false,
		result: Err(Error::Stream(crate::StreamError::Unroutable)),
		delivered: true,
	};
	assert_actions(front.step(lost), &query);
	assert_actions(front.step(refused()), &[]);

	// Another identity winning the path still ends a refused minted claim.
	let mut front = querying(minted_claim(1), 100);
	assert_actions(front.step(refused()), &[]);
	assert_actions(
		front.step(same(true)),
		&[Action::Abort {
			track: name("video"),
			refusal: Error::Stream(crate::StreamError::Unroutable).into(),
		}],
	);
}

/// A relay sends the news of a route change and the reset that change caused on different
/// streams, so the table can move before the loss arrives. A loss after the table moved since
/// the track asked already has its news, and waiting for another move would wait for good: the
/// track asks the same route again at once, whether its copy failed, the route refused it, or
/// a finished track's reroute was refused. A loss with no move since still waits for one, so a
/// stale route costs one ask per move, and a switch under way asks its new route anyway.
#[test]
fn a_loss_after_the_table_moved_asks_again_at_once() {
	let same = || Event::Selected {
		best: Some(remote(1)),
		serving_closing: false,
		superseded: false,
	};
	let refused = || Event::TrackInfo {
		track: name("video"),
		source: 100,
		closing: false,
		result: Err(Error::Stream(crate::StreamError::Unroutable).into()),
	};
	let query = [Action::Query {
		track: name("video"),
		source: 100,
	}];

	// The copy delivered, then was reset after the table moved.
	let mut front = serving(remote(1), 100);
	assert_actions(front.step(same()), &[]);
	let lost = Event::TrackEnded {
		track: name("video"),
		source: 100,
		closing: false,
		result: Err(Error::Stream(crate::StreamError::Unroutable)),
		delivered: true,
	};
	assert_actions(front.step(lost), &query);
	// Refused with no move since: it waits for the next.
	assert_actions(front.step(refused()), &[]);
	assert_actions(front.step(Event::Wanted { track: name("video") }), &[]);
	assert_actions(front.step(same()), &query);

	// The route refused the ask after the table moved while it was in flight.
	let mut front = querying(remote(1), 100);
	assert_actions(front.step(same()), &[]);
	assert_actions(front.step(refused()), &query);
	assert_actions(front.step(refused()), &[]);

	// A finished track's reroute refused after the table moved.
	let mut front = serving(remote(1), 100);
	front.step(Event::TrackEnded {
		track: name("video"),
		source: 100,
		closing: false,
		result: Ok(()),
		delivered: true,
	});
	assert_actions(front.step(same()), &[]);
	let reroute = [Action::Reroute {
		track: name("video"),
		source: 100,
	}];
	assert_actions(front.step(refused()), &reroute);
	assert_actions(front.step(refused()), &[]);

	// A switch under way asks its new route, not the one that refused.
	let mut front = querying(remote(1), 100);
	front.step(Event::Selected {
		best: Some(remote(2)),
		serving_closing: false,
		superseded: false,
	});
	assert_actions(front.step(refused()), &[]);
	assert_actions(
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		}),
		&[
			Action::Detach {
				source: 100,
				drain: false,
			},
			Action::Query {
				track: name("video"),
				source: 200,
			},
		],
	);
}

/// A claim whose identity another one now wins the path from refuses nothing it could later
/// answer: a track it refused unroutable ends with the refusal, whether the loss of the path
/// is learned after the refusal or before it, rather than ask the claim again. A track it
/// delivered, then lost, still waits for the table, and so does any other route's refusal,
/// since another route of the identity may continue it.
#[test]
fn a_superseded_claims_refusal_ends_the_track() {
	let selected = |best, superseded| Event::Selected {
		best: Some(best),
		serving_closing: false,
		superseded,
	};
	let refused = || Event::TrackInfo {
		track: name("video"),
		source: 100,
		closing: false,
		result: Err(Error::from(crate::StreamError::Unroutable).into()),
	};
	let abort = [Action::Abort {
		track: name("video"),
		refusal: Error::from(crate::StreamError::Unroutable).into(),
	}];

	// Refused while it still wins, then the table moves to another identity's win.
	let mut front = querying(claim(1), 100);
	assert_actions(front.step(refused()), &[]);
	assert_actions(front.step(selected(claim(1), true)), &abort);
	assert!(!front.ended(), "the front keeps serving its other tracks");
	assert_actions(front.step(selected(claim(1), true)), &[]);

	// Refused after the loss was learned.
	let mut front = querying(claim(1), 100);
	front.step(selected(claim(1), true));
	assert_actions(front.step(refused()), &abort);

	// The identity winning again leaves a refusal to wait for the table, as before. The table
	// moved since the track asked, so it asks once more first.
	let query = [Action::Query {
		track: name("video"),
		source: 100,
	}];
	let mut front = querying(claim(1), 100);
	front.step(selected(claim(1), true));
	front.step(selected(claim(1), false));
	assert_actions(front.step(refused()), &query);
	assert_actions(front.step(refused()), &[]);

	// A route that is no claim leaves it to another route of the identity, the loss learned
	// either way round.
	let mut front = querying(remote(1), 100);
	assert_actions(front.step(refused()), &[]);
	assert_actions(
		front.step(selected(remote(1), true)),
		&[Action::Query {
			track: name("video"),
			source: 100,
		}],
	);
	let mut front = querying(remote(1), 100);
	front.step(selected(remote(1), true));
	assert_actions(front.step(refused()), &query);
	assert_actions(front.step(refused()), &[]);

	// A copy that delivered and lost its claim waits for another route of the identity,
	// and a refusal after the loss was learned does not end it either. The loss came after
	// the table moved, so the claim is asked once more first.
	let mut front = serving(claim(1), 100);
	front.step(selected(claim(1), true));
	let lost = || Event::TrackEnded {
		track: name("video"),
		source: 100,
		closing: false,
		result: Err(Error::Stream(crate::StreamError::Unroutable)),
		delivered: true,
	};
	assert_actions(front.step(lost()), &query);
	assert_actions(front.step(refused()), &[]);
	assert_actions(front.step(Event::Wanted { track: name("video") }), &[]);
	front.step(selected(claim(2), true));
	assert_actions(
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		}),
		&[
			Action::Detach {
				source: 100,
				drain: false,
			},
			Action::Query {
				track: name("video"),
				source: 200,
			},
		],
	);
	// The replacement's refusal leaves it eligible for another route of the identity.
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 200,
			closing: false,
			result: Err(Error::Stream(crate::StreamError::Unroutable).into()),
		}),
		&[],
	);

	// A finished track's refused reroute concludes it, rather than ask again.
	let mut front = serving(claim(1), 100);
	front.step(Event::TrackEnded {
		track: name("video"),
		source: 100,
		closing: false,
		result: Ok(()),
		delivered: true,
	});
	front.step(selected(claim(1), true));
	let refused = || Event::TrackInfo {
		track: name("video"),
		source: 100,
		closing: false,
		result: Err(Error::from(crate::StreamError::Unroutable).into()),
	};
	assert_actions(front.step(refused()), &[Action::Conclude { track: name("video") }]);

	// Unless a replacement is already on its way, which reroutes it once it attaches.
	let mut front = serving(claim(1), 100);
	front.step(Event::TrackEnded {
		track: name("video"),
		source: 100,
		closing: false,
		result: Ok(()),
		delivered: true,
	});
	front.step(selected(claim(2), true));
	assert_actions(front.step(refused()), &[]);
}

/// A track still read from a draining copy reads on after the loss of the path, and ends
/// with that copy's verdict rather than wait for an answer that will not come.
#[test]
fn a_superseded_identity_lets_a_draining_copy_run_out() {
	let mut front = serving(claim(1), 100);
	front.step(Event::Selected {
		best: Some(claim(2)),
		serving_closing: false,
		superseded: false,
	});
	front.step(Event::Resolved {
		route: 2,
		result: Ok(200),
	});
	front.step(Event::TrackInfo {
		track: name("video"),
		source: 200,
		closing: false,
		result: Err(Error::from(crate::StreamError::Unroutable).into()),
	});
	assert_actions(
		front.step(Event::Selected {
			best: Some(claim(2)),
			serving_closing: false,
			superseded: true,
		}),
		&[],
	);
	assert_actions(
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Err(Error::Stream(crate::StreamError::App(7))),
			delivered: true,
		}),
		&[Action::Abort {
			track: name("video"),
			refusal: Error::Stream(crate::StreamError::App(7)).into(),
		}],
	);
}

/// The table moving toward a route that has yet to answer is no news for a stranded track:
/// it waits for that answer, or asks its own route again once that route wins back.
#[test]
fn a_pending_takeover_leaves_a_stranded_track_waiting() {
	let stranded = || {
		let mut front = serving(remote(1), 100);
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Err(Error::Stream(crate::StreamError::Unroutable)),
			delivered: true,
		});
		// A cheaper route wins: ask it, and nothing else.
		let cheaper = Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		};
		assert_actions(front.step(cheaper.clone()), &[Action::Request { route: 2 }]);
		assert_actions(front.step(cheaper), &[]);
		front
	};

	// It answers: the track asks it.
	let mut front = stranded();
	assert_actions(
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		}),
		&[
			Action::Detach {
				source: 100,
				drain: false,
			},
			Action::Query {
				track: name("video"),
				source: 200,
			},
		],
	);

	// It leaves first: the serving route wins again, which is the news the track waited for.
	let mut front = stranded();
	assert_actions(
		front.step(Event::Selected {
			best: Some(remote(1)),
			serving_closing: false,
			superseded: false,
		}),
		&[Action::Query {
			track: name("video"),
			source: 100,
		}],
	);
}

/// The serving source refuses a track unroutable while the copy it replaces still drains.
/// Once the table moves, the source is asked again with the draining copy still read, and
/// its answer replaces it. A request for the track after it aborted starts unstranded.
#[test]
fn a_stranded_track_still_draining_asks_again_when_the_table_moves() {
	let replaced = || {
		let mut front = serving(remote(1), 100);
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		});
		let refused = Event::TrackInfo {
			track: name("video"),
			source: 200,
			closing: false,
			result: Err(Error::from(crate::StreamError::Unroutable).into()),
		};
		assert_actions(front.step(refused), &[]);
		front
	};
	let query = [Action::Query {
		track: name("video"),
		source: 200,
	}];

	let mut front = replaced();
	let moved = Event::Selected {
		best: Some(remote(2)),
		serving_closing: false,
		superseded: false,
	};
	assert_actions(front.step(moved), &query);
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 200,
			closing: false,
			result: Ok(info()),
		}),
		&[Action::Splice {
			track: name("video"),
			source: 200,
		}],
	);

	// The draining copy fails for good; a fresh request asks the serving source.
	let mut front = replaced();
	assert_actions(
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Err(Error::Stream(crate::StreamError::App(7))),
			delivered: true,
		}),
		&[Action::Abort {
			track: name("video"),
			refusal: Error::Stream(crate::StreamError::App(7)).into(),
		}],
	);
	front.step(Event::TrackAssigned {
		track: name("video"),
		now: Instant::now(),
	});
	assert_actions(
		front.step(Event::Wanted { track: name("video") }),
		&[query[0].clone(), Action::Arm { at: None }],
	);
}

/// A replaced copy that delivered nothing loses its route after its replacement refused
/// the track: the replacement's answer stands, so the track ends with it rather than wait
/// on a route nothing serves from.
#[test]
fn a_drained_copy_lost_as_unroutable_leaves_the_serving_refusal_standing() {
	let mut front = serving(remote(1), 100);
	front.step(Event::Selected {
		best: Some(remote(2)),
		serving_closing: false,
		superseded: false,
	});
	front.step(Event::Resolved {
		route: 2,
		result: Ok(200),
	});
	let refused = Event::TrackInfo {
		track: name("video"),
		source: 200,
		closing: false,
		result: Err(Error::Stream(crate::StreamError::NotFound).into()),
	};
	assert_actions(front.step(refused), &[]);
	assert_actions(
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Err(Error::from(crate::StreamError::Unroutable)),
			delivered: false,
		}),
		&[Action::Abort {
			track: name("video"),
			refusal: Error::Stream(crate::StreamError::NotFound).into(),
		}],
	);
}

/// A replaced copy still draining fails unroutable after its replacement refused the
/// track so: the track waits on the serving source, the one it asks once the table moves.
#[test]
fn a_drained_copy_lost_as_unroutable_waits_on_the_serving_source() {
	let mut front = serving(remote(1), 100);
	front.step(Event::Selected {
		best: Some(remote(2)),
		serving_closing: false,
		superseded: false,
	});
	front.step(Event::Resolved {
		route: 2,
		result: Ok(200),
	});
	let unroutable = || Error::from(crate::StreamError::Unroutable);
	let refused = Event::TrackInfo {
		track: name("video"),
		source: 200,
		closing: false,
		result: Err(unroutable().into()),
	};
	assert_actions(front.step(refused), &[]);
	let drained = Event::TrackEnded {
		track: name("video"),
		source: 100,
		closing: false,
		result: Err(unroutable()),
		delivered: true,
	};
	assert_actions(front.step(drained), &[]);
	assert_actions(
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		}),
		&[Action::Query {
			track: name("video"),
			source: 200,
		}],
	);
}

/// Under a minted identity a re-request could reach another stream, so the track ends
/// with the error instead, whether the route is a peer's or a local broadcast.
#[test]
fn a_copy_dying_under_a_minted_identity_ends_the_track() {
	for (local, closing) in [(false, false), (false, true), (true, false)] {
		let mut front = serving(
			Candidate {
				route: 1,
				local,
				carried: false,
				claim: false,
				draining: false,
			},
			100,
		);
		assert_actions(
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing,
				result: Err(Error::Stream(crate::StreamError::App(7))),
				delivered: true,
			}),
			&[Action::Abort {
				track: name("video"),
				refusal: Error::Stream(crate::StreamError::App(7)).into(),
			}],
		);
		// A returning reader is not re-spliced either.
		assert_actions(front.step(Event::Wanted { track: name("video") }), &[]);
	}
}

/// A copy that fails while a switch to another route is under way waits for it,
/// whatever its error: the route the switch leaves may be what failed, so the new
/// source continues the track rather than the old one refusing it.
#[test]
fn a_copy_failing_during_a_switch_waits_for_it() {
	for err in [
		Error::Stream(crate::StreamError::Unroutable),
		Error::from(crate::StreamError::Unroutable),
		Error::Dropped,
	] {
		let mut front = serving(remote(1), 100);
		assert_actions(
			front.step(Event::Selected {
				best: Some(remote(2)),
				serving_closing: false,
				superseded: false,
			}),
			&[Action::Request { route: 2 }],
		);
		assert_actions(
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: false,
				result: Err(err.clone()),
				delivered: true,
			}),
			&[],
		);
		let actions = front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		});
		assert!(
			actions
				.iter()
				.any(|action| matches!(action, Action::Query { track, source: 200 } if *track.name == *"video")),
			"{err}: {actions:?}"
		);
		assert!(
			!actions.iter().any(|action| matches!(action, Action::Abort { .. })),
			"{err}: {actions:?}"
		);
	}
}

/// A track still asking a source when it closes is spliced to that source's copy once
/// its info arrives, while the switch away is under way. When that copy fails, no
/// source serves to judge the identity by, so the route the switch asks does: the
/// track waits for it rather than ending.
#[test]
fn a_copy_of_a_closed_source_failing_during_a_switch_waits_for_it() {
	let mut front = querying(remote(1), 100);
	assert_actions(
		front.step(Event::SourceClosed { source: 100 }),
		&[
			Action::Detach {
				source: 100,
				drain: true,
			},
			Action::Reselect,
		],
	);
	assert_actions(
		front.step(Event::Selected {
			best: Some(remote(3)),
			serving_closing: false,
			superseded: false,
		}),
		&[Action::Request { route: 3 }],
	);
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 100,
			closing: true,
			result: Ok(info()),
		}),
		&[Action::Splice {
			track: name("video"),
			source: 100,
		}],
	);
	assert_actions(
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: true,
			result: Err(Error::Stream(crate::StreamError::Unroutable)),
			delivered: true,
		}),
		&[],
	);
	assert_actions(
		front.step(Event::Resolved {
			route: 3,
			result: Ok(300),
		}),
		&[Action::Query {
			track: name("video"),
			source: 300,
		}],
	);
}

/// A switch given up on, with the serving route the best again, leaves a track that
/// waited on it to the serving source, which a lost copy re-asks.
#[test]
fn a_switch_given_up_on_asks_the_serving_source_again() {
	let mut front = serving(remote(1), 100);
	front.step(Event::Selected {
		best: Some(remote(2)),
		serving_closing: false,
		superseded: false,
	});
	front.step(Event::TrackEnded {
		track: name("video"),
		source: 100,
		closing: false,
		result: Err(Error::Dropped),
		delivered: true,
	});
	assert_actions(
		front.step(Event::Selected {
			best: Some(remote(1)),
			serving_closing: false,
			superseded: false,
		}),
		&[Action::Query {
			track: name("video"),
			source: 100,
		}],
	);
}

/// A switch the target retracted ends with a refusal that is not standing: the serving
/// route winning the reselect still asks the track that waited on it.
#[test]
fn a_switch_refused_without_standing_asks_the_serving_source_again() {
	let mut front = serving(remote(1), 100);
	front.step(Event::Selected {
		best: Some(remote(2)),
		serving_closing: false,
		superseded: false,
	});
	assert_actions(
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Err(Error::Dropped),
			delivered: true,
		}),
		&[],
	);
	assert_actions(
		front.step(Event::Resolved {
			route: 2,
			result: Err(Refusal {
				err: Error::Stream(crate::StreamError::NotFound),
				standing: false,
			}),
		}),
		&[Action::Reselect],
	);
	assert_actions(
		front.step(Event::Selected {
			best: Some(remote(1)),
			serving_closing: false,
			superseded: false,
		}),
		&[Action::Query {
			track: name("video"),
			source: 100,
		}],
	);
}

#[test]
fn a_copy_dying_before_delivering_is_a_refusal() {
	let mut front = serving(remote(1), 100);
	assert_actions(
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Err(Error::Dropped),
			delivered: false,
		}),
		&[Action::Abort {
			track: name("video"),
			refusal: Error::Dropped.into(),
		}],
	);
}

#[test]
fn a_completed_copy_finishes_the_track() {
	let mut front = serving(remote(1), 100);
	assert_actions(
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Ok(()),
			delivered: true,
		}),
		&[Action::Finish { track: name("video") }],
	);
}

#[test]
fn incompatible_copy_is_refused() {
	// A copy of the same identity claims identical content, so every field counts, `refresh` too.
	let differing = [
		track::Info {
			max_age: Some(Duration::from_secs(1)),
			..info()
		},
		track::Info {
			compression: crate::track::Compression::Deflate,
			..info()
		},
		track::Info {
			refresh: crate::track::Refresh::default().with_ratio(4),
			..info()
		},
	];
	for other in differing {
		let mut front = serving(remote(1), 100);
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		});
		// The source it replaced keeps feeding the track (the audit's F3)...
		assert_actions(
			front.step(Event::TrackInfo {
				track: name("video"),
				source: 200,
				closing: false,
				result: Ok(other),
			}),
			&[],
		);
		// ...and the refusal stands once that runs out.
		assert_actions(
			front.step(Event::TrackEnded {
				track: name("video"),
				source: 100,
				closing: false,
				result: Err(Error::Dropped),
				delivered: true,
			}),
			&[Action::Abort {
				track: name("video"),
				refusal: Error::Stream(crate::StreamError::NotSupported).into(),
			}],
		);
	}
}

#[test]
fn unread_track_parks_then_is_forgotten_after_the_linger() {
	let mut front = serving(remote(1), 100);
	let t0 = Instant::now();
	assert_actions(
		front.step(Event::Unwanted {
			track: name("video"),
			now: t0,
		}),
		&[
			Action::Park { track: name("video") },
			Action::Arm {
				at: Some(t0.saturating_add(LINGER)),
			},
		],
	);
	// Too early: nothing released, but the deadline is armed again since the
	// driver clears it on firing.
	assert_actions(
		front.step(Event::Deadline {
			now: t0.saturating_add(LINGER / 2),
		}),
		&[Action::Arm {
			at: Some(t0.saturating_add(LINGER)),
		}],
	);
	// The driver cleared the fired deadline itself; nothing is parked, so
	// nothing re-arms.
	assert_actions(
		front.step(Event::Deadline {
			now: t0.saturating_add(LINGER),
		}),
		&[Action::Forget { track: name("video") }],
	);
	assert!(front.info.contains_key(&name("video")));
	assert_actions(front.step(Event::Forgotten { track: name("video") }), &[]);
	assert!(!front.tracks.contains_key(&name("video")));
	// Its metadata goes with it, so endless track names grow nothing.
	assert!(!front.info.contains_key(&name("video")));
}

/// A reader that looked the track up before the driver could forget it keeps
/// it: the driver feeds `Wanted` instead of `Forgotten`, and the track re-splices.
#[test]
fn a_reader_racing_the_forget_keeps_the_track() {
	let mut front = serving(remote(1), 100);
	let t0 = Instant::now();
	front.step(Event::Unwanted {
		track: name("video"),
		now: t0,
	});
	assert_actions(
		front.step(Event::Deadline {
			now: t0.saturating_add(LINGER),
		}),
		&[Action::Forget { track: name("video") }],
	);
	assert_actions(
		front.step(Event::Wanted { track: name("video") }),
		&[Action::Query {
			track: name("video"),
			source: 100,
		}],
	);
}

/// A front nobody holds stays while its track lingers, so a returning reader still
/// finds the cache, and retires once the track is forgotten.
#[test]
fn an_unread_front_retires_after_the_linger() {
	let mut front = serving(remote(1), 100);
	let t0 = Instant::now();
	front.step(Event::Unwanted {
		track: name("video"),
		now: t0,
	});
	assert_actions(front.step(Event::Unheld), &[]);
	assert_actions(
		front.step(Event::Deadline {
			now: t0.saturating_add(LINGER),
		}),
		&[Action::Forget { track: name("video") }],
	);
	assert_actions(front.step(Event::Forgotten { track: name("video") }), &[Action::Retire]);
	assert_actions(
		front.step(Event::Retired),
		&[Action::End {
			err: Error::Stream(crate::StreamError::Cancel),
		}],
	);
	assert!(front.ended());
}

/// A consumer holding the broadcast keeps a front with no track, since it may still
/// ask for one. A local source's unread track goes at once, so its front retires as
/// soon as the holder leaves.
#[test]
fn a_held_front_stays_without_tracks() {
	let mut front = serving(local(1), 100);
	front.step(Event::Unwanted {
		track: name("video"),
		now: Instant::now(),
	});
	assert_actions(front.step(Event::Forgotten { track: name("video") }), &[]);
	assert_actions(front.step(Event::Unheld), &[Action::Retire]);
}

/// A front nobody holds stays while it waits to learn a route, and retires once it asks
/// one, rather than waiting on an answer nobody will read.
#[test]
fn an_unheld_front_retires_once_it_asks() {
	let mut front = serving(local(1), 100);
	front.step(Event::Unwanted {
		track: name("video"),
		now: Instant::now(),
	});
	front.step(Event::Forgotten { track: name("video") });
	assert_actions(
		front.step(Event::SourceClosed { source: 100 }),
		&[
			Action::Detach {
				source: 100,
				drain: true,
			},
			Action::Reselect,
		],
	);
	assert_actions(front.step(Event::Unheld), &[]);
	assert_actions(
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		}),
		&[Action::Request { route: 2 }, Action::Retire],
	);

	// Still resolving its first route.
	let mut front = Front::new(LINGER);
	front.step(Event::Selected {
		best: Some(remote(1)),
		serving_closing: false,
		superseded: false,
	});
	assert_actions(front.step(Event::Unheld), &[Action::Retire]);
}

/// A request that joined before the driver could retire the front keeps it: the
/// driver feeds `Held` instead of `Retired`, and the front retires only once that
/// holder leaves too.
#[test]
fn a_request_racing_the_retire_keeps_the_front() {
	let mut front = serving(local(1), 100);
	front.step(Event::Unwanted {
		track: name("video"),
		now: Instant::now(),
	});
	front.step(Event::Forgotten { track: name("video") });
	assert_actions(front.step(Event::Unheld), &[Action::Retire]);
	assert_actions(front.step(Event::Held), &[]);
	assert!(!front.ended());
	assert_actions(front.step(Event::Unheld), &[Action::Retire]);
	assert_actions(
		front.step(Event::Retired),
		&[Action::End {
			err: Error::Stream(crate::StreamError::Cancel),
		}],
	);
}

/// A finished track stays for readers still draining it and for the linger
/// after the last one, and is then forgotten. A replacement source reroutes it for the
/// reads still holding it, without touching the linger.
#[test]
fn a_finished_track_lingers_then_is_forgotten() {
	let mut front = serving(remote(1), 100);
	assert_actions(
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Ok(()),
			delivered: true,
		}),
		&[Action::Finish { track: name("video") }],
	);
	let t0 = Instant::now();
	assert_actions(
		front.step(Event::Unwanted {
			track: name("video"),
			now: t0,
		}),
		&[Action::Arm {
			at: Some(t0.saturating_add(LINGER)),
		}],
	);
	// A returning reader reads what it holds: no query, and the linger waits.
	assert_actions(
		front.step(Event::Wanted { track: name("video") }),
		&[Action::Arm { at: None }],
	);
	// A replacement source asks for its copy, and splices the answer, for a group still
	// read on the track. Nothing ends or lingers again.
	front.step(Event::Selected {
		best: Some(remote(2)),
		serving_closing: false,
		superseded: false,
	});
	assert_actions(
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		}),
		&[
			Action::Detach {
				source: 100,
				drain: false,
			},
			Action::Reroute {
				track: name("video"),
				source: 200,
			},
		],
	);
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 200,
			closing: false,
			result: Ok(info()),
		}),
		&[Action::Splice {
			track: name("video"),
			source: 200,
		}],
	);
	assert_actions(
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 200,
			closing: false,
			result: Ok(()),
			delivered: false,
		}),
		&[],
	);
	let t1 = t0.saturating_add(LINGER);
	front.step(Event::Unwanted {
		track: name("video"),
		now: t1,
	});
	assert_actions(
		front.step(Event::Deadline {
			now: t1.saturating_add(LINGER),
		}),
		&[Action::Forget { track: name("video") }],
	);
	front.step(Event::Forgotten { track: name("video") });
	assert!(!front.tracks.contains_key(&name("video")));
}

/// A rerouted copy of a finished track joins its reads only from the serving source and
/// with the track's metadata. A lost route is asked again once the table moves. That
/// source refusing it, other than closing or losing the route, concludes the track:
/// nothing is rerouted again. A parked one keeps its linger either way.
#[test]
fn a_finished_track_splices_only_a_matching_copy_from_the_serving_source() {
	for refusal in [
		None,
		Some(Ok(track::Info::default())),
		Some(Err(Error::Stream(crate::StreamError::NotFound))),
	] {
		let mut front = serving(remote(1), 100);
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Ok(()),
			delivered: true,
		});
		let t0 = Instant::now();
		front.step(Event::Unwanted {
			track: name("video"),
			now: t0,
		});
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		});
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		});
		let answer = |source, closing, result: Result<track::Info, Error>| Event::TrackInfo {
			track: name("video"),
			source,
			closing,
			result: result.map_err(track::Refusal::from),
		};

		// From a source the front no longer serves from, a closing one's refusal, or a
		// lost route's.
		assert_actions(front.step(answer(100, false, Ok(info()))), &[]);
		assert_actions(
			front.step(answer(200, true, Err(Error::Stream(crate::StreamError::NotFound)))),
			&[],
		);
		assert_actions(
			front.step(answer(200, false, Err(Error::Stream(crate::StreamError::Unroutable)))),
			&[],
		);
		// The lost route is asked again once the table moves, and only then.
		let moved = || Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		};
		assert_actions(
			front.step(moved()),
			&[Action::Reroute {
				track: name("video"),
				source: 200,
			}],
		);
		assert_actions(front.step(moved()), &[]);
		match refusal {
			// Other metadata, or a refusal.
			Some(result) => {
				assert_actions(
					front.step(answer(200, false, result)),
					&[Action::Conclude { track: name("video") }],
				);
				assert_actions(front.step(answer(200, false, Ok(info()))), &[]);
				front.step(Event::Selected {
					best: Some(remote(1)),
					serving_closing: false,
					superseded: false,
				});
				assert_actions(
					front.step(Event::Resolved {
						route: 1,
						result: Ok(300),
					}),
					&[Action::Detach {
						source: 200,
						drain: false,
					}],
				);
			}
			None => assert_actions(
				front.step(answer(200, false, Ok(info()))),
				&[Action::Splice {
					track: name("video"),
					source: 200,
				}],
			),
		}
		assert_index_matches_scan(&front);
		assert_eq!(front.next_deadline(), Some(t0.saturating_add(LINGER)));
	}
}

/// A local route has no stale view to wait out: its unroutable answer for a finished
/// track's rerouted copy concludes the track, as any other refusal does.
#[test]
fn a_local_routes_unroutable_answer_concludes_a_finished_track() {
	let mut front = serving(remote(1), 100);
	front.step(Event::TrackEnded {
		track: name("video"),
		source: 100,
		closing: false,
		result: Ok(()),
		delivered: true,
	});
	front.step(Event::Selected {
		best: Some(local(2)),
		serving_closing: false,
		superseded: false,
	});
	front.step(Event::Resolved {
		route: 2,
		result: Ok(200),
	});
	assert_actions(
		front.step(Event::TrackInfo {
			track: name("video"),
			source: 200,
			closing: false,
			result: Err(Error::Stream(crate::StreamError::Unroutable).into()),
		}),
		&[Action::Conclude { track: name("video") }],
	);
}

/// An aborted track lingers the same way rather than staying for the life of
/// the front.
#[test]
fn an_aborted_track_lingers_then_is_forgotten() {
	let mut front = serving(remote(1), 100);
	front.step(Event::TrackEnded {
		track: name("video"),
		source: 100,
		closing: false,
		result: Err(Error::Dropped),
		delivered: false,
	});
	let t0 = Instant::now();
	assert_actions(
		front.step(Event::Unwanted {
			track: name("video"),
			now: t0,
		}),
		&[Action::Arm {
			at: Some(t0.saturating_add(LINGER)),
		}],
	);
	assert_actions(
		front.step(Event::Deadline {
			now: t0.saturating_add(LINGER),
		}),
		&[Action::Forget { track: name("video") }],
	);
	front.step(Event::Forgotten { track: name("video") });
	assert!(!front.tracks.contains_key(&name("video")));
}

/// A local source keeps its own cache, so an unread track is forgotten at once.
#[test]
fn an_unread_local_track_is_forgotten_at_once() {
	let mut front = serving(local(1), 100);
	assert_actions(
		front.step(Event::Unwanted {
			track: name("video"),
			now: Instant::now(),
		}),
		&[Action::Forget { track: name("video") }],
	);
}

#[test]
fn a_returning_reader_cancels_the_linger() {
	let mut front = serving(remote(1), 100);
	let t0 = Instant::now();
	front.step(Event::Unwanted {
		track: name("video"),
		now: t0,
	});
	assert_actions(
		front.step(Event::Wanted { track: name("video") }),
		&[
			Action::Query {
				track: name("video"),
				source: 100,
			},
			Action::Arm { at: None },
		],
	);
}

#[test]
fn returning_reader_preserves_other_tracks_deadlines() {
	let mut front = serving(remote(1), 100);
	let now = Instant::now();
	front.step(Event::Unwanted {
		track: name("video"),
		now,
	});
	front.step(Event::TrackAssigned {
		track: name("audio"),
		now: now.saturating_add(LINGER / 2),
	});
	assert_actions(
		front.step(Event::Wanted { track: name("video") }),
		&[
			Action::Query {
				track: name("video"),
				source: 100,
			},
			Action::Arm {
				at: Some(now.saturating_add(LINGER).saturating_add(LINGER / 2)),
			},
		],
	);
	assert_actions(
		front.step(Event::Deadline {
			now: now.saturating_add(LINGER).saturating_add(LINGER / 2),
		}),
		&[Action::Forget { track: name("audio") }],
	);
	assert_actions(front.step(Event::Forgotten { track: name("audio") }), &[]);
	assert!(front.tracks.contains_key(&name("video")));
}

/// A track whose reader left before the front saw it is never spliced, and is
/// forgotten after the linger rather than kept as a stub.
#[test]
fn unread_track_is_never_spliced() {
	let mut front = serving(remote(1), 100);
	let t0 = Instant::now();
	front.step(Event::TrackAssigned {
		track: name("audio"),
		now: t0,
	});
	assert_eq!(front.tracks[&name("audio")].state, TrackState::Parked { since: t0 });
	assert_actions(
		front.step(Event::Deadline {
			now: t0.saturating_add(LINGER),
		}),
		&[Action::Forget { track: name("audio") }],
	);
}

/// A newer publisher at the path takes over, local or not, and closing or not: the
/// path is the same broadcast.
#[test]
fn a_newcomer_takes_over_the_incumbent() {
	for closing in [false, true] {
		let mut front = serving(local(1), 100);
		assert_actions(
			front.step(Event::Selected {
				best: Some(remote(2)),
				serving_closing: closing,
				superseded: false,
			}),
			&[Action::Request { route: 2 }],
		);
	}
}

/// The serving source ending resumes through whatever else serves the path.
#[test]
fn the_incumbent_ending_resumes_elsewhere() {
	let mut front = serving(local(1), 100);
	assert_actions(
		front.step(Event::SourceClosed { source: 100 }),
		&[
			Action::Detach {
				source: 100,
				drain: true,
			},
			Action::Reselect,
		],
	);
	assert_actions(
		front.step(Event::Selected {
			best: Some(remote(2)),
			serving_closing: false,
			superseded: false,
		}),
		&[Action::Request { route: 2 }],
	);
}

#[test]
fn teardown_ends_everything() {
	let mut front = serving(remote(1), 100);
	assert_actions(front.step(Event::Closed), &[Action::End { err: Error::Closed }]);
}

#[test]
fn deadline_index_matches_scan_across_track_transitions() {
	use rand::{RngExt, SeedableRng};

	let mut rng = rand::rngs::StdRng::seed_from_u64(0x66726f6e74);
	let mut front = serving(remote(1), 100);
	let mut now = Instant::now();
	for _ in 0..4096 {
		let track = name(&format!("track-{}", rng.random_range(0..32)));
		let event = if !front.tracks.contains_key(&track) {
			Event::TrackAssigned { track, now }
		} else {
			match rng.random_range(0..4) {
				0 => Event::Wanted { track },
				1 => Event::Unwanted { track, now },
				2 => {
					now = now.saturating_add(LINGER / 4);
					Event::Deadline { now }
				}
				_ => Event::TrackInfo {
					track,
					source: 100,
					closing: false,
					result: Ok(info()),
				},
			}
		};
		for action in front.step(event) {
			if let Action::Forget { track } = action {
				front.step(Event::Forgotten { track });
			}
		}
		assert_index_matches_scan(&front);
	}
}

/// Every key of events up to a small depth, over a small alphabet,
/// checked against the invariants the driver relies on.
#[test]
fn bounded_keys_hold_the_invariants() {
	let t0 = Instant::now();
	let alphabet: Vec<Event> = vec![
		Event::Selected {
			best: Some(remote(1)),
			serving_closing: false,
			superseded: false,
		},
		// A claim, which its source closing leaves excluded but waited on.
		Event::Selected {
			best: Some(claim(2)),
			serving_closing: false,
			superseded: false,
		},
		Event::Selected {
			best: None,
			serving_closing: false,
			superseded: false,
		},
		Event::Resolved {
			route: 1,
			result: Ok(100),
		},
		Event::Resolved {
			route: 2,
			result: Ok(200),
		},
		Event::Resolved {
			route: 2,
			result: Err(Refusal {
				err: Error::Stream(crate::StreamError::NotFound),
				standing: true,
			}),
		},
		Event::SourceClosed { source: 100 },
		Event::SourceClosed { source: 200 },
		Event::TrackAssigned {
			track: name("v"),
			now: t0,
		},
		Event::Wanted { track: name("v") },
		Event::Unwanted {
			track: name("v"),
			now: t0,
		},
		Event::TrackInfo {
			track: name("v"),
			source: 100,
			closing: false,
			result: Ok(info()),
		},
		Event::TrackInfo {
			track: name("v"),
			source: 100,
			closing: false,
			result: Err(Error::Stream(crate::StreamError::NotFound).into()),
		},
		Event::TrackEnded {
			track: name("v"),
			source: 100,
			closing: false,
			result: Err(Error::Dropped),
			delivered: false,
		},
		Event::Deadline {
			now: t0.saturating_add(LINGER),
		},
		Event::Forgotten { track: name("v") },
		Event::Unheld,
		Event::Held,
	];

	fn walk(front: &Front, alphabet: &[Event], depth: usize, keys: &mut usize) {
		// Rendered only when an event needs it: formatting dominates the walk.
		let mut before = None;
		for event in alphabet {
			// Ids are minted once per resolution, so a source can never resolve
			// while it is already serving; the alphabet reuses ids for brevity.
			if let Event::Resolved { result: Ok(source), .. } = event
				&& front.serving.map(|(serving, _)| serving) == Some(*source)
			{
				continue;
			}
			let mut next = front.clone();
			let actions = next.step(event.clone());
			*keys += 1;

			// Route-wide events skip the index update, so they must leave parked tracks alone.
			assert_index_matches_scan(&next);

			// An event that changes nothing produces nothing, except letting
			// go of a source the front never took.
			if !actions.iter().all(|action| matches!(action, Action::Detach { .. })) {
				// The cheap fields settle most events; the rest compare as rendered.
				let flags = |f: &Front| {
					(
						f.serving,
						f.serving_closing,
						f.upstream,
						f.resolved,
						f.armed,
						f.held,
						f.retiring,
						f.ended,
					)
				};
				let moved = flags(&next) != flags(front)
					|| next.parked != front.parked
					|| next.excluded != front.excluded
					|| next.tracks.len() != front.tracks.len();
				if !moved {
					let before = before.get_or_insert_with(|| format!("{front:?}"));
					assert_ne!(
						&format!("{next:?}"),
						before,
						"no-op event {event:?} produced {actions:?}"
					);
				}
			}
			// Nothing after the end.
			if front.ended() {
				assert!(actions.is_empty());
			}
			// A source is only ever asked for a track it has not refused.
			for action in &actions {
				if let Action::Query { track, source } = action {
					assert!(!next.tracks[track].refused.contains(source));
				}
			}
			// At most one takeover per track per event.
			let splices = actions
				.iter()
				.filter(|action| matches!(action, Action::Splice { .. }))
				.count();
			assert!(splices <= 1);
			// A Detach names a source the front no longer serves from.
			for action in &actions {
				if let Action::Detach { source, .. } = action {
					assert_ne!(next.serving.map(|(s, _)| s), Some(*source));
				}
			}
			// A retire is asked only of an idle front, and once until answered.
			if actions.iter().any(|action| matches!(action, Action::Retire)) {
				assert!(next.idle() && !front.retiring, "retired a front in use: {next:?}");
			}
			if depth > 1 {
				walk(&next, alphabet, depth - 1, keys);
			}
		}
	}

	let mut keys = 0;
	walk(&Front::new(LINGER), &alphabet, 5, &mut keys);
	assert!(keys > 100_000);
}

/// The newcomer refused the track, so it stays on the source the newcomer replaced.
/// A third source still asks for it: every copy the front holds is older than it.
#[test]
fn a_new_source_queries_a_track_draining_an_older_one() {
	let mut front = serving(remote(1), 100);
	front.step(Event::Selected {
		best: Some(remote(2)),
		serving_closing: false,
		superseded: false,
	});
	front.step(Event::Resolved {
		route: 2,
		result: Ok(200),
	});
	front.step(Event::TrackInfo {
		track: name("video"),
		source: 200,
		closing: false,
		result: Err(Error::Stream(crate::StreamError::NotFound).into()),
	});
	front.step(Event::Selected {
		best: Some(remote(3)),
		serving_closing: false,
		superseded: false,
	});
	assert_actions(
		front.step(Event::Resolved {
			route: 3,
			result: Ok(300),
		}),
		&[
			Action::Detach {
				source: 200,
				drain: false,
			},
			Action::Query {
				track: name("video"),
				source: 300,
			},
		],
	);
}

/// The newcomer refused the track, so it drained the incumbent's copy. Going unread
/// parks the track and drops that copy, so a later refusal cannot put the track back
/// on a copy nothing feeds any more.
#[test]
fn an_unread_track_lets_go_of_the_copy_it_drains() {
	let mut front = serving(remote(1), 100);
	front.step(Event::Selected {
		best: Some(remote(2)),
		serving_closing: false,
		superseded: false,
	});
	front.step(Event::Resolved {
		route: 2,
		result: Ok(200),
	});
	front.step(Event::TrackInfo {
		track: name("video"),
		source: 200,
		closing: false,
		result: Err(Error::Stream(crate::StreamError::NotFound).into()),
	});
	let t0 = Instant::now();
	assert_actions(
		front.step(Event::Unwanted {
			track: name("video"),
			now: t0,
		}),
		&[
			Action::Park { track: name("video") },
			Action::Arm {
				at: Some(t0.saturating_add(LINGER)),
			},
		],
	);
	front.step(Event::Selected {
		best: Some(remote(3)),
		serving_closing: false,
		superseded: false,
	});
	front.step(Event::Resolved {
		route: 3,
		result: Ok(300),
	});
	front.step(Event::Wanted { track: name("video") });
	let actions = front.step(Event::TrackInfo {
		track: name("video"),
		source: 300,
		closing: false,
		result: Err(Error::Stream(crate::StreamError::NotFound).into()),
	});
	assert_ne!(
		front.tracks[&name("video")].state,
		TrackState::Spliced { source: 100 },
		"spliced to a copy the park dropped; actions {actions:?}"
	);
}

/// A track draining the incumbent while the newcomer's answer is pending goes unread:
/// the copy it drains is parked at once, like any unread track's.
#[test]
fn a_draining_track_parks_its_copy_when_unread() {
	let mut front = serving(remote(1), 100);
	front.step(Event::Selected {
		best: Some(remote(2)),
		serving_closing: false,
		superseded: false,
	});
	front.step(Event::Resolved {
		route: 2,
		result: Ok(200),
	});
	let t0 = Instant::now();
	assert_actions(
		front.step(Event::Unwanted {
			track: name("video"),
			now: t0,
		}),
		&[
			Action::Park { track: name("video") },
			Action::Arm {
				at: Some(t0.saturating_add(LINGER)),
			},
		],
	);
}

/// A front that served ends `Unroutable` when its route leaves, after a challenger
/// that never took over was refused.
#[test]
fn a_front_that_served_ends_unroutable() {
	let mut front = serving(remote(1), 100);
	front.step(Event::Selected {
		best: Some(remote(2)),
		serving_closing: false,
		superseded: false,
	});
	front.step(Event::Resolved {
		route: 2,
		result: Err(Refusal {
			err: Error::Stream(crate::StreamError::Unroutable),
			standing: false,
		}),
	});
	front.step(Event::Selected {
		best: Some(remote(1)),
		serving_closing: false,
		superseded: false,
	});
	assert_actions(
		front.step(Event::Selected {
			best: None,
			serving_closing: false,
			superseded: false,
		}),
		&[Action::End {
			err: Error::Stream(crate::StreamError::Unroutable),
		}],
	);
}

/// The serving source closed and the front reselected, but the pump still reads the
/// closed source's copy. That copy ending cleanly ends the track: every source of
/// the front serves one broadcast.
#[test]
fn a_closed_sources_clean_end_finishes_the_track() {
	let mut front = serving(remote(1), 100);
	front.step(Event::SourceClosed { source: 100 });
	front.step(Event::Selected {
		best: Some(remote(2)),
		serving_closing: false,
		superseded: false,
	});
	assert_actions(
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Ok(()),
			delivered: true,
		}),
		&[Action::Finish { track: name("video") }],
	);
}

/// A draining copy ending cleanly while the serving source's query is in flight finishes
/// the track, and asks that source again: finishing lets go of the query, and a group
/// read still holding the track continues from the serving source's copy.
#[test]
fn a_drained_clean_end_reroutes_to_the_serving_source() {
	let mut front = serving(remote(1), 100);
	front.step(Event::SourceClosed { source: 100 });
	front.step(Event::Selected {
		best: Some(remote(2)),
		serving_closing: false,
		superseded: false,
	});
	assert_actions(
		front.step(Event::Resolved {
			route: 2,
			result: Ok(200),
		}),
		&[Action::Query {
			track: name("video"),
			source: 200,
		}],
	);
	assert_actions(
		front.step(Event::TrackEnded {
			track: name("video"),
			source: 100,
			closing: false,
			result: Ok(()),
			delivered: true,
		}),
		&[
			Action::Finish { track: name("video") },
			Action::Reroute {
				track: name("video"),
				source: 200,
			},
		],
	);
}
