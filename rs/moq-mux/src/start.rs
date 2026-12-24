//! Where a group starts on a timed track: its first frame's timestamp in the track's timescale.
//!
//! Starts strictly increase, so a group has to start after every group the track holds.

/// The start of a group whose first frame is at `timestamp`, its timescale, and the newest start
/// on `track` when one is held: `timestamp` in the track's timescale. Refused with
/// [`TimestampMismatch`](moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch)) on a scale-less track or past the
/// timescale's range.
fn of(
	track: &moq_net::track::Producer,
	timestamp: moq_net::Timestamp,
) -> crate::Result<(moq_net::Timestamp, moq_net::Timescale, Option<u64>)> {
	let start = track.info().rescale(timestamp)?;
	let scale = start
		.scale()
		.ok_or(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))?;
	Ok((start, scale, track.largest().map(|largest| largest.group)))
}

/// The start of a group stamped at `timestamp` on `track`, and the timestamp to stamp its first
/// frame with: `timestamp` in the track's timescale, or one unit past the newest start when it
/// doesn't pass that.
///
/// For writes stamped from a clock rather than media, such as a catalog or a table revision, which
/// can land twice in one unit of the track's timescale: the later one is stamped a unit later
/// rather than refused.
pub(crate) fn next(
	track: &moq_net::track::Producer,
	timestamp: moq_net::Timestamp,
) -> crate::Result<(u64, moq_net::Timestamp)> {
	match of(track, timestamp)? {
		(start, scale, Some(newest)) if start.value() <= newest => {
			let bumped = newest
				.checked_add(1)
				.ok_or(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))?;
			let at = moq_net::Timestamp::new(bumped, scale)
				.map_err(|_| moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))?;
			Ok((bumped, at))
		}
		(start, _, _) => Ok((start.value(), timestamp)),
	}
}

/// Like [`next`], also moving strictly past `frame` and at or past `ended`, so a clock reading
/// behind media written ahead of it still opens a new group rather than landing inside the newest.
pub(crate) fn next_after(
	track: &moq_net::track::Producer,
	timestamp: moq_net::Timestamp,
	frame: Option<moq_net::Timestamp>,
	ended: Option<moq_net::Timestamp>,
) -> crate::Result<(u64, moq_net::Timestamp)> {
	let (start, scale, _) = of(track, timestamp)?;
	let floor = floor(track, frame, ended)?;
	if start.value() < floor {
		let at = moq_net::Timestamp::new(floor, scale)
			.map_err(|_| moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))?;
		return next(track, at);
	}
	next(track, timestamp)
}

/// Place a resumed keyframe past the latest frame and marker, and at or past
/// the last declared end. Refuse a rewind below the newest start.
pub(crate) fn resume(
	track: &moq_net::track::Producer,
	timestamp: moq_net::Timestamp,
	frame: Option<moq_net::Timestamp>,
	ended: Option<moq_net::Timestamp>,
) -> crate::Result<(u64, moq_net::Timestamp)> {
	let (start, scale, newest) = of(track, timestamp)?;
	if let Some(newest) = newest
		&& start.value() < newest
	{
		let floor = moq_net::Timestamp::new(newest, scale).unwrap_or(start);
		return Err(crate::container::TimestampRewind { timestamp, floor }.into());
	}
	next_after(track, timestamp, frame, ended)
}

/// The first tick strictly past the newest frame and at or past the last declared end.
fn floor(
	track: &moq_net::track::Producer,
	frame: Option<moq_net::Timestamp>,
	ended: Option<moq_net::Timestamp>,
) -> crate::Result<u64> {
	let end = ended.map_or(0, |end| end.value());
	let Some(frame) = frame else { return Ok(end) };
	let next = key(track, frame)?
		.checked_add(1)
		.ok_or(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))?;
	Ok(next.max(end))
}

/// Place a discontinuity just before the live edge where space permits.
pub(crate) fn before(
	track: &moq_net::track::Producer,
	edge: moq_net::Timestamp,
	newest: Option<moq_net::Timestamp>,
	ended: Option<moq_net::Timestamp>,
) -> crate::Result<moq_net::Timestamp> {
	let (start, scale, _) = of(track, edge)?;
	let at = start.value().saturating_sub(1).max(floor(track, newest, ended)?);
	let at = moq_net::Timestamp::new(at, scale)
		.map_err(|_| moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))?;
	Ok(next(track, at)?.1)
}

/// The start of a group whose first frame is at `timestamp` on `track`: `timestamp` in the track's
/// timescale, or `None` when that doesn't pass the newest start, such as a keyframe repeating the
/// last one's timestamp.
///
/// For groups keyed by media, whose timestamps a publisher can't move.
pub(crate) fn opens(track: &moq_net::track::Producer, timestamp: moq_net::Timestamp) -> crate::Result<Option<u64>> {
	let (start, _, newest) = of(track, timestamp)?;
	Ok(newest
		.is_none_or(|newest| start.value() > newest)
		.then_some(start.value()))
}

/// The key of a group starting at `timestamp` on `track`: `timestamp` in the track's timescale.
pub(crate) fn key(track: &moq_net::track::Producer, timestamp: moq_net::Timestamp) -> crate::Result<u64> {
	Ok(of(track, timestamp)?.0.value())
}

/// [`opens`], refusing a start that doesn't pass the newest with
/// [`TimestampRewind`](crate::container::TimestampRewind).
pub(crate) fn after(track: &moq_net::track::Producer, timestamp: moq_net::Timestamp) -> crate::Result<u64> {
	match of(track, timestamp)? {
		(start, scale, Some(newest)) if start.value() <= newest => {
			let floor = moq_net::Timestamp::new(newest, scale).unwrap_or(start);
			Err(crate::container::TimestampRewind { timestamp, floor }.into())
		}
		(start, _, _) => Ok(start.value()),
	}
}

/// Where a group ends whole on `track` when its content stops at `timestamp`: `timestamp` in the
/// track's timescale, or `None` when that doesn't pass `start` or won't convert.
pub(crate) fn end(
	track: &moq_net::track::Producer,
	start: u64,
	timestamp: moq_net::Timestamp,
) -> Option<moq_net::Timestamp> {
	let end = track.info().rescale(timestamp).ok()?;
	// A scale-less track's key is no time.
	end.scale()?;
	(end.value() > start).then_some(end)
}
