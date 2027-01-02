import { Duration, Instant, now, sleep } from "@moq/clock";
import { Container } from "@moq/hang";
import type * as Catalog from "@moq/hang/catalog";
import type { Path } from "@moq/net";
import { Derived, Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import { bound } from "./audio/latency.ts";
import { CAP } from "./audio/stretch.ts";
import { state, Timeline, type TimelineState, type Verdict, zeroOf } from "./timeline.ts";

/**
 * How far playback trails the live edge.
 *
 * `"auto"` (the default) holds the largest playout target the registered decoders measure from how
 * late their frames arrive (see doc/concept/audio-jitter/SPEC.md), at most 10 s. An object with
 * optional `min` and `max` bounds adapts the same way while keeping the final shared delay within
 * those bounds. An empty object is equivalent to `"auto"`. A `Duration` disables adaptation to measured
 * jitter. Batched captions can still raise it to their declared delay plus jitter, up to 10 s.
 *
 * `"instant"` drops the buffer and the pacing together: nothing is held, and the wait before
 * presenting a frame never sleeps, so it presents as soon as it exists. It also overrides
 * {@link SyncInput.lookahead}, since holding a lookahead would contradict holding nothing. Audio is
 * off: a ring with no depth underruns, so the audio decoder unsubscribes and flushes its ring.
 */
export type Delay =
	| "instant"
	| "auto"
	| Duration
	| {
			/** The final shared automatic delay never falls below this value. */
			min?: Duration;
			/** The final shared automatic delay never exceeds this value. */
			max?: Duration;
	  };

type BoundedDelay = Exclude<Delay, "instant" | "auto" | Duration>;

/** Whether a delay selects automatic adaptation, including optional final shared bounds. @internal */
export function isAutoDelay(delay: Delay): delay is "auto" | BoundedDelay {
	return delay === "auto" || (typeof delay === "object" && delay !== null && !Duration.is(delay));
}

/** Validate a delay before it reaches the clock or a custom element. @internal */
export function validateDelay(delay: Delay): void {
	if (Duration.is(delay) || delay === "instant" || delay === "auto") return;
	if (typeof delay !== "object" || delay === null) throw new TypeError("invalid playback delay");
	const { min, max } = delay;
	if ((min !== undefined && !Duration.is(min)) || (max !== undefined && !Duration.is(max)))
		throw new TypeError("automatic delay bounds must be Durations");
	if (min?.gt(DELAY_MAX) || max?.gt(DELAY_MAX))
		throw new RangeError(`automatic delay bounds must be at most ${DELAY_MAX.asMillis()}ms`);
	if (min && max && min.gt(max)) throw new RangeError("automatic delay minimum must not exceed maximum");
}

/** A track's automatic target split into network and presentation latency. */
export type TrackDelay = {
	network: Duration;
	extra: Duration;
	/** The part of extra already compensated by the speaker clock. */
	output?: Duration;
};

type TrackTarget = Duration | TrackDelay;

function targetParts(target: TrackTarget): TrackDelay {
	return Duration.is(target) ? { network: target, extra: Duration.ZERO } : target;
}

/** The default {@link SyncInput.stretch}: how far live audio may trail the clock before it skips onto it. @internal */
export const STRETCH = Duration.millis(200);

/** The most an `"auto"` delay holds, and how far catalog `warmup` reaches back. @internal */
export const DELAY_MAX = Container.DELAY_MAX;

// How long a track's arrivals must all trail its anchor before the anchor follows them later: the
// estimator's window, so the clock and the target measure lateness against the same fastest frame.
/** @internal */
export const FOLLOW = 2000;

// Cover a cold join on a Bluetooth output, but don't spend tens of seconds easing a catalog jump.
const MAX_EASE = Duration.millis(500);

/**
 * The fastest historical playback still reads and decodes every group. Past it, video steps between
 * pictures instead, so this also bounds how much further ahead a faster playhead reads.
 * @internal
 */
export const WHOLE_GROUP_SPEED = 4;

// How far ahead history reads at normal speed without a configured lookahead.
const READ_AHEAD = Duration.secs(1);

/** Join the live edge or play from the oldest retained media. */
export type Mode = "live" | "dvr";

/**
 * Where historical playback opens: the oldest retained media unless a seek chose `start`. Each
 * seek and mode change renews `id`, so repeating a seek to the same time still starts over.
 * @internal
 */
export type Origin = {
	start: Duration;
	id: number;
	/** Whether the seek is still choosing which broadcast answers it, so nothing reads from here yet. */
	pending?: boolean;
};

// How many arrival instants, spread over a whole `FOLLOW` window, show a timeline's arrivals have
// settled: more than a link that stalls after its first frame delivers, as few as a source sending
// one burst per GOP does. An instant counts only `SPREAD` after the last one counted, so frames
// landing a tick apart after a stall count once, and the instants cover the window rather than its end.
const SETTLE = 3;
const SPREAD = FOLLOW / (SETTLE - 1);

/** Signals the sync reads. */
export type SyncInput = {
	/**
	 * How fast historical playback advances, positive and finite (default: 1). It only paces the clock:
	 * `Player` drives it, and owns stopping audio, skimming, and the return to 1 at the live edge.
	 * @internal
	 */
	speed: Getter<number>;
	/** DVR paces retained media from its opening, independent of the live edge. Defaults to live. */
	mode: Getter<Mode>;
	/** How far playback trails the live edge. See {@link Delay}. */
	delay: Getter<Delay>;

	/**
	 * Future-dated media held beyond the live edge before playback skips ahead (default: zero).
	 *
	 * Zero minimizes latency, the live default: playback re-anchors as soon as anything arrives
	 * early. A larger value lets faster-than-real-time frames (a TTS response with future
	 * timestamps) build up instead of being skipped. Audio that falls behind, as after a stall,
	 * catches up by playing faster, and skips onto the clock only when it trails by more than the
	 * larger of the lookahead and {@link SyncInput.stretch}. Always
	 * finite, so worst case the audio ring drops its oldest samples rather than exhausting memory.
	 * With a nonzero lookahead, the first video
	 * frame is a poster until every enabled media track holds the resolved delay or cannot
	 * buffer more (the track ended or both live video queues filled). `lookahead` limits
	 * how much extra media to hold ahead. Cold subscriptions then join
	 * `delay + lookahead` behind the newest frame and ask for their groups oldest first, where live
	 * playback joins `delay` behind it and asks newest first to skip a backlog after a stall.
	 * Buffered video switches seek to the playhead when the replacement track is timed.
	 */
	lookahead: Getter<Duration>;

	/**
	 * How far audio may trail the clock before it skips onto it (default: 200 ms).
	 *
	 * Within this, audio that falls behind the clock, as after a stall, speeds up until it is back on
	 * it; past it, audio skips onto the clock, as video does. Audio that leads the clock by more than
	 * this, as a rise in the delay leaves it, waits for it in silence. A buffered player already keeps its
	 * whole lookahead, so audio skips only past the larger of the two. In auto mode, a separate
	 * subscription observes arrivals up to 2 s past the delay. A fixed delay needs only delivery.
	 *
	 * Zero turns the time stretch off: received audio plays unaltered, late audio is skipped, an
	 * underrun is silence, and drift against the publisher's clock is corrected by a small skip or
	 * pad. Video follows a change in the delay immediately when established audio cannot stretch onto it.
	 */
	stretch: Getter<Duration>;

	/**
	 * A {@link Timeline} to play in step with other players on, or none to play alone (the default).
	 *
	 * Its delay replaces this sync's own while it takes it; where this stands reads in
	 * {@link SyncOutput.timeline}. A delay of `"instant"` or a nonzero lookahead is refused, since a
	 * shared live playhead can honor neither. DVR playback runs independently.
	 */
	timeline: Getter<Timeline | undefined>;

	/**
	 * The broadcast's catalog `sync.clock`, which places this player on its timeline: `null` once a
	 * catalog without one arrived, so it plays apart from its first subscription rather than after
	 * its first frame; undefined while no catalog is known.
	 */
	clock: Getter<Catalog.Clock | null | undefined>;
};

/** Constructor options for {@link Sync}. */
export type SyncProps = Inputs<SyncInput>;

/** Signals the sync derives. */
export type SyncOutput = {
	/**
	 * Derived: whether the delay is "instant". Numeric and automatic delays share `false`, so readers
	 * that only care about the mode don't rerun when the number changes.
	 */
	instant: Getter<boolean>;

	/**
	 * The earliest time we've received a frame, relative to its timestamp: arrival minus timestamp
	 * in milliseconds, an offset that is negative when the timestamps run ahead of the local clock.
	 * This will keep being updated as we catch up to the live playhead then will be relatively static,
	 * moving later only after a lasting step in path delay (see doc/concept/audio-jitter/SPEC.md).
	 * Each track holds its own part of it; see `Track.reset()`.
	 *
	 * @internal Read by the audio buffer.
	 */
	reference: Getter<number | undefined>;

	/**
	 * The resolved delay from the live edge to the playhead, including any caption fragment span
	 * and subject to the configured bounds in automatic mode. Zero for "instant". On a timeline
	 * this is the gap between the reference and the shared playhead.
	 */
	delay: Getter<Duration>;

	/** The greatest media timestamp received across tracks. */
	timestamp: Getter<Duration | undefined>;

	/**
	 * Derived: true in DVR playback, and in live playback when a lookahead is configured and the
	 * delay is not "instant", which ignores the lookahead. Buffered playback lets the reference stay
	 * anchored so future-dated frames build up, re-anchoring (skipping ahead) only once they
	 * would sit further than `maxDelay` ahead of the playhead, and subscribes oldest group first.
	 * See `reset()`.
	 */
	buffered: Getter<boolean>;

	/**
	 * Derived: `delay + lookahead`, the furthest a held frame may sit ahead of the playhead; "instant"
	 * counts no lookahead, and DVR playback without one reads one second ahead. Faster DVR playback
	 * scales it, up to the fastest speed that plays whole groups. Feeds the transport
	 * subscription through its budget and the container consumer directly. Both join this far behind the
	 * live edge. Always finite.
	 */
	maxDelay: Getter<Duration>;

	/**
	 * The max delay the media subscriptions ask upstream for: exactly `maxDelay` alone, and in step
	 * with a group a coarse bound over it: the next of geometric steps from 100 ms, each half again
	 * the last, which it rises to at once and leaves downward only once `maxDelay` is back under the
	 * step below the one under it. So it sits between `maxDelay` and 2.25 times it, and at least
	 * 100 ms. Every member's delay follows each move of the group's playhead, so asking for it
	 * exactly would send every member's subscription an update for any member's change. Never below
	 * `maxDelay`, so upstream drops nothing still playable; its cost is that a missing video group
	 * may be waited for as long as the bound rather than the delay.
	 *
	 * @internal Read by the decoders' subscriptions.
	 */
	budget: Getter<Duration>;

	/**
	 * Where this stands with its {@link SyncInput.timeline}: `joined` while the timeline's delay
	 * applies, `apart` while it plays alone at its own, and why when refused. Written by the timeline
	 * alone; a member that falls apart rejoins on its own once it fits again.
	 */
	timeline: Getter<TimelineState>;
};

/**
 * What a track holds from the opening of its timeline, and how long its output takes to sound the
 * opening once released, which counts toward the delay and holds the opening's turn back as long.
 * `complete` when no more can buffer before playback, so the span is ready however short.
 * @internal
 */
export type Span = { start: Duration; end: Duration; lead?: Duration; complete?: boolean };

/** What a track holds in the shared clock. @internal */
export type TrackProps = {
	/** The track's "auto" playout target, unset until it has one. */
	target: Getter<TrackTarget | undefined>;
	/** Include this track's declared target when the playback delay is fixed. @internal */
	fixed?: boolean;
	/** How long its output takes to show a frame once released, so {@link Track.wait} releases it that early. */
	lead?: Getter<Duration>;
	/** Whether this track is audio and currently has an established output. @internal */
	sounding?: () => boolean;
	/** Whether its frames are pictures, whose anchor places a timeline's playhead before audio's. */
	video?: boolean;
	/** For buffered startup: undefined is inactive, null is selected but has no playable span yet. */
	startup?: Getter<Span | null | undefined>;
	/** Read on demand so pending renditions never replace the active path's estimate. */
	active?: () => { path: Path.Valid; consumer: Container.Consumer } | undefined;
};

/** What one track holds in the clock. @internal */
export type Part = {
	props: TrackProps;
	// Bumped whenever this track's timeline ends, so its parked frames drop.
	epoch: Signal<number>;
	// The reference this track's own arrivals hold on its current timeline.
	anchor?: number;
	// Keep the completed minimum in schedule coordinates so a reference handoff rebases it.
	minimum: Signal<number | undefined>;
	// Set once another rendition replaced the one that set the anchor: the anchor it left, and how much
	// of the replacement's declared delay the target held when last read, both in milliseconds.
	replaced?: { base?: number; held: number };
	// The furthest playhead this track's own skips jumped to, restored when it takes the reference.
	floor?: number;
	// The window of arrivals that decides whether the anchor follows a lasting step later.
	window?: Window;
	// The anchor when it last dropped far enough to restart the wait for its timeline to settle.
	mark?: number;
	// The catalog clock's PTS zero when its timeline's first arrival anchored it: its anchor and
	// evidence place it on that clock only.
	zero?: number;
	// Whether its arrivals settled: see `Evidence`. The owner's is the clock's.
	evidence?: Evidence;
	settled: Signal<boolean>;
	// The publisher finished it and its last frame played: its anchor still paces the others, but it
	// no longer counts as a live track holding the anchor.
	finished?: boolean;
};

/**
 * Settle evidence for one track's arrivals: the arrival its wait began at (its timeline's first, or its
 * anchor's last drop in total of more than half the network target, as a join's backlog makes it drop while it
 * drains toward the live edge, however slowly), the last instant counted, how many were counted, and
 * the latest arrival. Evidence the anchor stopped moving, not time elapsed: a link that stalls after
 * its first frame has too few instants to show it, and a source sending sparse bursts, as GOP-sized
 * fragments, settles once enough of them agree.
 * @internal
 */
type Evidence = { since: number; counted: number; instants: number; latest: number };

// Whether `evidence` shows its arrivals settled: `SETTLE` instants `SPREAD` apart over a whole window.
const steady = (evidence: Evidence | undefined): boolean =>
	evidence !== undefined && evidence.latest - evidence.since >= FOLLOW && evidence.instants >= SETTLE;

/** A window of one track's arrivals: when it opened and the earliest reference among them. @internal */
type Window = { start: number; least: number; last?: number };

/**
 * Where the clock's current timeline stands. `idle` has not played and holds nothing back: it is
 * unanchored, or anchored with no buffered startup. `starting` holds the media consumers until every
 * startup span fills. `playing` has played, so turning on a lookahead does not start it over.
 * @internal
 */
export type Phase = "idle" | "starting" | "playing";

/** Return `speed`, or throw when it is not positive and finite. @internal */
export function checkSpeed(speed: number): number {
	if (Number.isFinite(speed) && speed > 0) return speed;
	throw new RangeError(`speed must be a positive finite number: ${speed}`);
}

// The monotonic clock in milliseconds, the unit the reference offsets are kept in.
const wall = (): number => millis(now());
const millis = (at: Instant): number => at.since(Instant.ZERO).asMillis();

/** The state a {@link Sync} and its track handles share. @internal */
export class Clock {
	readonly in: Readonlys<SyncInput>;
	// The timeline's call on this clock, written by the timeline alone and read by pacing directly.
	readonly verdict = new Signal<Verdict>({ kind: "none" });
	readonly out = {
		instant: new Signal<boolean>(false),
		reference: new Signal<number | undefined>(undefined),
		delay: new Signal<Duration>(Duration.ZERO),
		timestamp: new Signal<Duration | undefined>(undefined),
		buffered: new Signal<boolean>(false),
		maxDelay: new Signal<Duration>(Duration.ZERO),
		budget: new Signal<Duration>(Duration.ZERO),
		timeline: new Derived([this.verdict], state),
	};

	readonly parts = new Signal<Part[]>([]);
	readonly phase = new Signal<Phase>("idle");
	readonly origin = new Signal<Origin>({ start: Duration.ZERO, id: 0 });
	// The wall time at which playback was paused.
	readonly paused = new Signal<number | undefined>(undefined);
	// History playing at another speed than 1: the playhead was at `position` at wall time `at`, both in
	// milliseconds. Unset at normal speed, which the reference describes.
	readonly line = new Signal<{ at: number; position: number; speed: number } | undefined>(undefined);
	// Whether the media consumers are released.
	readonly playing = new Derived(
		[this.phase, this.paused],
		(phase, paused) => phase !== "starting" && paused === undefined,
	);

	// Bumped by every `reset()`. A frame that waited across a bump belongs to the previous timeline,
	// even when the next frame restores the same reference value.
	readonly epoch = new Signal(0);

	// Bumped with every new timeline, and when the reference passes to a later anchor whose arrivals
	// may still be a backlog: a timeline judges its member's place over again from then.
	readonly era = new Signal(0);

	// The furthest playhead a skip has jumped to on this timeline. A frame below it was passed over.
	floor: number | undefined;

	// Whether the arrivals of the track holding the reference settled: its `Evidence`, so a handoff of
	// the reference reads its new owner's. Cleared with the reference.
	readonly settled = new Signal(false);

	// The PTS zero the reference was read on: its owner's. A catalog clock that changed since, as a
	// replacement catalog landing before the old track resets, puts the reference on another clock.
	readonly zero = new Signal<number | undefined>(undefined);

	// The strongest kind of live track holding an anchor, which decides whether this places a
	// timeline's playhead: none while nothing live arrives, as a hidden or finished tile.
	readonly holds = new Signal<"video" | "audio" | undefined>(undefined);

	// Releases parked waits on `close()`.
	readonly closed = new Signal(false);

	// The track whose arrivals set the reference, which releases it when its timeline ends.
	owner?: Part;

	constructor(props?: SyncProps) {
		const delay = getter(props?.delay ?? ("auto" as Delay));
		validateDelay(delay.peek());
		this.in = {
			mode: getter<Mode>(props?.mode ?? "live"),
			speed: getter(props?.speed ?? 1),
			delay,
			lookahead: getter(props?.lookahead ?? Duration.ZERO),
			stretch: getter(props?.stretch ?? STRETCH),
			timeline: getter(props?.timeline),
			clock: getter(props?.clock),
		};
	}

	// In step with a timeline, its playhead, as a reference with no delay behind it. Pacing reads it
	// instead of the reference and delay, so a reference that moves leaves the playhead alone.
	lock(): number | undefined {
		const verdict = this.verdict.peek();
		return verdict.kind === "joined" ? verdict.lock : undefined;
	}

	// Derive `settled` from the owner's evidence, and `holds` from the tracks holding an anchor.
	settle(): void {
		this.settled.set(this.owner?.settled.peek() ?? false);
		this.zero.set(this.owner?.zero);
		let holds: "video" | "audio" | undefined;
		for (const part of this.parts.peek()) {
			if (part.anchor === undefined || part.finished) continue;
			if (part.props.video) holds = "video";
			else holds ??= "audio";
		}
		this.holds.set(holds);
	}

	// Fold an arrival into a reference: keep it while the frame sits at most the lookahead ahead, and
	// lower it (skip ahead) only as far as that requires. The delay cancels out of that budget, so
	// the fold reads none: a delay written mid-turn can't skew it.
	fold(current: number | undefined, ref: number): number {
		if (current === undefined || ref >= current) return current ?? ref;
		// "instant" holds nothing, so a configured lookahead doesn't apply. Peeked from the inputs, as
		// `wait()` does, since the derived outputs lag a same-turn change until effects flush.
		const lookahead = this.in.delay.peek() === "instant" ? 0 : this.in.lookahead.peek().asMillis();
		if (current - ref <= lookahead) return current;
		return ref + lookahead;
	}

	// Move a track's anchor later once a whole window of its arrivals trailed it by more than half the
	// network target, as after a lasting increase in path delay. A replacement that trails the anchor by
	// its declared delay is no step. In step with a group,
	// the delay also holds the gap to the slowest member, which would hide a step up to half of it.
	// Reports whether the anchor moved.
	follow(part: Part, at: number, ref: number): boolean {
		const window = part.window;
		if (!window) {
			part.window = { start: at, least: ref };
			return false;
		}
		window.least = Math.min(window.least, ref);
		if (at - window.start < FOLLOW) {
			const minimum = part.minimum.peek();
			if (minimum !== undefined && ref < minimum) part.minimum.set(ref);
			return false;
		}

		// The arrival that closes a window counts in it and opens the next.
		// After bootstrap, require two full windows for a rise but follow faster arrivals immediately.
		part.window = { start: at, least: ref, last: window.least };
		part.minimum.set(Math.min(window.last ?? window.least, window.least));
		const least = window.least - this.#held(part, this.out.delay.peek());
		if (part.anchor === undefined || least - part.anchor <= this.#network.asMillis() / 2) return false;
		part.anchor = least;
		part.mark = least;
		return true;
	}

	received(part: Part, timestamp: Duration, arrival: Instant): boolean {
		const late = this.#receive(part, timestamp, arrival);
		this.settle();
		return late;
	}

	#receive(part: Part, timestamp: Duration, arrival: Instant): boolean {
		part.finished = undefined;
		this.out.timestamp.update((current) => (current === undefined || timestamp.gt(current) ? timestamp : current));
		const ref = millis(arrival) - timestamp.asMillis();
		let current = this.out.reference.peek();
		// History arrives as fast as storage can serve it. Only startup sets its origin.
		if (this.in.mode.peek() === "dvr") {
			if (current === undefined) this.rebase(ref);
			return false;
		}
		const zero = zeroOf(this.in.clock.peek());
		const previous = this.owner?.zero;
		const verdict = this.verdict.peek().kind;
		// A publisher may correct its clock without replacing its tracks. The first arrival
		// on the new clock anchors the whole member, even if another track held the old
		// reference. Keep parked frames, whose media timestamps are still valid.
		const corrected = zero !== undefined && previous !== undefined && zero !== previous;
		if (corrected && verdict !== "none" && verdict !== "apart") {
			this.#clearAnchors();
			current = undefined;
		}
		const before = part.anchor;
		part.anchor = this.fold(part.anchor, ref);
		// A track's first arrival, or its anchor dropping in total more than half the network target, restarts the
		// wait for its arrivals to settle; enough instants spread over a whole window without either
		// settles them.
		const at = millis(arrival);
		const evidence = before === undefined ? undefined : part.evidence;
		if (evidence) {
			if (at - evidence.counted >= SPREAD) {
				evidence.counted = at;
				evidence.instants++;
			}
			evidence.latest = at;
		}
		if (zero !== undefined) part.zero = zero;
		if (before === undefined || part.mark === undefined) part.mark = part.anchor;
		if (before === undefined || part.mark - part.anchor > this.#network.asMillis() / 2) {
			part.mark = part.anchor;
			part.evidence = { since: at, counted: at, instants: 1, latest: at };
		}
		part.settled.set(steady(part.evidence));
		// Startup holds the opening still, so only a playing clock follows a step.
		const followed = this.playing.peek() && this.follow(part, at, ref);

		// First frame anchors the reference.
		if (current === undefined) {
			this.out.reference.set(ref);
			this.owner = part;
			return false;
		}

		// Retain the opening while another track fills; the ordinary max-delay bounds still own
		// storage, but a later arrival must not advance the shared playhead before startup.
		if (!this.playing.peek()) return false;

		// Check if `wait()` would not sleep at all.
		// NOTE: We check here instead of in `wait()` so we can identify when frames are received late.
		// Otherwise, chained `wait()` calls would cause a false-positive during CPU starvation.
		const late = this.base(current) - ref < 0;

		const reference = this.fold(current, ref);
		if (reference === current) {
			// The owner's anchor moving later moves the reference to the earliest anchor left, which only
			// a whole window of every track's arrivals trailing it moves.
			if (followed && this.owner === part) this.handoff(current);
			return late;
		}
		this.out.reference.set(reference);
		this.owner = part;

		// A reference change alone never skips a frame on the shared playhead.
		if (this.lock() !== undefined) return late;
		const delay = this.out.delay.peek().asMillis();
		// A small correction to the reference can make queued frames late without
		// skipping them. Only discard media passed over by a jump beyond the delay.
		if (this.in.delay.peek() !== "instant" && current - reference > delay) {
			const floor = wall() - reference - delay;
			if (this.floor === undefined || floor > this.floor) this.floor = floor;
			if (part.floor === undefined || floor > part.floor) part.floor = floor;
		}
		return late;
	}

	// Another rendition replaced the track's. One whose whole window of arrivals was too late to play,
	// `least` the earliest reference among them, takes the step `follow` would find in its own.
	replace(part: Part, least?: number): void {
		part.replaced = { base: part.anchor, held: 0 };
		const held = this.#held(part, this.out.delay.peek());
		part.replaced.held = held;
		const current = this.out.reference.peek();
		if (least === undefined || part.anchor === undefined || current === undefined) return;
		part.window = undefined;
		part.minimum.set(least);
		part.anchor = Math.max(part.anchor, least - held);
		part.mark = part.anchor;
		if (this.owner === part) this.handoff(current);
		this.settle();
	}

	// Whether the clock could wait for a replacement of `part` whose earliest reference is `least`:
	// alone it moves the reference, but past the other tracks only the delay does, up to what `mode` bounds.
	reaches(part: Part, least: number, mode: Delay): boolean {
		let most = mode === "instant" ? Duration.ZERO : DELAY_MAX;
		if (Duration.is(mode)) most = mode;
		else if (typeof mode === "object") most = mode.max ?? DELAY_MAX;
		return this.parts
			.peek()
			.every((other) => other === part || other.anchor === undefined || least - other.anchor <= most.asMillis());
	}

	// How much of a replacement's declared delay a resolved `delay` holds, in milliseconds. Moving the
	// anchor for that part too would hold it twice, while a fixed or capped delay may hold none.
	#held(part: Part, delay: Duration): number {
		const target = part.replaced ? part.props.target.peek() : undefined;
		if (!target) return 0;
		const { extra, output = Duration.ZERO } = targetParts(target);
		return extra.saturatingSub(output).min(delay.saturatingSub(this.#network).saturatingSub(output)).asMillis();
	}

	// The catalog may declare only later what a replacement's anchor already moved for. The delay now
	// holds that, so give it back, leaving the playhead where it is.
	#declare(delay: Duration): void {
		const part = this.owner;
		const reference = this.out.reference.peek();
		if (!part?.replaced || part.anchor === undefined || reference === undefined) return;
		const { base = part.anchor, held: before } = part.replaced;
		const held = this.#held(part, delay);
		part.replaced.held = held;
		const rise = delay.saturatingSub(this.out.delay.peek()).asMillis();
		const twice = Math.min(part.anchor - base, held - before, rise);
		if (twice <= 0) return;
		part.anchor -= twice;
		part.mark = part.anchor;
		this.out.reference.set(reference - twice);
	}

	// The track with the earliest anchor, which holds the reference.
	earliest(): Part | undefined {
		let earliest: Part | undefined;
		for (const other of this.parts.peek()) {
			if (other.anchor === undefined) continue;
			if (earliest?.anchor === undefined || other.anchor < earliest.anchor) earliest = other;
		}
		return earliest;
	}

	// The owner's anchor moved later: the earliest anchor now holds the reference, never earlier than
	// `current`. Every other track's playing arrivals already folded into it, but one recorded during
	// startup, while the reference held still, may sit earlier.
	handoff(current: number): void {
		const earliest = this.earliest();
		if (earliest?.anchor === undefined) return;
		this.#take(earliest, Math.max(earliest.anchor, current), current);
	}

	// Pass the reference to `owner`'s anchor. A later anchor whose own arrivals haven't settled may
	// still be a backlog, as when a tile's audio restarts just after its picture returns, or a link
	// stalls through it: a new era has a timeline judge its place over again. One whose arrivals
	// settled, as a tile's video when its audio is muted, already showed where it plays.
	#take(owner: Part, anchor: number, current: number | undefined): void {
		this.owner = owner;
		this.out.reference.set(anchor);
		if (current !== undefined && anchor > current && !owner.settled.peek()) {
			this.era.update((era) => era + 1);
		}
	}

	// The playhead as a reference with no delay behind it: the timeline's while in step with one, else
	// `reference` plus the delay. A frame at `timestamp` is due at `base + timestamp`.
	base(reference: number): number {
		return this.lock() ?? reference + this.out.delay.peek().asMillis();
	}

	// End one track's timeline: its parked frames drop and it releases its part of the reference.
	end(part: Part): void {
		this.#end(part);
		this.settle();
	}

	#end(part: Part): void {
		part.epoch.update((epoch) => epoch + 1);
		part.anchor = undefined;
		part.zero = undefined;
		part.floor = undefined;
		part.replaced = undefined;
		part.window = undefined;
		part.minimum.set(undefined);
		part.evidence = undefined;
		part.settled.set(false);
		part.finished = undefined;
		if (this.owner !== part) return;
		if (this.in.mode.peek() === "dvr") {
			this.owner = undefined;
			return;
		}

		// The earliest remaining track holds the reference, else the next frame anchors a new one.
		const earliest = this.earliest();
		if (earliest?.anchor === undefined) {
			this.reset();
			return;
		}
		const current = this.out.reference.peek();
		const reference = earliest.anchor;
		this.#take(earliest, reference, current);

		// The floor marked frames a skip on the departed track's reference passed over. Moving back
		// to the survivor's puts its frames ahead of the playhead again, except those its own skips
		// passed over; moving forward beyond the delay is a skip.
		this.floor = earliest.floor;
		if (this.lock() !== undefined) return;
		const delay = this.out.delay.peek().asMillis();
		if (current !== undefined && current - reference > delay && this.in.delay.peek() !== "instant") {
			this.floor = wall() - reference - delay;
		}
	}

	// The publisher finished `part` and its last frame played: it stops counting as live.
	finish(part: Part): void {
		if (part.anchor === undefined) return;
		part.finished = true;
		this.settle();
	}

	// Set history's reference, from which the playhead advances at the configured speed.
	rebase(reference: number): void {
		this.out.reference.set(reference);
		this.line.set(undefined);
		this.setSpeed(this.in.speed.peek());
	}

	// Change how fast history plays, from the playhead's current position.
	setSpeed(speed: number): void {
		const at = this.paused.peek() ?? wall();
		const reference = this.out.reference.peek();
		if (this.in.mode.peek() !== "dvr" || reference === undefined) return;
		this.moveTo(this.playhead(at, reference), speed, at);
	}

	// Put history's playhead at `position` milliseconds at wall time `at`, advancing at `speed`.
	moveTo(position: number, speed: number, at: number): void {
		// Normal speed is what the reference alone describes, to audio as well.
		if (speed === 1) this.out.reference.set(at - position - this.out.delay.peek().asMillis());
		this.line.set(speed === 1 ? undefined : { at, position, speed });
	}

	// The playhead in milliseconds at wall time `at`, negative before media zero's turn.
	playhead(at: number, reference: number): number {
		const line = this.line.peek();
		return line ? line.position + (at - line.at) * line.speed : at - reference - this.#presentation(at);
	}

	// Clear the reference so the next frame anchors a new timeline. Every parked frame belongs to
	// the old one.
	reset(): void {
		this.#clearAnchors();
		this.epoch.update((epoch) => epoch + 1);
		this.line.set(undefined);
		if (this.#pacing !== "manual") this.#pacing = "steady";
		this.phase.set(this.out.buffered.peek() ? "starting" : "idle");
		this.out.reference.set(undefined);
		this.settle();
	}

	#clearAnchors(): void {
		this.era.update((era) => era + 1);
		this.owner = undefined;
		this.floor = undefined;
		for (const part of this.parts.peek()) {
			part.anchor = undefined;
			part.zero = undefined;
			part.floor = undefined;
			part.replaced = undefined;
			part.window = undefined;
			part.minimum.set(undefined);
			part.evidence = undefined;
			part.settled.set(false);
			part.finished = undefined;
		}
	}

	presentable(timestamp: Duration): boolean {
		return this.out.reference.peek() !== undefined && !this.skipped(timestamp);
	}

	// Whether a playhead skip on this timeline passed over `timestamp`.
	skipped(timestamp: Duration): boolean {
		return this.floor !== undefined && timestamp.asMillis() < this.floor;
	}

	// Only presentation eases onto a moved target, so video neither freezes on a rise nor releases its
	// parked frames at once on a fall. Audio needs the full output lead from its first read, and
	// subscriptions and buffer sizes must follow the target immediately.
	#pacing: "manual" | "steady" | { at: number; from: number; sounding: boolean } = "manual";
	#network = Duration.ZERO;
	#output = Duration.ZERO;
	// The reference the delay was last set against.
	#reference: number | undefined;

	// Compute the local target from the current arrivals and presentation costs. A timeline
	// reads it in the same pass as the reference, even for a player currently playing apart.
	target(effect: Effect, mode: Delay, grouped: boolean) {
		let delay = Duration.ZERO;
		let network = Duration.ZERO;
		let output = Duration.ZERO;
		if (Duration.is(mode)) {
			delay = mode;
			for (const part of effect.get(this.parts)) {
				// A fixed delay ignores measured arrivals, but a whole caption fragment can arrive at once.
				if (!part.props.fixed) continue;
				const target = effect.get(part.props.target);
				if (!target || Duration.is(target)) continue;
				delay = delay.max(target.network.add(target.extra).min(DELAY_MAX));
			}
		} else if (isAutoDelay(mode)) {
			const reference = effect.get(this.out.reference);
			for (const part of effect.get(this.parts)) {
				const { props } = part;
				const target = effect.get(props.target);
				if (!target) continue;
				const parts = targetParts(target);
				// A returning track can close a window on just two bursts from a backlog.
				// Only a settled offset between tracks should delay the other players.
				const minimum = !grouped || effect.get(part.settled) ? effect.get(part.minimum) : undefined;
				const offset =
					reference !== undefined &&
					minimum !== undefined &&
					part.anchor !== undefined &&
					part.anchor > reference
						? Math.max(0, minimum - reference)
						: 0;
				// A track released early has that much less time to arrive.
				const lead = props.lead ? effect.get(props.lead) : Duration.ZERO;
				delay = delay.max(parts.network.add(parts.extra.max(Duration.millis(offset))).add(lead));
				network = network.max(parts.network);
				if (parts.output) output = output.max(parts.output);
			}
			// Apply bounds once, on the resolved shared delay, so audio and video stay on one clock. The
			// subscription's live join max follows it. Network follows the same cap for anchor tracking,
			// while the minimum only applies to the final shared playout target.
			const cap = typeof mode === "object" ? (mode.max ?? DELAY_MAX) : DELAY_MAX;
			delay = delay.min(cap).max(typeof mode === "object" ? (mode.min ?? Duration.ZERO) : Duration.ZERO);
			network = network.min(cap);
		}
		return { delay, network: isAutoDelay(mode) ? network : delay, output };
	}

	setDelay(delay: Duration, network: Duration, output: Duration, auto: boolean): void {
		const previous = this.out.delay.peek();
		const deviceRise = output.saturatingSub(this.#output).asMillis();
		this.#network = network;
		this.#output = output;
		this.#declare(delay);
		const reference = this.out.reference.peek();
		// A reference handed to a later track moves the playhead back as the delay it no longer needs
		// moves it forward, so only the rest of the fall is left to ease.
		const absorbed = Math.max(0, (reference ?? 0) - (this.#reference ?? reference ?? 0));
		this.#reference = reference;
		const pacing = this.#pacing;
		if (auto && pacing !== "manual" && previous.eq(delay)) return;
		const at = wall();
		const current = this.#presentation(at);
		// An opening packet can refine a cold join after the first audio has sounded.
		const sounding =
			typeof pacing !== "string" && current < previous.asMillis()
				? pacing.sounding
				: this.parts.peek().some(({ props }) => props.sounding?.());
		// The ring renders further ahead when the device gets slower. Only the remaining
		// rise slows established audio, so video must take the device step immediately.
		const depth = current + (sounding ? deviceRise : 0);
		const from = Math.max(depth - absorbed, Math.min(depth, delay.asMillis()));
		const gap = delay.asMillis() - from;
		const cap = sounding
			? bound({ delay, maxDelay: delay.add(this.in.lookahead.peek()), stretch: this.in.stretch.peek() }).min(
					MAX_EASE,
				)
			: MAX_EASE;
		this.#pacing =
			auto &&
			pacing !== "manual" &&
			this.phase.peek() === "playing" &&
			reference !== undefined &&
			current > 0 &&
			gap !== 0 &&
			Math.abs(gap) <= cap.asMillis()
				? { at, from, sounding }
				: auto
					? "steady"
					: "manual";
		this.out.delay.set(delay);
	}

	#presentation(at: number): number {
		const target = this.out.delay.peek().asMillis();
		const pacing = this.#pacing;
		if (typeof pacing === "string") return target;
		const eased = (at - pacing.at) * CAP;
		return pacing.from < target ? Math.min(target, pacing.from + eased) : Math.max(target, pacing.from - eased);
	}

	now(): Duration | undefined {
		const lock = this.lock();
		if (lock !== undefined) return Duration.millis(Math.max(0, wall() - lock));
		const reference = this.out.reference.peek();
		if (reference === undefined || this.phase.peek() === "starting") return undefined;
		const at = this.paused.peek() ?? wall();
		return Duration.millis(Math.max(0, this.playhead(at, reference)));
	}

	// What a step of `position()` follows: the timeline's playhead while in step with one, which a move
	// of the reference leaves alone, else the reference.
	anchor(): number | undefined {
		return this.lock() ?? this.out.reference.peek();
	}

	// The media time due now in milliseconds, negative before media zero's turn.
	position(): number | undefined {
		if (!this.playing.peek()) return undefined;
		// In step with a timeline, its playhead places this member's media time, received anything or not.
		const lock = this.lock();
		if (lock !== undefined) return wall() - lock;
		const reference = this.out.reference.peek();
		if (reference === undefined) return undefined;
		const at = wall();
		// Audio only plays at normal speed.
		if (this.line.peek()) return this.playhead(at, reference);
		return at - reference - this.out.delay.peek().asMillis();
	}

	async wait(part: Part | undefined, timestamp: Duration, signal?: AbortSignal): Promise<boolean> {
		const epoch = this.epoch.peek();
		const own = part?.epoch.peek();

		for (;;) {
			// Closing or aborting wakes the sleep below, so frames parked here leave.
			if (this.closed.peek() || signal?.aborted) return false;

			// A reset clears the reference, so an unanchored frame predates the current timeline.
			const reference = this.out.reference.peek();
			// A range can drain before the first frame has anchored playback.
			if (!part && (reference === undefined || !this.playing.peek())) {
				await this.sleep(part, undefined, signal);
				continue;
			}
			if (reference === undefined || (part && this.epoch.peek() !== epoch) || this.skipped(timestamp))
				return false;
			if (part?.epoch.peek() !== own) return false;

			// A zero delay still sleeps: the sleep comes from the reference, which holds an early frame
			// until its timestamp comes up. "instant" is the only thing that skips the wait itself.
			// Peek the input, not `out.instant`, which lags a same-turn change until effects flush.
			if (this.in.mode.peek() === "live" && this.in.delay.peek() === "instant") return true;

			if (!this.playing.peek()) {
				await this.sleep(part, undefined, signal);
				continue;
			}

			// NOTE: This function runs in parallel for each frame.
			const at = wall();
			const line = this.line.peek();
			const lead = part?.props.lead?.peek().asMillis() ?? 0;
			const remaining = reference + timestamp.asMillis() - lead - at;
			// The playhead eases at 1 - CAP onto a higher delay or 1 + CAP onto a lower one, then runs at
			// real time. A rise is due on whichever line reaches this frame first and a fall on whichever
			// reaches it last, even across the bend.
			const delay = this.out.delay.peek().asMillis();
			const presentation = this.#presentation(at);
			const lock = this.lock();
			const sleep =
				lock !== undefined
					? lock + timestamp.asMillis() - lead - at
					: line
						? line.at + (timestamp.asMillis() - line.position) / line.speed - lead - at
						: presentation > delay
							? Math.max(remaining + delay, (remaining + presentation) / (1 + CAP))
							: Math.min(remaining + delay, (remaining + presentation) / (1 - CAP));

			// Skip the timer for small sleeps; the host's timer resolution (~4ms) would overshoot. A
			// window wait only paces a read ahead, and a sub-millisecond sleep can round to a timer that
			// fires without time passing.
			if (sleep < (part ? 5 : 1)) return true;

			await this.sleep(part, sleep, signal);
		}
	}

	// Sleeps for `ms`, or wakes early once anything the sleep was computed from changes or `signal`
	// aborts. Releases every listener either way: frames sleep once each, so a listener left on a
	// signal that never changes would pile up for the life of the player.
	sleep(part: Part | undefined, ms: number | undefined, signal?: AbortSignal): Promise<void> {
		return new Promise((resolve) => {
			const timer = new AbortController();
			const wake = () => {
				timer.abort();
				for (const dispose of disposes) dispose();
				resolve();
			};
			if (ms !== undefined) void sleep(Duration.millis(ms), { signal: timer.signal }).then(wake, () => {});
			// In step with a timeline, the frame is due at the lock alone: the delay and reference that move
			// with every move of its playhead don't change when it is, so they don't wake it. A reference
			// cleared is a new timeline, which the epoch wakes it for.
			const paced =
				this.lock() === undefined ? [this.out.delay.changed(wake), this.out.reference.changed(wake)] : [];
			const disposes = [
				...paced,
				this.in.delay.changed(wake),
				this.verdict.changed(wake),
				this.epoch.changed(wake),
				this.closed.changed(wake),
				this.phase.changed(wake),
				this.paused.changed(wake),
				this.line.changed(wake),
				...(part ? [part.epoch.changed(wake)] : []),
				...(part?.props.lead ? [part.props.lead.changed(wake)] : []),
			];
			if (signal) {
				signal.addEventListener("abort", wake, { once: true });
				disposes.push(() => signal.removeEventListener("abort", wake));
			}
		});
	}
}

/**
 * One track's hold on the shared clock: its playout target and startup span, its arrivals, and the
 * waits that pace its frames. Close it when the track goes away.
 * @internal
 */
export class Track {
	readonly #clock: Clock;
	readonly #part: Part;

	/** @internal */
	constructor(clock: Clock, props: TrackProps) {
		this.#clock = clock;
		this.#part = {
			props,
			epoch: new Signal(0),
			settled: new Signal(false),
			minimum: new Signal<number | undefined>(undefined),
		};
		clock.parts.update((parts) => [...parts, this.#part]);
	}

	/** An active sibling on this same media path can seed a first subscription. @internal */
	predecessor(path: Path.Valid): Container.Consumer | undefined {
		for (const part of this.#clock.parts.peek()) {
			if (part === this.#part) continue;
			const active = part.props.active?.();
			if (active?.path === path) return active.consumer;
		}
		return undefined;
	}

	/** Fold a received frame into the clock and report whether it arrived too late for its turn. */
	received(timestamp: Duration, arrival: Instant = now()): boolean {
		return this.#clock.received(this.#part, timestamp, arrival);
	}

	/**
	 * Carry on with another rendition on the same timeline. `least` is the earliest reference among its
	 * arrivals, in milliseconds, when a whole {@link FOLLOW} window of them came too late to play.
	 */
	replace(least?: number): void {
		this.#clock.replace(this.#part, least);
	}

	/** Whether the clock could wait, under `policy`, for a replacement whose earliest reference is `least` milliseconds. */
	reaches(least: number, policy: Delay): boolean {
		return this.#clock.reaches(this.#part, least, policy);
	}

	/**
	 * Whether a frame at `timestamp` is anchored on the current timeline and ahead of any skip, so it
	 * may still present. Advisory, for showing a frame early; {@link Track.wait} decides on its own.
	 */
	presentable(timestamp: Duration): boolean {
		return this.#clock.presentable(timestamp);
	}

	/**
	 * Sleep until it's time to render this frame, the track's lead before its turn, then resolve whether to
	 * present it.
	 *
	 * `true` presents the frame now. `false` drops it: it was unanchored, a skip passed over it, a
	 * reset ended its timeline, or `close()` or `signal` released the wait.
	 */
	wait(timestamp: Duration, signal?: AbortSignal): Promise<boolean> {
		return this.#clock.wait(this.#part, timestamp, signal);
	}

	/**
	 * End this track's timeline, at a discontinuity or when it stops receiving. Its parked frames
	 * drop, and its arrivals stop holding the reference; the other tracks' timelines are untouched.
	 */
	reset(): void {
		this.#clock.end(this.#part);
	}

	/**
	 * The publisher finished this track and its last frame played. Its anchor still paces the other
	 * tracks, but it no longer places a timeline's playhead, so a finished tile follows the others.
	 */
	finish(): void {
		this.#clock.finish(this.#part);
	}

	/** Release this track's hold on the clock. */
	close(): void {
		this.#clock.end(this.#part);
		this.#clock.parts.update((parts) => parts.filter((part) => part !== this.#part));
	}
}

// The steps a group member's `budget` moves in: 100 ms, then each half again, so a swing of seconds
// crosses only a few of them.
const BUDGET_BASE = 100;
const BUDGET_RATIO = 1.5;
const budgetStep = (level: number): number => Math.ceil(BUDGET_BASE * BUDGET_RATIO ** Math.max(0, level));
// The lowest step at or above `ms`.
const budgetLevel = (ms: number): number => {
	let level = 0;
	while (budgetStep(level) < ms) level++;
	return level;
};

/** The playback clock: decides when each frame plays so audio and video stay together at the configured delay. */
export class Sync {
	/** The wired inputs, read-only. */
	readonly in: Readonlys<SyncInput>;
	/** The derived outputs, read-only. */
	readonly out: Readonlys<SyncOutput>;

	readonly #clock: Clock;
	/** The shared timeline epoch, incremented whenever playback is re-anchored. @internal */
	readonly epoch: Signal<number>;
	readonly #policy = new Signal<Delay>("auto");
	/** The effective delay setting for the audio observer and retention check. @internal */
	readonly policy: Getter<Delay> = this.#policy;
	/** Resolved playback mode, including the default. @internal */
	readonly mode: Getter<Mode>;
	/** Resolved historical playback speed, including the default. @internal */
	readonly speed: Getter<number>;
	/** When the historical clock was paused, if frozen. @internal */
	readonly paused: Getter<number | undefined>;
	/** Where historical playback opens. @internal */
	readonly origin: Getter<Origin>;
	/** Whether buffered startup has released the media consumers. @internal */
	readonly playing: Getter<boolean>;
	/**
	 * Whether startup anchored the clock on a playable span. A packet's arrival anchors history only
	 * provisionally. @internal
	 */
	readonly anchored: Getter<boolean>;

	#signals: Effect;

	constructor(props?: SyncProps) {
		this.#clock = new Clock(props);
		this.epoch = this.#clock.epoch;
		this.#signals = new Effect();
		this.in = this.#clock.in;
		this.mode = this.#clock.in.mode;
		this.speed = this.#clock.in.speed;
		this.paused = this.#clock.paused;
		this.origin = this.#clock.origin;
		this.out = this.#clock.out;
		this.playing = this.#clock.playing;
		this.anchored = new Derived([this.#clock.phase], (phase) => phase === "playing");

		let mode = this.mode.peek();
		this.#signals.run((effect) => {
			const next = effect.get(this.mode);
			effect.cleanup(() => this.reset());
			if (next === mode) return;
			mode = next;
			// Live playback has no origin, so switching to DVR opens at the oldest retained media,
			// unless a seek in the same turn chose where.
			this.#clock.origin.update((origin) =>
				next === "live" ? { start: Duration.ZERO, id: origin.id + 1 } : { ...origin, id: origin.id + 1 },
			);
		});
		this.#signals.run(this.#runInstant.bind(this));
		this.#signals.run(this.#runSpeed.bind(this));
		this.#signals.run(this.#runLink.bind(this));
		this.#signals.run(this.#runDelay.bind(this));
		this.#signals.run(this.#runMaxDelay.bind(this));
		this.#signals.run(this.#runBudget.bind(this));
		this.#signals.run(this.#runStartup.bind(this));
	}

	// Link to the timeline, if any, which then writes this clock's verdict. One from another copy of
	// this package shares none of this copy's state, so it can't take this member, which plays apart.
	#runLink(effect: Effect): void {
		const timeline = effect.get(this.in.timeline);
		if (!timeline) return;
		const verdict = this.#clock.verdict;
		if (!Timeline.is(timeline)) {
			const error = new Error("Watch.Sync: a timeline from another copy of @moq/watch can't take this member");
			verdict.set({ kind: "apart", error });
			effect.cleanup(() => verdict.set({ kind: "none" }));
			return;
		}
		effect.cleanup(timeline.join(this.#clock));
	}

	// The timeline whose delay applies, if one does: linked and taking this member, in step or waiting
	// to be. Read from the verdict pacing reads, so the delay never pairs a lock's absence with a stale
	// reading of whether the timeline applies.
	#applies(effect: Effect): Timeline | undefined {
		const verdict = effect.get(this.#clock.verdict);
		if (verdict.kind !== "waiting" && verdict.kind !== "joined") return undefined;
		const timeline = effect.get(this.in.timeline);
		return timeline && Timeline.is(timeline) ? timeline : undefined;
	}

	/**
	 * Open a track's hold on the clock: its playout target, startup span, arrivals, and paced frames.
	 * @internal
	 */
	track(props: TrackProps): Track {
		return new Track(this.#clock, props);
	}

	// Startup is data-driven: time passing cannot fill a missing track. The first picture still
	// travels through the ordinary renderer while the consumers wait for this shared gate.
	#runStartup(effect: Effect): void {
		const clock = this.#clock;
		effect.get(clock.epoch);
		const buffered = effect.get(clock.out.buffered);
		const delay = effect.get(clock.out.delay);
		const reference = effect.get(clock.out.reference);
		const spans = effect.get(clock.parts).flatMap((part) => {
			const span = part.props.startup && effect.get(part.props.startup);
			return span === undefined ? [] : [{ part, span }];
		});
		if (!buffered || spans.length === 0) {
			// History's arrivals anchor it only provisionally: with nothing to start, it has not started.
			const provisional = buffered && this.mode.peek() === "dvr" && clock.phase.peek() !== "playing";
			clock.phase.set(reference === undefined || provisional ? "idle" : "playing");
			return;
		}
		if (clock.phase.peek() === "playing") return;
		const ready = spans.flatMap(({ part, span }) => (span ? [{ part, span }] : []));
		const lead = (span: Span) => span.lead ?? Duration.ZERO;
		if (
			reference === undefined ||
			ready.length !== spans.length ||
			ready.some(({ span }) => !span.complete && span.end.add(lead(span)).saturatingSub(span.start).lt(delay))
		) {
			clock.phase.set("starting");
			return;
		}
		// The track whose opening sounds earliest holds the reference it anchors.
		const opens = (span: Span) => span.start.asMillis() - lead(span).asMillis();
		const earliest = ready.reduce((a, b) => (opens(b.span) < opens(a.span) ? b : a));
		// History opens at its origin: what a track holds before a seek's target only primes it.
		const origin = this.mode.peek() === "dvr" ? clock.origin.peek().start : Duration.ZERO;
		const first = opens(earliest.span) + origin.saturatingSub(earliest.span.start).asMillis();
		clock.owner = earliest.part;
		// Anchor at the retained opening, not at its arrival: startup may have waited on another track.
		// Every track's own anchor moves by the same offset, keeping the gaps between tracks that
		// playing would have held, so a later handoff moves the playhead only by that gap. An opening
		// whose output takes a while to sound comes due that much later.
		const anchored = (clock.paused.peek() ?? wall()) - first - delay.asMillis();
		for (const part of clock.parts.peek()) {
			if (part.anchor !== undefined) part.anchor += anchored - reference;
		}
		if (this.mode.peek() === "dvr") clock.rebase(anchored);
		else clock.out.reference.set(anchored);
		clock.settle();
		clock.phase.set("playing");
	}

	#runInstant(effect: Effect): void {
		this.#clock.out.instant.set(effect.get(this.mode) === "live" && effect.get(this.in.delay) === "instant");
	}

	#runSpeed(effect: Effect): void {
		this.#clock.setSpeed(checkSpeed(effect.get(this.speed)));
	}

	// Derive `buffered` / `maxDelay` from the resolved delay and the configured lookahead.
	#runMaxDelay(effect: Effect): void {
		const out = this.#clock.out;
		const delay = effect.get(out.delay);
		// "instant" holds nothing, so a configured lookahead doesn't apply.
		const lookahead = effect.get(out.instant) ? Duration.ZERO : effect.get(this.in.lookahead);

		const dvr = effect.get(this.mode) === "dvr";
		out.buffered.set(dvr || !lookahead.isZero());
		if (!dvr) {
			out.maxDelay.set(delay.add(lookahead));
			return;
		}
		// Even with no configured live lookahead, history needs a finite read-ahead window. A faster
		// playhead crosses it sooner, so it grows to last as long, up to the speed whole groups play at.
		const scale = Math.min(Math.max(effect.get(this.speed), 1), WHOLE_GROUP_SPEED);
		const ahead = lookahead.isZero() ? READ_AHEAD : lookahead;
		out.maxDelay.set(delay.mul(scale).add(ahead.max(ahead.min(READ_AHEAD).mul(scale))));
	}

	// The step `budget` sits at while in step with a timeline, kept between runs for its hysteresis.
	#step: number | undefined;

	// Derive `budget` from `maxDelay`: exact alone, in coarse steps while a timeline's playhead holds it.
	#runBudget(effect: Effect): void {
		const out = this.#clock.out;
		const max = effect.get(out.maxDelay);
		if (effect.get(this.#clock.verdict).kind !== "joined") {
			this.#step = undefined;
			out.budget.set(max);
			return;
		}
		const ms = max.asMillis();
		const step = this.#step;
		// Rise at once past the current step; fall only once a whole step below the one under it.
		// The fall threshold isn't clamped to the lowest step, so a delay hovering at it holds still too.
		const fall = BUDGET_BASE * BUDGET_RATIO ** ((step ?? 0) - 2);
		if (step === undefined || ms > budgetStep(step) || ms <= fall) this.#step = budgetLevel(ms);
		out.budget.set(Duration.millis(budgetStep(this.#step ?? 0)).max(max));
	}

	// A timeline replaces the member's local settings while it is joined, even before
	// ingress. Keep the local network estimate for anchor tracking, independent of how
	// far the member trails a slower sibling. Only standalone live playback eases.
	#runDelay(effect: Effect): void {
		const clock = this.#clock;
		const local = effect.get(this.in.delay);
		validateDelay(local);
		const dvr = effect.get(this.mode) === "dvr";
		// Once anchored, a burst from storage must not change playback speed or position.
		if (dvr && effect.get(clock.phase) === "playing") return;
		const timeline = dvr ? undefined : this.#applies(effect);
		const mode = timeline ? effect.get(timeline.in.delay) : local;
		this.#policy.set(mode);
		const { delay, network, output } = clock.target(effect, mode, timeline !== undefined);
		const verdict = effect.get(clock.verdict);
		const lock = verdict.kind === "joined" ? verdict.lock : undefined;
		const reference = lock === undefined ? undefined : effect.get(clock.out.reference);
		// A reference read on another clock says nothing about this one.
		const zero = zeroOf(effect.get(this.in.clock));
		if (zero !== undefined && zero !== this.#zero) this.#read = undefined;
		if (zero !== undefined) this.#zero = zero;
		if (lock === undefined) this.#read = undefined;
		else if (reference !== undefined) this.#read = reference;
		// A reading kept from before the tile was hidden says nothing of a playhead that moved past the
		// cap since, as to a camera far behind: it joins cold, at its need, until fresh frames arrive.
		const cap = timeline ? effect.get(timeline.in.cap).asMillis() : undefined;
		if (lock !== undefined && this.#read !== undefined && cap !== undefined && lock - this.#read > cap) {
			this.#read = undefined;
		}
		const held = lock === undefined || this.#read === undefined ? undefined : Math.max(0, lock - this.#read);
		clock.setDelay(
			held === undefined ? delay : Duration.millis(held),
			network,
			output,
			!timeline && !dvr && isAutoDelay(mode),
		);
	}

	/** Wait for the playhead to need more history, even before startup. @internal */
	waitForWindow(timestamp: Duration, signal: AbortSignal): Promise<boolean> {
		return this.#clock.wait(undefined, timestamp, signal);
	}

	/**
	 * Restart historical playback at `timestamp`, or at the next group when it falls between groups
	 * or before the oldest retained one. Requires DVR mode.
	 * A Broadcast follows the sought DVR origin when its `sync` input is wired to this instance.
	 */
	seek(timestamp: Duration): void {
		this.#seek({ start: timestamp });
	}

	/**
	 * Leave the current position without reading another yet, until a {@link seek} says where. The
	 * picture holds meanwhile.
	 * @internal
	 */
	hold(): void {
		this.#seek({ start: this.#clock.origin.peek().start, pending: true });
	}

	#seek(origin: Omit<Origin, "id">): void {
		if (this.mode.peek() !== "dvr") throw new Error("seeking requires DVR mode");
		const clock = this.#clock;
		clock.origin.update(({ id }) => ({ ...origin, id: id + 1 }));
		// The newest frame received belongs to the timeline being left.
		clock.out.timestamp.set(undefined);
		clock.reset();
	}

	/** Move a historical playhead that ran past `timestamp`, the end of the media, back onto it. @internal */
	clamp(timestamp: Duration): void {
		const clock = this.#clock;
		const now = this.now();
		if (this.mode.peek() !== "dvr" || !now?.gt(timestamp)) return;
		clock.moveTo(timestamp.asMillis(), this.speed.peek(), clock.paused.peek() ?? wall());
	}

	/** Freeze the historical clock, including outstanding presentation waits. @internal */
	pause(paused: boolean): void {
		const clock = this.#clock;
		const since = clock.paused.peek();
		if (paused && since === undefined) clock.paused.set(wall());
		if (!paused && since !== undefined) {
			const elapsed = wall() - since;
			clock.out.reference.update((ref) => (ref === undefined ? undefined : ref + elapsed));
			clock.line.update((line) => line && { ...line, at: line.at + elapsed });
			clock.paused.set(undefined);
		}
	}

	// In step with a timeline, the reference its last arrivals held: kept while its own restarts, as
	// a hidden tile's does, so its delay keeps following the lock and a new subscription joins the
	// live edge as far behind as it will play, rather than at its own target, which would hold its
	// first picture until the playhead came.
	#read: number | undefined;
	// The PTS zero of the clock `#read` was read on.
	#zero: number | undefined;

	/**
	 * Re-anchor playback to the first frame received after an interruption. Every frame already received
	 * belongs to the previous timeline. Declared pauses keep their buffered audio and do not call reset.
	 */
	reset(): void {
		this.#clock.reset();
	}

	/**
	 * The PTS that should be rendering right now, derived from the reference and delay; zero until
	 * media time zero's turn. Undefined before ingress or while buffered startup is filling; in step
	 * with a group, its playhead places it before anything is received.
	 */
	now(): Duration | undefined {
		return this.#clock.now();
	}

	/**
	 * Audio's target position in milliseconds, including the whole delay while presentation eases onto it.
	 * Negative before the opening is due.
	 * @internal
	 */
	position(): number | undefined {
		return this.#clock.position();
	}

	/**
	 * What a step of {@link Sync.position} follows, in milliseconds: the group's playhead while in step
	 * with one, else the reference. A move of it steps the position by as much the other way.
	 * @internal
	 */
	anchor(): number | undefined {
		return this.#clock.anchor();
	}

	/** Stop and release everything this holds. */
	close() {
		this.#clock.closed.set(true);
		this.#signals.close();
	}
}
