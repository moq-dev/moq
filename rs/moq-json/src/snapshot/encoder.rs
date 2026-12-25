//! The track-free half of snapshot publishing: values in, frame payloads out.

use std::cell::RefCell;
use std::marker::PhantomData;
use std::sync::OnceLock;

use bytes::Bytes;
use serde::Serialize;
use serde_json::Value;

use crate::Result;

/// Maximum frames (snapshot + deltas) in a single group before a new snapshot is forced.
///
/// Kept well below moq-net's per-group frame cap so a late joiner can always read the snapshot
/// at frame 0 before the group is evicted.
pub(super) const MAX_DELTA_FRAMES: usize = 256;

/// What an [`Encoder`] keeps of the value it last emitted.
///
/// A delta is a diff against the previous value, so one has to be parsed to diff against
/// whenever deltas are possible. With [`Config::deltas`] off none ever are, and the only question
/// an update asks of the baseline is whether the value changed at all, which the encoded
/// bytes answer directly. The parse is deferred in that case, and a value that is only ever
/// published never pays for one.
enum Baseline {
	/// Deltas are possible, so the baseline is kept parsed and ready to diff against.
	Parsed(Value),

	/// Deltas are disabled. The emitted bytes (shared with the frame payload) stand in for the
	/// value, parsed only if a caller reads it back.
	Encoded {
		bytes: Bytes,
		parsed: OnceLock<Option<Value>>,
	},
}

impl Baseline {
	/// The baseline as a parsed value, parsing the encoded bytes on first use.
	fn value(&self) -> Option<&Value> {
		match self {
			Self::Parsed(value) => Some(value),
			// Serialized by us, so this parses unless the caller's `Serialize` emitted
			// something `serde_json` will not read back.
			Self::Encoded { bytes, parsed } => parsed.get_or_init(|| serde_json::from_slice(bytes).ok()).as_ref(),
		}
	}
}

/// Codec options for an [`Encoder`], and so for the [`Producer`](super::Producer) wrapping one.
///
/// Build from [`Default`] and override fields (the struct is `#[non_exhaustive]`, so new
/// options stay additive), or chain [`with_deltas`](Self::with_deltas).
///
/// How long a group runs is not a codec option: a group grows until a joiner wants a fresh one,
/// judged by the track's [`refresh`](moq_net::track::Info::refresh) ratio, or until it reaches
/// the frame or byte cap.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Config {
	/// Whether changes ride as merge-patch deltas in the open group.
	///
	/// `false` makes every change its own single-frame snapshot group, identical on the wire to a
	/// plain "one JSON blob per group" track, so refresh never applies.
	///
	/// Defaults to `true`.
	pub deltas: bool,

	/// The most bytes a group may hold, snapshot and deltas together.
	///
	/// A delta that would pass it rolls a fresh snapshot instead, and a snapshot past it is refused
	/// with [`FrameTooLarge`](moq_net::Error::Stream(moq_net::StreamError::FrameTooLarge)). Lowering it lets a test reach the limit
	/// without megabytes of JSON; a value above 32 MiB, what moq-net's group cache holds, is clamped
	/// to it.
	///
	/// Defaults to 32 MiB.
	pub max_group_bytes: u64,
}

impl Config {
	/// Set [`deltas`](Self::deltas) (a builder, since the struct is `#[non_exhaustive]`).
	pub fn with_deltas(mut self, deltas: bool) -> Self {
		self.deltas = deltas;
		self
	}

	/// Set [`max_group_bytes`](Self::max_group_bytes).
	pub fn with_max_group_bytes(mut self, max_group_bytes: u64) -> Self {
		self.max_group_bytes = max_group_bytes;
		self
	}
}

impl Default for Config {
	fn default() -> Self {
		Self {
			deltas: true,
			max_group_bytes: crate::MAX_GROUP_BYTES,
		}
	}
}

/// One encoded frame, and the group boundary it implies.
#[derive(Clone, Debug)]
pub struct Encoded {
	/// The frame payload: a full JSON snapshot or a merge patch.
	pub payload: Bytes,

	/// Whether this frame is a full snapshot, which must open a new group.
	///
	/// `true` means the caller writes it as the first frame of a fresh group; `false` means it is a
	/// merge patch that must be appended to the group the last snapshot opened. Mapping straight onto
	/// [`moq_mux::container::Frame::keyframe`] is the point of the name.
	///
	/// The encoder decides this for an [`update`](Encoder::update): a value that sets a field to JSON
	/// null, or whose root isn't an object, cannot be expressed as a merge patch at all, and the
	/// group's frame and byte caps force a snapshot independently of what the caller wanted. A caller
	/// asks for one with [`snapshot`](Encoder::snapshot).
	///
	/// [`moq_mux::container::Frame::keyframe`]: https://docs.rs/moq-mux/latest/moq_mux/container/struct.Frame.html
	pub keyframe: bool,
}

/// An encoded frame the caller has not yet acknowledged writing.
///
/// Returned by [`Encoder::update`]. Read [`payload`](Encoded::payload) and
/// [`keyframe`](Encoded::keyframe) through the [`Deref`](std::ops::Deref) to [`Encoded`], write the
/// frame, then [`commit`](Self::commit).
///
/// The frame's value is staged until commit, so dropping it uncommitted leaves
/// [`Encoder::value`] at the last value that reached the wire, and [`Encoder::reset`]s so the next
/// frame is a fresh snapshot rather than a delta against a group no consumer received. The group
/// state is a recovery, not a rollback: a consumer may hold a group the dropped frame was meant
/// for, so a snapshot is the only sound way back. Forgetting to commit
/// a frame that *was* written therefore costs one redundant snapshot and leaves the value a step
/// behind, but never corrupts the stream.
#[must_use = "the frame must be written and committed, or dropped to resynchronize the encoder"]
pub struct Pending<'a, T> {
	encoder: &'a mut Encoder<T>,
	encoded: Encoded,
	edit: Option<Edit>,
}

/// The baseline change staged behind a [`Pending`] frame.
enum Edit {
	/// A snapshot replaces the baseline.
	Snapshot(Baseline),
	/// This merge patch folds into the baseline, whether it rode as a delta or was diffed before
	/// the group's caps rolled the value into a snapshot instead.
	Patch(Bytes),
	/// A snapshot restating the baseline as it is, which changes nothing.
	Restate,
}

impl<T> Pending<'_, T> {
	/// Acknowledge that the frame reached the wire, applying its value to the baseline.
	///
	/// Only call this once the write has actually succeeded. Committing a frame that failed to write
	/// is the one thing that corrupts the stream.
	pub fn commit(mut self) {
		let edit = self.edit.take().expect("pending edit");
		self.encoder.commit(edit);
	}
}

impl<T> std::ops::Deref for Pending<'_, T> {
	type Target = Encoded;

	fn deref(&self) -> &Encoded {
		&self.encoded
	}
}

impl<T> Drop for Pending<'_, T> {
	fn drop(&mut self) {
		if self.edit.is_some() {
			self.encoder.reset();
		}
	}
}

/// Encodes a JSON value into frame payloads, choosing snapshots and deltas automatically.
///
/// The track-free core of [`Producer`](super::Producer): it decides *what bytes go in a frame* and
/// *where the group boundaries fall*, and leaves writing them to the caller. Reach for it when
/// something else already owns the track, for example a
/// [`moq_mux::container::Producer`](https://docs.rs/moq-mux/latest/moq_mux/container/struct.Producer.html)
/// that is also managing a timeline and a catalog estimate:
///
/// ```ignore
/// if let Some(frame) = encoder.update(&value)? {
///     container.write(
///         moq_mux::container::Frame::new(timestamp, frame.payload.clone()).with_keyframe(frame.keyframe),
///     )?; // an early return here drops `frame`, resetting the encoder
///     frame.commit();
/// }
/// ```
///
/// Frames must reach the wire in the order they were encoded, and a frame with
/// [`keyframe`](Encoded::keyframe) set must open a new group: the merge patches depend on it. [`update`](Self::update) hands back a [`Pending`]
/// rather than a bare [`Encoded`] so a frame that never reaches the wire can't silently desync the
/// encoder: dropping it uncommitted [`reset`](Self::reset)s, and the next value is encoded as a
/// fresh snapshot. Committing a frame you failed to write is the one way to corrupt the stream.
///
/// If the caller cuts a group for its own reasons (a `cut`, `seek`, or discontinuity), call
/// [`reset`](Self::reset) directly so the next value opens the new group with a snapshot. To open
/// one right away, such as when a joiner wants a fresh group (see
/// [`Demand::wanted`](moq_net::track::Demand::wanted)), call [`snapshot`](Self::snapshot).
pub struct Encoder<T> {
	config: Config,

	/// The last committed value, the baseline every delta is diffed against. `None` until the first
	/// snapshot commits, which is what makes that first [`update`](Self::update) a keyframe.
	last: Option<Baseline>,

	/// Reused key buffers for comparing unchanged fields without per-update allocations, and the
	/// memoized root entries that let an unchanged entry skip the baseline walk.
	scratch: RefCell<crate::diff::Scratch>,

	/// Bytes charged to the current group, snapshot included.
	group_bytes: u64,

	/// Frames emitted into the current group, snapshot included.
	group_frames: usize,

	/// [`Config::max_group_bytes`], clamped to moq-net's cache limit.
	max_group_bytes: u64,

	/// Whether the next frame has to be a full snapshot, because a frame was lost or the caller cut
	/// the group. Kept separate from [`last`](Self::last) so a resync doesn't erase the value: that
	/// field is also what [`Producer::modify`](super::Producer::modify) seeds an edit from, and dropping
	/// it there would publish a document with every other field missing.
	resync: bool,

	_marker: PhantomData<fn(T)>,
}

impl<T> Encoder<T> {
	/// Create an encoder with a cold baseline, so the first [`update`](Self::update) is a snapshot.
	pub fn new(config: Config) -> Self {
		Self {
			max_group_bytes: config.max_group_bytes.min(crate::MAX_GROUP_BYTES),
			config,
			last: None,
			scratch: RefCell::new(crate::diff::Scratch::memoized()),
			group_bytes: 0,
			group_frames: 0,
			resync: false,
			_marker: PhantomData,
		}
	}

	/// The last committed value, or `None` before the first snapshot commits.
	///
	/// This is the baseline the next delta is diffed against, which is what a caller editing the
	/// value in place needs to start from. A frame dropped uncommitted never reached the wire, so its
	/// value never lands here.
	///
	/// With deltas disabled the baseline is held as the encoded bytes, so the first call parses
	/// them; the result is cached, and callers that never read the value never pay for it.
	pub fn value(&self) -> Option<&Value> {
		self.last.as_ref()?.value()
	}

	/// Force the next [`update`](Self::update) to emit a full snapshot, even for an unchanged value.
	///
	/// Call this whenever the caller closes the current group behind the encoder's back (a
	/// `cut`, a `seek`, a discontinuity). Without it the next value may be encoded as a delta
	/// against a baseline that the new group doesn't carry.
	///
	/// [`value`](Self::value) survives: the snapshot republishes it in full anyway, and it is what a
	/// caller editing in place starts from.
	pub fn reset(&mut self) {
		self.group_bytes = 0;
		self.group_frames = 0;
		self.resync = true;
	}

	/// Restate the last committed value as a full snapshot, which must open a new group.
	///
	/// For a caller that opens groups itself: call it when a joiner wants a fresh group, such as when
	/// [`Demand::wanted`](moq_net::track::Demand::wanted) passes the largest group written. The new
	/// group restates the value without the deltas before it, though that joiner still reads the
	/// cached group first. Returns `None` before the first value,
	/// when there is nothing to restate. The frame is a [`Pending`] like any other.
	pub fn snapshot(&mut self) -> Result<Option<Pending<'_, T>>> {
		let bytes = match &self.last {
			None => return Ok(None),
			// A delta-free baseline is the emitted bytes already.
			Some(Baseline::Encoded { bytes, .. }) => bytes.clone(),
			Some(Baseline::Parsed(value)) => Bytes::from(serde_json::to_vec(value)?),
		};
		// A baseline built by patches was never held to the budget as one snapshot.
		self.check_snapshot(&bytes)?;
		let encoded = self.snapshot_encoded(bytes);
		Ok(Some(Pending {
			encoder: self,
			encoded,
			edit: Some(Edit::Restate),
		}))
	}

	/// Apply a frame's staged value to the baseline once the frame reached the wire.
	fn commit(&mut self, edit: Edit) {
		match edit {
			Edit::Snapshot(last) => {
				self.last = Some(last);
				// Seeded from the snapshot rather than a diff, so no root entry is memoized against it yet.
				self.scratch.get_mut().clear_memo();
			}
			Edit::Patch(patch) => {
				// Only a diff stages a patch, and only a parsed baseline is diffed.
				let Some(Baseline::Parsed(last)) = self.last.as_mut() else {
					unreachable!("a parsed snapshot precedes any patch")
				};
				crate::merge::apply_generated_bytes(last, &patch)
					.expect("the diff serializer emits a valid merge patch");
				self.scratch.get_mut().commit_memo();
			}
			Edit::Restate => {}
		}
	}

	/// Encode the value last written to the scratch buffer as a full snapshot, staging it as the new
	/// baseline: as `patch` folded into the current baseline when the diff already produced one, or
	/// read back from the snapshot otherwise.
	fn snapshot_staged(&mut self, patch: Option<Bytes>) -> Result<(Encoded, Edit)> {
		// Copied out at its exact size: the scratch buffer keeps its capacity across updates, so a
		// multi-megabyte value costs one allocation rather than a series of doubling reallocations.
		let snapshot = Bytes::copy_from_slice(self.scratch.get_mut().written());

		// With deltas possible, read the baseline back out of those same bytes rather than
		// serializing `value` a second time, so the baseline IS the emitted snapshot by
		// construction. A `Serialize` impl reading a clock or interior mutable state would otherwise
		// seed the baseline with a value no consumer ever received, and every later delta would
		// rebase them onto it. `T` is also only visited once, which is what a caller with an
		// expensive or effectful `Serialize` pays for.
		//
		// That trades a second walk of `T` for a parse of the bytes, so it is not automatically
		// cheaper than `to_value` (see the `baseline` benchmark); consistency is the reason. With
		// deltas off there is no diff to rebase and no reason to pay it at all.
		//
		// Every fallible step runs before any state changes, so a failure leaves the encoder exactly
		// as it was rather than half-advanced with no frame to show for it. The size check runs
		// first, so a value no reader could hold costs no parse.
		//
		// A patch the diff already produced reaches an equal value without the parse: a group cap
		// rolling a change into a snapshot folds it in place, as a delta would, rather than
		// rebuilding the whole document from bytes. Like a delta's, that baseline is equal to the
		// emitted snapshot as JSON, not byte for byte: its key order follows the patches applied.
		self.check_snapshot(&snapshot)?;
		// A patch came from a diff, which refuses a repeated key itself.
		if patch.is_none() {
			self.scratch.get_mut().check()?;
		}
		let edit = match patch {
			Some(patch) => Edit::Patch(patch),
			None if self.config.deltas => Edit::Snapshot(Baseline::Parsed(serde_json::from_slice(&snapshot)?)),
			// No delta will ever diff against this, so hold the bytes instead. They are the same
			// allocation the payload carries, so the baseline costs a refcount.
			None => Edit::Snapshot(Baseline::Encoded {
				bytes: snapshot.clone(),
				parsed: OnceLock::new(),
			}),
		};

		let encoded = self.snapshot_encoded(snapshot);
		Ok((encoded, edit))
	}

	/// Refuse a snapshot past the group budget before anything is published, so the previous value
	/// stays readable rather than superseded by a frame moq-net would refuse on write.
	fn check_snapshot(&self, snapshot: &[u8]) -> Result<()> {
		match snapshot.len() as u64 > self.max_group_bytes {
			true => Err(moq_net::Error::Stream(moq_net::StreamError::FrameTooLarge).into()),
			false => Ok(()),
		}
	}

	/// Encode an already-serialized value as a full snapshot, opening a new group.
	fn snapshot_encoded(&mut self, snapshot: Bytes) -> Encoded {
		self.group_bytes = snapshot.len() as u64;
		self.group_frames = 1;
		self.resync = false;

		Encoded {
			payload: snapshot,
			keyframe: true,
		}
	}
}

impl<T: Serialize> Encoder<T> {
	/// Encode a new value, as a snapshot or a delta.
	///
	/// Returns `None` when the value is unchanged from the last one committed, so nothing needs to be
	/// written. Otherwise the frame comes back as a [`Pending`] the caller writes and then
	/// [`commit`](Pending::commit)s; dropping it uncommitted resynchronizes the encoder.
	///
	/// Errors with [`Error::DuplicateKey`](crate::Error::DuplicateKey) if the value repeats a key
	/// within one object, such as a `#[serde(flatten)]` map holding another field's name.
	pub fn update(&mut self, value: &T) -> Result<Option<Pending<'_, T>>> {
		Ok(self.encode(value)?.map(|(encoded, edit)| Pending {
			encoder: self,
			encoded,
			edit: Some(edit),
		}))
	}

	/// Encode a new value into a bare frame and the baseline change it stages, advancing the group.
	///
	/// The state change is what [`Pending`] guards, so this stays private: every caller goes through
	/// [`update`](Self::update) and has to say whether the frame reached the wire.
	fn encode(&mut self, value: &T) -> Result<Option<(Encoded, Edit)>> {
		// `T` is visited exactly once, into the reused scratch buffer, whichever frame it becomes: a
		// caller with an expensive or effectful `Serialize` pays for one walk, and the snapshot
		// payload is copied from these same bytes. `T` is written with the same `serde_json` writer
		// on every path, so nothing past this line is compiled per `T`.
		// A delta nests no deeper than the value it patches, so checking the value covers the delta.
		crate::strict::to_writer(self.scratch.get_mut().next_buffer(), value, 0)?;

		let last = match self.last.as_ref() {
			// A lost frame, or a group the caller cut, leaves the consumer's state unknown. Re-seed with
			// a full snapshot even when the value is unchanged, since the frame that carried it may
			// never have landed.
			_ if self.resync => return self.snapshot_staged(None).map(Some),
			// The first update has no baseline to diff against, so it seeds the stream with a snapshot.
			None => return self.snapshot_staged(None).map(Some),
			// With deltas disabled there is nothing to diff, so the only question is whether the value
			// changed: compare the encodings rather than parsing a baseline to diff against.
			Some(Baseline::Encoded { bytes, .. }) => {
				if self.scratch.get_mut().written() == bytes.as_ref() {
					return Ok(None);
				}
				return self.snapshot_staged(None).map(Some);
			}
			Some(Baseline::Parsed(last)) => last,
		};

		// Diff without building a full `Value` for the new value first: the diff reads the bytes just
		// written entry by entry.
		let crate::diff::PatchBytes { patch, forced_snapshot } = crate::diff::serialized(last, &self.scratch)?;

		// An empty object patch with no forced null means the value is unchanged: encode nothing.
		if !forced_snapshot && patch.is_empty() {
			self.scratch.get_mut().commit_memo();
			return Ok(None);
		}

		// A genuine null, or a non-object root, cannot ride as a merge patch at all, so the baseline
		// is read back from the snapshot.
		if forced_snapshot {
			return self.snapshot_staged(None).map(Some);
		}

		// A full group starts a new one. A delta is also only readable while the group still holds
		// the snapshot it applies to: admitting a patch that pushes the group past that budget would
		// shed the snapshot from its live tail, leaving a late subscriber with no value. Either way the
		// value rolls into a fresh snapshot, and the patch still brings the baseline up to it.
		let payload = Bytes::from(patch);
		let charge = payload.len() as u64;
		if !self.delta_allowed() || self.group_bytes + charge > self.max_group_bytes {
			return self.snapshot_staged(Some(payload)).map(Some);
		}

		self.group_bytes += charge;
		self.group_frames += 1;

		// The patch folds into the baseline on commit, so a frame that never reaches the wire leaves
		// the baseline at the last value consumers received.
		let encoded = Encoded {
			payload: payload.clone(),
			keyframe: false,
		};
		Ok(Some((encoded, Edit::Patch(payload))))
	}

	/// Whether the current change may ride as a delta in the open group: deltas are on and the group
	/// is under its frame cap. The byte cap is checked once the delta is encoded.
	fn delta_allowed(&self) -> bool {
		self.config.deltas && self.group_frames > 0 && self.group_frames < MAX_DELTA_FRAMES
	}
}

#[cfg(test)]
mod test;
