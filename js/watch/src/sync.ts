import { Duration, Instant, now, sleep } from "@moq/clock";
import { Container } from "@moq/hang";
import type * as Catalog from "@moq/hang/catalog";
import { Derived, Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";

/**
 * How far playback trails the live edge.
 *
 * `"auto"` (the default) holds the largest playout target the registered decoders measure from how
 * late their frames arrive (see doc/concept/audio-jitter.md), at most 10 s. A `Duration` fixes the
 * delay at exactly that value and disables adaptation.
 *
 * `"instant"` drops the buffer and the pacing together: nothing is held, and the wait before
 * presenting a frame never sleeps, so it presents as soon as it exists. It also overrides
 * {@link SyncInput.lookahead}, since holding a lookahead would contradict holding nothing. Audio is
 * off: a ring with no depth underruns, so the audio decoder unsubscribes and flushes its ring.
 */
export type Delay = "instant" | "auto" | Duration;

/** The default {@link SyncInput.stretch}: how far live audio may trail the clock before it skips onto it. @internal */
export const STRETCH = Duration.millis(200);

/** The most an `"auto"` delay holds, and how far catalog `warmup` reaches back. @internal */
export const DELAY_MAX = Container.DELAY_MAX;

// How long a track's arrivals must all trail its anchor before the anchor follows them later: the
// estimator's window, so the clock and the target measure lateness against the same fastest frame.
const FOLLOW = 2000;

// How many arrival instants, spread over a whole `FOLLOW` window, show a timeline's arrivals have
// settled: more than a link that stalls after its first frame delivers, as few as a source sending
// one burst per GOP does. An instant counts only `SPREAD` after the last one counted, so frames
// landing a tick apart after a stall count once, and the instants cover the window rather than its end.
const SETTLE = 3;
const SPREAD = FOLLOW / (SETTLE - 1);

/** Signals the sync reads. */
export type SyncInput = {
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
	 * frame is a poster until every enabled media track holds the resolved delay; `lookahead` is
	 * the most held ahead, not the amount required to start.
	 */
	lookahead: Getter<Duration>;

	/**
	 * How far audio may trail the clock before it skips onto it (default: 200 ms).
	 *
	 * Within this, audio that falls behind the clock, as after a stall, speeds up until it is back on
	 * it; past it, audio skips onto the clock, as video does. Audio that leads the clock by more than
	 * this, as a rise in the delay leaves it, waits for it in silence. A buffered player already keeps its
	 * whole lookahead, so audio skips only past the larger of the two. This sizes nothing else: the
	 * audio subscription reaches 2 s past the delay whatever it is set to.
	 *
	 * Zero turns the time stretch off: received audio plays unaltered, late audio is skipped, an
	 * underrun is silence, and drift against the publisher's clock is corrected by a small skip or
	 * pad. Video is unaffected either way: it stays on the clock.
	 */
	stretch: Getter<Duration>;

	/**
	 * A shared {@link Sync} to play in step with, or none to play alone (the default).
	 *
	 * Every sync linked to one shared sync is a member of its group: they present the same capture
	 * instant together, placed on one timeline through each one's {@link SyncInput.clock}. The shared
	 * sync's `delay` and {@link SyncInput.cap} apply instead of the member's: an `"auto"` group holds
	 * each member's own measured target, a fixed group delay replaces it. A member with no clock, or
	 * that can't stay in step within the cap, plays alone on this sync and reads
	 * {@link SyncOutput.outOfSync}. A member set to `"instant"` or a nonzero lookahead is refused with
	 * {@link SyncOutput.error}, since a shared timeline can honor neither, and so is every member of a
	 * shared sync that plays tracks of its own or is a member itself, as another player's `sync`, or
	 * comes from another copy of this package.
	 */
	sync: Getter<Sync | undefined>;

	/**
	 * The broadcast's catalog `sync.clock`, which places this member on its group's timeline: `null`
	 * once a catalog without one arrived, so the member plays apart from its first subscription
	 * rather than after its first frame; undefined while no catalog is known.
	 */
	clock: Getter<Catalog.Clock | null | undefined>;

	/**
	 * As a group: the most a member may trail its own fastest arrival to stay in step (default: 10 s).
	 * Members that can't fit within it play alone rather than slow the others down. Ignored on a member,
	 * which follows its group's.
	 */
	cap: Getter<Duration>;

	/**
	 * As a member: whether it shows video (default: true). Members showing video place the group's
	 * playhead; one playing only audio follows it, or plays alone when it can't, and places it only
	 * where no member shows video; one receiving nothing, as captions alone, always follows it.
	 * `Player` passes what its tile shows; a member built without one passes it too.
	 */
	video: Getter<boolean>;
};

/** Constructor options for {@link Sync}. */
export type SyncProps = Inputs<SyncInput>;

/** Signals the sync derives. */
export type SyncOutput = {
	// Derived: whether the delay is "instant". Numeric and "auto" delays share `false`, so readers
	// that only care about the mode don't rerun when the number changes.
	instant: Getter<boolean>;

	/**
	 * The earliest time we've received a frame, relative to its timestamp: arrival minus timestamp
	 * in milliseconds, an offset that is negative when the timestamps run ahead of the local clock.
	 * This will keep being updated as we catch up to the live playhead then will be relatively static,
	 * moving later only after a lasting step in path delay (see doc/concept/audio-jitter.md).
	 * Each track holds its own part of it; see `Track.reset()`.
	 *
	 * @internal Read by the audio buffer.
	 */
	reference: Getter<number | undefined>;

	// The resolved delay from the live edge to the playhead: the configured number, or in "auto" the
	// largest registered playout target, at most DELAY_MAX. Zero for "instant". In step with a group,
	// whatever puts the reference at the group's playhead, which moves with the reference.
	delay: Getter<Duration>;

	// The media timestamp of the most recently received frame.
	timestamp: Getter<Duration | undefined>;

	// Derived: true when a lookahead is configured. Buffered playback lets the reference stay
	// anchored so future-dated frames build up, re-anchoring (skipping ahead) only once they
	// would sit further than `maxDelay` ahead of the playhead. See `reset()`.
	buffered: Getter<boolean>;

	// Derived: `delay + lookahead`, the furthest a held frame may sit ahead of the playhead. Bounds the
	// container consumer, and the transport subscription through `budget`, which equals it alone and
	// sits above it in step with a group. Always finite.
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
	 * Whether this is linked to a shared {@link SyncInput.sync} yet plays alone: it has no `clock`, the group
	 * refused it, or the group's timeline sits outside the delay it can hold within the cap. It
	 * rejoins on its own once it fits again. False when not grouped.
	 */
	outOfSync: Getter<boolean>;

	/** Why the group refused this member, as for an `"instant"` delay or a nonzero lookahead. */
	error: Getter<Error | undefined>;
};

/**
 * What a track holds from the opening of its timeline, and how long its output takes to sound the
 * opening once released, which counts toward the delay and holds the opening's turn back as long.
 * `complete` once the publisher finished the track, so nothing extends it and it is ready however short.
 * @internal
 */
export type Span = { start: Duration; end: Duration; lead?: Duration; complete?: boolean };

/** What a track holds in the shared clock. @internal */
export type TrackProps = {
	/** The track's "auto" playout target, unset until it has one. */
	target: Getter<Duration | undefined>;
	/** For buffered startup: undefined is inactive, null is selected but has no playable span yet. */
	startup?: Getter<Span | null | undefined>;
};

/** What one track holds in the clock. @internal */
export type Part = {
	props: TrackProps;
	// Bumped whenever this track's timeline ends, so its parked frames drop.
	epoch: Signal<number>;
	// The reference this track's own arrivals hold on its current timeline.
	anchor?: number;
	// The furthest playhead this track's own skips jumped to, restored when it takes the reference.
	floor?: number;
	// The window of arrivals that decides whether the anchor follows a lasting step later.
	window?: Window;
	// The anchor when it last dropped far enough to restart the wait for its timeline to settle.
	mark?: number;
	// The clock's settle evidence for this track's own arrivals alone, by the same rule: what a handoff
	// of the reference to it reads.
	evidence?: Evidence;
};

/**
 * Settle evidence: the arrival its wait began at (the timeline's first, or the anchor's last drop of
 * more than half the need), the last instant counted, how many were counted, and the latest arrival.
 * @internal
 */
type Evidence = { since: number; counted: number; instants: number; latest: number };

// Whether `evidence` shows its arrivals settled: `SETTLE` instants `SPREAD` apart over a whole window.
const steady = (evidence: Evidence | undefined): boolean =>
	evidence !== undefined && evidence.latest - evidence.since >= FOLLOW && evidence.instants >= SETTLE;

/** A window of one track's arrivals: when it opened and the earliest reference among them. @internal */
type Window = { start: number; least: number };

/**
 * Where the clock's current timeline stands. `idle` has not played and holds nothing back: it is
 * unanchored, or anchored with no buffered startup. `starting` holds the media consumers until every
 * startup span fills. `playing` has played, so turning on a lookahead does not start it over.
 * @internal
 */
export type Phase = "idle" | "starting" | "playing";

// The monotonic clock in milliseconds, the unit the reference offsets are kept in.
const wall = (): number => millis(now());
const millis = (at: Instant): number => at.since(Instant.ZERO).asMillis();

/** The state a {@link Sync} and its track handles share. @internal */
export class Clock {
	readonly in: Readonlys<SyncInput>;
	readonly out = {
		instant: new Signal<boolean>(false),
		reference: new Signal<number | undefined>(undefined),
		delay: new Signal<Duration>(Duration.ZERO),
		timestamp: new Signal<Duration | undefined>(undefined),
		buffered: new Signal<boolean>(false),
		maxDelay: new Signal<Duration>(Duration.ZERO),
		budget: new Signal<Duration>(Duration.ZERO),
		outOfSync: new Signal<boolean>(false),
		error: new Signal<Error | undefined>(undefined),
	};

	readonly parts = new Signal<Part[]>([]);
	readonly phase = new Signal<Phase>("idle");
	// Whether the media consumers are released.
	readonly playing = new Derived([this.phase], (phase) => phase !== "starting");

	// Bumped by every `reset()`. A frame that waited across a bump belongs to the previous timeline,
	// even when the next frame restores the same reference value.
	readonly epoch = new Signal(0);

	// Bumped with every new timeline, and when a departing track hands the reference to a later anchor,
	// whose arrivals may still be a backlog: a group judges its member's place over again from then.
	readonly timeline = new Signal(0);

	// The furthest playhead a skip has jumped to on this timeline. A frame below it was passed over.
	floor: number | undefined;

	// In step with a group: the group's playhead, as a reference with no delay behind it. Pacing reads
	// it instead of the reference and delay, so a reference that moves leaves the playhead alone.
	// Written only by the group's verdict on this member.
	readonly lock = new Signal<number | undefined>(undefined);

	// The delay this would hold with no group playhead to follow: the group's fixed delay while one
	// applies, else its own resolved delay. What it holds before the group places it, and what a
	// lasting step in its path delay is measured against.
	readonly need = new Signal<Duration>(Duration.ZERO);

	// Whether the current timeline's arrivals have settled: arrivals at `SETTLE` instants `SPREAD`
	// apart, spanning a whole `FOLLOW` window passed with no track's anchor dropping in total by more than
	// half the need, as a join's backlog makes it drop while it drains toward the live edge, however
	// slowly. Evidence the reference stopped moving, not time elapsed: a link that stalls after its
	// first frame has too few instants to show it, and a source sending sparse bursts, as GOP-sized
	// fragments, settles once enough of them agree. Cleared with the reference.
	readonly settled = new Signal(false);
	// The arrival at which the current timeline began or its anchors last dropped that much, the
	// last instant counted, and how many instants were counted since that drop.
	#drop: number | undefined;
	#last: number | undefined;
	#instants = 0;

	// Releases parked waits on `close()`.
	readonly closed = new Signal(false);

	// The track whose arrivals set the reference, which releases it when its timeline ends.
	owner?: Part;

	constructor(props?: SyncProps) {
		if (props && "buffer" in props) throw new Error("Watch.Sync: `buffer` was renamed to `lookahead`");
		this.in = {
			delay: getter(props?.delay ?? ("auto" as Delay)),
			lookahead: getter(props?.lookahead ?? Duration.ZERO),
			stretch: getter(props?.stretch ?? STRETCH),
			sync: getter(props?.sync),
			clock: getter(props?.clock),
			cap: getter(props?.cap ?? DELAY_MAX),
			video: getter(props?.video ?? true),
		};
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
	// need, as after a lasting increase in path delay. The need, not the delay: in step with a group,
	// the delay also holds the gap to the slowest member, which would hide a step up to half of it.
	// Reports whether the anchor moved.
	follow(part: Part, at: number, ref: number): boolean {
		const window = part.window;
		if (!window) {
			part.window = { start: at, least: ref };
			return false;
		}
		window.least = Math.min(window.least, ref);
		if (at - window.start < FOLLOW) return false;

		// The arrival that closes a window counts in it and opens the next.
		part.window = { start: at, least: ref };
		if (part.anchor === undefined || window.least - part.anchor <= this.need.peek().asMillis() / 2) {
			return false;
		}
		part.anchor = window.least;
		part.mark = window.least;
		return true;
	}

	received(part: Part, timestamp: Duration, arrival: Instant): boolean {
		this.out.timestamp.update((current) => (current === undefined || timestamp.gt(current) ? timestamp : current));
		const ref = millis(arrival) - timestamp.asMillis();
		const current = this.out.reference.peek();
		const before = part.anchor;
		part.anchor = this.fold(part.anchor, ref);
		// A track's first arrival, or its anchor dropping in total more than half the need, restarts the
		// wait for the arrivals to settle; enough instants spread over a whole window without either
		// settles them.
		const at = millis(arrival);
		if (this.#last === undefined || at - this.#last >= SPREAD) {
			this.#last = at;
			this.#instants++;
		}
		const evidence = before === undefined ? undefined : part.evidence;
		if (evidence) {
			if (at - evidence.counted >= SPREAD) {
				evidence.counted = at;
				evidence.instants++;
			}
			evidence.latest = at;
		}
		if (before === undefined || part.mark === undefined) part.mark = part.anchor;
		if (before === undefined || part.mark - part.anchor > this.need.peek().asMillis() / 2) {
			part.mark = part.anchor;
			part.evidence = { since: at, counted: at, instants: 1, latest: at };
			this.#drop = at;
			this.#last = at;
			this.#instants = 1;
		} else if (this.#drop !== undefined && at - this.#drop >= FOLLOW && this.#instants >= SETTLE) {
			this.settled.set(true);
		}
		// Startup holds the opening still, so only a playing clock follows a step.
		const followed = this.playing.peek() && this.follow(part, millis(arrival), ref);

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

		// In step with a group, the playhead is the group's: an earlier reference leaves it alone, so
		// nothing skips.
		if (this.lock.peek() !== undefined) return late;

		// The playhead now sits at `timestamp - cap`, plus however long this frame waited between
		// ingress and here. "instant" has no cap, so every newer frame would pass over whatever is
		// still decoding; it presents frames as they exist instead.
		if (this.in.delay.peek() !== "instant") {
			const floor = wall() - reference - this.out.delay.peek().asMillis();
			if (this.floor === undefined || floor > this.floor) this.floor = floor;
			if (part.floor === undefined || floor > part.floor) part.floor = floor;
		}
		return late;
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
	// `current`, since every other track's arrivals already folded into it.
	handoff(current: number): void {
		const earliest = this.earliest();
		if (earliest?.anchor === undefined) return;
		this.owner = earliest;
		if (earliest.anchor > current) this.out.reference.set(earliest.anchor);
	}

	// The playhead as a reference with no delay behind it: the group's while in step with one, else
	// `reference` plus the delay. A frame at `timestamp` is due at `base + timestamp`.
	base(reference: number): number {
		return this.lock.peek() ?? reference + this.out.delay.peek().asMillis();
	}

	// End one track's timeline: its parked frames drop and it releases its part of the reference.
	end(part: Part): void {
		part.epoch.update((epoch) => epoch + 1);
		part.anchor = undefined;
		part.floor = undefined;
		part.window = undefined;
		if (this.owner !== part) return;

		// The earliest remaining track holds the reference, else the next frame anchors a new one.
		const earliest = this.earliest();
		this.owner = earliest;
		if (earliest?.anchor === undefined) {
			this.unanchor();
			return;
		}
		const current = this.out.reference.peek();
		const reference = earliest.anchor;
		this.out.reference.set(reference);
		// A later anchor is the survivor's own. Until its own arrivals settle, by the clock's rule, it may
		// still be a backlog, as when a tile's audio restarts just after its picture returns, or a link
		// stalls through it: they settle again before it places anything. One whose arrivals settled,
		// as a tile's video when its audio is muted, already showed where it plays.
		const evidence = earliest.evidence;
		if (current !== undefined && reference > current && evidence && !steady(evidence)) {
			this.restart(evidence.latest);
		}

		// The floor marked frames a skip on the departed track's reference passed over. Moving back
		// to the survivor's puts its frames ahead of the playhead again, except those its own skips
		// passed over; moving forward is a skip.
		this.floor = earliest.floor;
		if (this.lock.peek() !== undefined) return;
		if (current !== undefined && reference < current && this.in.delay.peek() !== "instant") {
			this.floor = wall() - reference - this.out.delay.peek().asMillis();
		}
	}

	// Start the wait for this timeline's arrivals to settle over, from `at`, and have a group judge the
	// member's place again.
	restart(at: number): void {
		this.settled.set(false);
		this.#drop = at;
		this.#last = at;
		this.#instants = 1;
		this.timeline.update((timeline) => timeline + 1);
	}

	// Clear the reference so the next frame anchors a new timeline. Every parked frame belongs to
	// the old one.
	unanchor(): void {
		for (const part of this.parts.peek()) part.window = undefined;
		this.epoch.update((epoch) => epoch + 1);
		this.timeline.update((timeline) => timeline + 1);
		this.floor = undefined;
		this.owner = undefined;
		this.phase.set(this.out.buffered.peek() ? "starting" : "idle");
		this.settled.set(false);
		this.#drop = undefined;
		this.#last = undefined;
		this.#instants = 0;
		this.out.reference.set(undefined);
	}

	reset(): void {
		for (const part of this.parts.peek()) {
			part.anchor = undefined;
			part.floor = undefined;
		}
		this.unanchor();
	}

	presentable(timestamp: Duration): boolean {
		return this.out.reference.peek() !== undefined && !this.skipped(timestamp);
	}

	// Whether a playhead skip on this timeline passed over `timestamp`.
	skipped(timestamp: Duration): boolean {
		return this.floor !== undefined && timestamp.asMillis() < this.floor;
	}

	now(): Duration | undefined {
		const position = this.position();
		// Media time is nonnegative, so a playhead before the first frame's turn reads as zero.
		return position === undefined ? undefined : Duration.millis(Math.max(0, position));
	}

	// What a step of `position()` follows: the group's playhead while in step with one, which a move
	// of the reference leaves alone, else the reference.
	anchor(): number | undefined {
		return this.lock.peek() ?? this.out.reference.peek();
	}

	// The media time due now in milliseconds, negative before media zero's turn.
	position(): number | undefined {
		if (!this.playing.peek()) return undefined;
		// In step with a group, its playhead places this member's media time, received anything or not.
		const lock = this.lock.peek();
		if (lock !== undefined) return wall() - lock;
		const reference = this.out.reference.peek();
		if (reference === undefined) return undefined;
		return wall() - this.base(reference);
	}

	async wait(part: Part, timestamp: Duration, signal?: AbortSignal): Promise<boolean> {
		const epoch = this.epoch.peek();
		const own = part.epoch.peek();

		for (;;) {
			// Closing or aborting wakes the sleep below, so frames parked here leave.
			if (this.closed.peek() || signal?.aborted) return false;

			// A reset clears the reference, so an unanchored frame predates the current timeline.
			const reference = this.out.reference.peek();
			if (reference === undefined || this.epoch.peek() !== epoch || this.skipped(timestamp)) return false;
			if (part.epoch.peek() !== own) return false;

			// A zero delay still sleeps: the sleep comes from the reference, which holds an early frame
			// until its timestamp comes up. "instant" is the only thing that skips the wait itself.
			// Peek the input, not `out.instant`, which lags a same-turn change until effects flush.
			if (this.in.delay.peek() === "instant") return true;

			if (!this.playing.peek()) {
				await this.sleep(part, undefined, signal);
				continue;
			}

			// NOTE: This function runs in parallel for each frame.
			const sleep = this.base(reference) + timestamp.asMillis() - wall();

			// Skip the timer for small sleeps; the host's timer resolution (~4ms) would overshoot.
			if (sleep < 5) return true;

			await this.sleep(part, sleep, signal);
		}
	}

	// Sleeps for `ms`, or wakes early once anything the sleep was computed from changes or `signal`
	// aborts. Releases every listener either way: frames sleep once each, so a listener left on a
	// signal that never changes would pile up for the life of the player.
	sleep(part: Part, ms: number | undefined, signal?: AbortSignal): Promise<void> {
		return new Promise((resolve) => {
			const timer = new AbortController();
			const wake = () => {
				timer.abort();
				for (const dispose of disposes) dispose();
				resolve();
			};
			if (ms !== undefined) void sleep(Duration.millis(ms), { signal: timer.signal }).then(wake, () => {});
			// In step with a group, the frame is due at the lock alone: the delay and reference that move
			// with every move of the group's playhead don't change when it is, so they don't wake it. A
			// reference cleared is a new timeline, which the epoch wakes it for.
			const paced =
				this.lock.peek() === undefined ? [this.out.delay.changed(wake), this.out.reference.changed(wake)] : [];
			const disposes = [
				...paced,
				this.in.delay.changed(wake),
				this.lock.changed(wake),
				this.epoch.changed(wake),
				this.closed.changed(wake),
				this.phase.changed(wake),
				part.epoch.changed(wake),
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
		this.#part = { props, epoch: new Signal(0) };
		clock.parts.update((parts) => [...parts, this.#part]);
	}

	/** Fold a received frame into the clock and report whether it arrived too late for its turn. */
	received(timestamp: Duration, arrival: Instant = now()): boolean {
		return this.#clock.received(this.#part, timestamp, arrival);
	}

	/**
	 * Whether a frame at `timestamp` is anchored on the current timeline and ahead of any skip, so it
	 * may still present. Advisory, for showing a frame early; {@link Track.wait} decides on its own.
	 */
	presentable(timestamp: Duration): boolean {
		return this.#clock.presentable(timestamp);
	}

	/**
	 * Sleep until it's time to render this frame, then resolve whether to present it.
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

	/** Release this track's hold on the clock. */
	close(): void {
		this.#clock.end(this.#part);
		this.#clock.parts.update((parts) => parts.filter((part) => part !== this.#part));
	}
}

/**
 * The group's call on one member: `waiting` before the group has a playhead or the member a clock,
 * `joined` to play at the group's playhead, given as `lock` in the member's own reference domain,
 * `alone` when that is out of its reach, `apart` when it has no place on the timeline at all
 * (playing media without a clock, or refused), which owes nothing to come back.
 */
type Verdict = { kind: "waiting" } | { kind: "joined"; lock: number } | { kind: "alone" } | { kind: "apart" };

/**
 * Where a member stands with its group, decided by the group's pass alone. `placed` places the
 * playhead from its arrivals on the clock and timeline (`zero`, `epoch`) it was placed on, until
 * that timeline ends, it stops showing video, or its clock changes. Anything else is `new`: it
 * follows the playhead without moving it until its arrivals settle, so the backlog a tile joins,
 * returns or restarts on drags no one. `judged` is the timeline on which its arrivals were found
 * in step or not, after which they no longer read as a backlog.
 */
type Standing = { kind: "new"; judged?: number } | { kind: "placed"; zero: number; epoch: number; place: number };

/**
 * A member of a group. The group reads the member's own sync first hand, every input in the one
 * pass that places the playhead, so no value it reads lags another it pairs it with. Its standing
 * is the group's, written only by that pass, and its verdict, which the member applies.
 */
type Member = {
	sync: Sync;
	verdict: Signal<Verdict>;
	standing: Standing;
	// Whether it held the playhead the last pass placed: only such a member counts as already in step
	// on a tie, not one that merely followed it, as a hidden tile does.
	holding: boolean;
	// The PTS zero its current timeline is read on, kept while its catalog is gone for now.
	zero?: number;
};

/**
 * The group's playhead offset: the latest each member wants to trail is `place + cap`, the
 * earliest `place + target`. Picks the offset inside the most members' spans, so one member whose
 * clock is far off is the one left out rather than everyone else. On a tie, the spans holding the
 * most members already in step win, so one coming back can't push out those it would have to fit
 * with; then those holding the member that linked first: which of two clocks is wrong can't be
 * told, but the page can put the one it trusts first. Between the same holders, the earlier offset
 * wins, which costs the least delay.
 */
function playhead(spans: Reach[]): { at: number; holds: Set<number> } | undefined {
	let best: { at: number; holds: Set<number>; rank: number[] } | undefined;
	for (const [by, { lo: at }] of spans.entries()) {
		const holds = holders(spans, at, by);
		let joined = 0;
		let first = spans.length;
		for (const index of holds) {
			if (spans[index].joined) joined++;
			first = Math.min(first, index);
		}
		// Higher ranks first, entry by entry: most holders, most in step, first linked, earliest.
		const rank = [holds.size, joined, -first, -at];
		const previous = best?.rank;
		const i = previous ? rank.findIndex((value, j) => value !== previous[j]) : -1;
		if (!previous || (i >= 0 && rank[i] > previous[i])) best = { at, holds, rank };
	}
	return best && { at: best.at, holds: best.holds };
}

/**
 * One placing member's span on the group's timeline: the earliest playhead it can hold, `lo`, the
 * latest within the cap, `hi`, and the latest with a tenth of its slack to spare, `tight`.
 * `returning` when it was out of step at the last call.
 */
type Reach = { lo: number; hi: number; tight: number; joined: boolean; returning: boolean };

// The spans that hold a playhead at `at`, the earliest of span `by`. One coming back counts only
// where it keeps a tenth of its slack under the cap; and where it would move the others, as at its
// own earliest playhead, only where every holder keeps that much: otherwise a slow member hovering
// at the cap would drag the others' delay to the cap and let go of it with every small change.
// Reads no verdict but the last, so a pass that places the playhead from it settles at once.
function holders(spans: Reach[], at: number, by: number): Set<number> {
	const holds = new Set<number>();
	for (const [index, span] of spans.entries()) {
		if (span.lo <= at && at <= (span.returning ? span.tight : span.hi)) holds.add(index);
	}
	if (spans[by].returning && ![...holds].every((index) => at <= spans[index].tight)) {
		for (const index of holds) if (spans[index].returning) holds.delete(index);
	}
	return holds;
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
	/** Whether buffered startup has released the media consumers. @internal */
	readonly playing: Getter<boolean>;

	// The largest registered playout target, at most DELAY_MAX: the "auto" delay alone, and what this
	// asks of a group.
	#target = new Signal<Duration>(Duration.ZERO);
	// As a member: why the group refuses it, which `out.error` reports.
	#reason: string | undefined;
	// As a group: its members, in the order they joined.
	#members = new Signal<Member[]>([]);

	/**
	 * Whether a group's delay applies: linked to an open shared sync that takes it, and not out of
	 * step, which includes before its first frame. The latency controls show the delay then but don't
	 * set it; refused, out of step, or once the group closes, the member plays alone at its own, which
	 * they set again.
	 * @internal
	 */
	readonly grouped: Getter<boolean>;
	#grouped = new Signal(false);

	// Created after the clock, which refuses a renamed input before anything needs closing.
	#signals: Effect;

	constructor(props?: SyncProps) {
		this.#clock = new Clock(props);
		this.#signals = new Effect();
		this.in = this.#clock.in;
		this.out = this.#clock.out;
		this.playing = this.#clock.playing;
		this.grouped = this.#grouped;

		this.#signals.run(this.#runInstant.bind(this));
		this.#signals.run(this.#runTarget.bind(this));
		this.#signals.run(this.#runRefusal.bind(this));
		this.#signals.run(this.#runMember.bind(this));
		this.#signals.run(this.#runPlayhead.bind(this));
		this.#signals.run(this.#runDelay.bind(this));
		this.#signals.run(this.#runMaxDelay.bind(this));
		this.#signals.run(this.#runBudget.bind(this));
		this.#signals.run(this.#runStartup.bind(this));
		this.#signals.run(this.#runGrouped.bind(this));
	}

	#runGrouped(effect: Effect): void {
		this.#grouped.set(this.#applies(effect) !== undefined);
	}

	// The group whose delay applies, if one does: linked, open, taking this member, and not out of
	// step with it. Read straight from the signals the group's verdict writes together with the lock,
	// so the delay never pairs a lock's absence with a stale reading of whether the group applies.
	#applies(effect: Effect): Sync | undefined {
		const group = effect.get(this.in.sync);
		if (!group || !(#clock in group) || effect.get(group.#clock.closed)) return undefined;
		if (effect.get(this.out.error) || effect.get(this.out.outOfSync)) return undefined;
		return group;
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
			clock.phase.set(reference === undefined ? "idle" : "playing");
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
		const first = opens(earliest.span);
		clock.owner = earliest.part;
		// Anchor at the retained opening, not at its arrival: startup may have waited on another track.
		// Every track's own anchor moves by the same offset, keeping the gaps between tracks that
		// playing would have held, so a later handoff moves the playhead only by that gap. An opening
		// whose output takes a while to sound comes due that much later.
		const anchored = wall() - first - delay.asMillis();
		for (const part of clock.parts.peek()) {
			if (part.anchor !== undefined) part.anchor += anchored - reference;
		}
		clock.out.reference.set(anchored);
		clock.phase.set("playing");
	}

	#runInstant(effect: Effect): void {
		this.#clock.out.instant.set(effect.get(this.in.delay) === "instant");
	}

	// Derive `buffered` / `maxDelay` from the resolved delay and the configured lookahead.
	#runMaxDelay(effect: Effect): void {
		const out = this.#clock.out;
		const delay = effect.get(out.delay);
		// "instant" holds nothing, so a configured lookahead doesn't apply.
		const lookahead = effect.get(out.instant) ? Duration.ZERO : effect.get(this.in.lookahead);

		out.buffered.set(!lookahead.isZero());
		out.maxDelay.set(delay.add(lookahead));
	}

	// The step `budget` sits at while in step with a group, kept between runs for its hysteresis.
	#step: number | undefined;

	// Derive `budget` from `maxDelay`: exact alone, in coarse steps while a group's playhead holds it.
	#runBudget(effect: Effect): void {
		const out = this.#clock.out;
		const max = effect.get(out.maxDelay);
		if (effect.get(this.#clock.lock) === undefined) {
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

	// The deepest track's target. See doc/concept/audio-jitter.md for how a target is measured.
	#runTarget(effect: Effect): void {
		let target = Duration.ZERO;
		for (const { props } of effect.get(this.#clock.parts)) {
			target = target.max(effect.get(props.target) ?? Duration.ZERO);
		}
		// Capped once, on the resolved delay, so audio and video stay on one clock. The
		// subscription's live join max follows it.
		this.#target.set(target.min(DELAY_MAX));
	}

	// The need and the delay behind the reference. A fixed delay is taken literally and "auto" holds
	// the deepest track's target, so every track plays from one clock. While a group's delay applies,
	// as before its first frame, its mode replaces the member's own, so the member joins the live edge
	// as far behind as it will play. In step with the group, the delay is whatever puts the reference
	// at its playhead.
	#runDelay(effect: Effect): void {
		const clock = this.#clock;
		let mode = effect.get(this.in.delay);
		const group = this.#applies(effect);
		if (group) mode = effect.get(group.in.delay);
		let need = Duration.ZERO;
		if (Duration.is(mode)) need = mode;
		else if (mode === "auto") need = effect.get(this.#target);
		clock.need.set(need);

		const lock = effect.get(clock.lock);
		const reference = lock === undefined ? undefined : effect.get(clock.out.reference);
		// A reference read on another clock says nothing about this one.
		const catalog = effect.get(this.in.clock);
		const zero = catalog ? (catalog.wall * 1000) / catalog.timescale : undefined;
		if (zero !== undefined && zero !== this.#zero) this.#read = undefined;
		if (zero !== undefined) this.#zero = zero;
		if (lock === undefined) this.#read = undefined;
		else if (reference !== undefined) this.#read = reference;
		const held = lock === undefined || this.#read === undefined ? undefined : Math.max(0, lock - this.#read);
		clock.out.delay.set(held === undefined ? need : Duration.millis(held));
	}

	// In step with a group, the reference its last arrivals held: kept while its timeline restarts, as
	// a hidden tile's does, so its delay keeps following the lock and a new subscription joins the
	// live edge as far behind as it will play, rather than at its own target, which would hold its
	// first picture until the playhead came.
	#read: number | undefined;
	// The PTS zero of the clock `#read` was read on.
	#zero: number | undefined;

	// Why the group refuses this member, if it does. Kept while the reason holds, so a change
	// elsewhere in the group doesn't report it again.
	#runRefusal(effect: Effect): void {
		const group = effect.get(this.in.sync);
		let reason: string | undefined;
		// Another copy of this package, as a second bundle's, shares none of this copy's state.
		if (group && !(#clock in group))
			reason = "Watch.Sync: a group from another copy of @moq/watch can't take this member";
		else if (group && !effect.get(group.#clock.closed)) reason = this.#refused(effect, group);
		if (reason === this.#reason) return;
		this.#reason = reason;
		this.#clock.out.error.set(reason === undefined ? undefined : new Error(reason));
	}

	// Join the group, if any: offer this member's place on the group's timeline, and play where the
	// group's verdict puts it.
	#runMember(effect: Effect): void {
		const out = this.#clock.out;
		const group = effect.get(this.in.sync);
		// A closed shared sync places no playhead: its members play alone, as if unlinked.
		if (!group) return;
		// Another copy's group refuses this member, which then plays alone, flagged like any refusal.
		if (!(#clock in group)) {
			effect.set(out.outOfSync, true, false);
			return;
		}
		if (effect.get(group.#clock.closed)) return;

		// Registered once per group, so it keeps its place in line and any margin it owes while its
		// clock or refusal changes.
		const member: Member = {
			sync: this,
			verdict: new Signal<Verdict>({ kind: "waiting" }),
			standing: { kind: "new" },
			holding: false,
		};
		group.#members.update((members) => [...members, member]);
		effect.cleanup(() => group.#members.update((members) => members.filter((other) => other !== member)));

		effect.run((nested) => {
			const verdict = nested.get(member.verdict);
			nested.set(out.outOfSync, verdict.kind === "alone" || verdict.kind === "apart", false);
			if (verdict.kind === "joined") nested.set(this.#clock.lock, verdict.lock, undefined);
		});
	}

	// Why `group` won't take this member, read through `effect`: by the member to report it, and by
	// the group in the pass that places the playhead.
	#refused(effect: Effect, group: Sync): string | undefined {
		return this.#refusal(
			group,
			{ delay: effect.get(this.in.delay), lookahead: effect.get(this.in.lookahead) },
			{
				delay: effect.get(group.in.delay),
				lookahead: effect.get(group.in.lookahead),
				cap: effect.get(group.in.cap),
				member: effect.get(group.in.sync) !== undefined,
				tracks: effect.get(group.#clock.parts).length > 0,
			},
		);
	}

	// Why `group` won't take this member, if it won't.
	#refusal(
		group: Sync,
		own: { delay: Delay; lookahead: Duration },
		shared: { delay: Delay; lookahead: Duration; cap: Duration; member: boolean; tracks: boolean },
	): string | undefined {
		if (group === this) return "Watch.Sync: a sync can't be its own group";
		// A group only places a playhead: one playing its own tracks, as another player's own sync,
		// would leave them off it, and one linked to a group of its own would follow that instead.
		if (shared.tracks) return "Watch.Sync: a group can't be a sync that plays its own tracks";
		if (shared.member) return "Watch.Sync: a group can't be a member of another group";
		if (own.delay === "instant") return 'Watch.Sync: a grouped member can\'t use delay "instant"';
		if (!own.lookahead.isZero()) return "Watch.Sync: a grouped member can't hold a lookahead";
		if (shared.delay === "instant") return 'Watch.Sync: a group can\'t use delay "instant"';
		if (!shared.lookahead.isZero()) return "Watch.Sync: a group can't hold a lookahead";
		if (Duration.is(shared.delay) && shared.delay.gt(shared.cap)) {
			return "Watch.Sync: a group's delay can't exceed its cap";
		}
		return undefined;
	}

	// As a group: read `member` first hand and move its standing on, all but its promotion, which
	// depends on the others. PTS zero on the group's timeline: only differences between members
	// matter, so the viewer's own wall clock never enters, and a step in it moves nothing. A catalog
	// known to carry no clock, or a refusal, puts the member apart; so does media playing with no
	// clock known, unless it was placed on one whose catalog is only gone for now. A placed member
	// whose timeline ends (even when its next frame lands in the same turn) or whose reference passes to
	// a later anchor,
	// that stops showing video, or whose clock changes starts over. `fresh` is where its own arrivals
	// put it now.
	#seat(effect: Effect, member: Member) {
		const sync = member.sync;
		const refused = sync.#refused(effect, this) !== undefined;
		const clock = effect.get(sync.in.clock);
		const reference = effect.get(sync.#clock.out.reference);
		const settled = effect.get(sync.#clock.settled);
		// Its timeline as the group judges it: a new one, or its reference handed to a later anchor.
		const epoch = effect.get(sync.#clock.timeline);
		const video = effect.get(sync.in.video);
		let zero = clock && !refused ? (clock.wall * 1000) / clock.timescale : undefined;

		let standing = member.standing;
		if (standing.kind === "placed") {
			const moved = zero !== undefined && zero !== standing.zero;
			if (refused || clock === null || moved || !video || epoch !== standing.epoch) standing = { kind: "new" };
		}
		// Its catalog gone for now while its timeline plays on, as before its tracks end: still on the
		// clock it was read on, placed or not.
		// A catalog that says it carries no clock drops the one it was read on.
		if (zero !== undefined) member.zero = zero;
		else if (clock === null) member.zero = undefined;
		else if (clock === undefined && !refused && reference !== undefined) zero = member.zero;
		if (reference === undefined && clock === undefined) member.zero = undefined;
		const fresh = zero === undefined || reference === undefined ? undefined : reference - zero;
		if (standing.kind === "placed" && fresh !== undefined && zero !== undefined) {
			standing = { kind: "placed", zero, epoch, place: fresh };
		}
		member.standing = standing;

		let own = Duration.ZERO;
		for (const { props } of effect.get(sync.#clock.parts)) own = own.max(effect.get(props.target) ?? Duration.ZERO);
		return {
			apart: refused || clock === null || (zero === undefined && reference !== undefined),
			zero,
			fresh,
			epoch,
			settled,
			video,
			own: own.min(DELAY_MAX),
		};
	}

	// As a group: place the playhead where the most members can play in step, and in the same pass
	// tell every member whether it does, from the very places and targets the playhead came from.
	#runPlayhead(effect: Effect): void {
		// An "instant" group refuses every member, which this pass then marks apart.
		const cap = effect.get(this.in.cap).asMillis();
		// The delay a member needs held behind its earliest arrival: its own measured target in "auto",
		// or the group's fixed delay, which replaces it as it would for a sync playing alone.
		const mode = effect.get(this.in.delay);
		const members = effect.get(this.#members).map((member) => {
			const seat = this.#seat(effect, member);
			const target = (Duration.is(mode) ? mode : seat.own).asMillis();
			// Out of step at the last call, a member comes back only with a tenth of its slack under
			// the cap to spare, so one hovering at the cap doesn't flip in and out with every small
			// change, while one whose target nears the cap still has room. Never past the cap. Peeked:
			// the verdict is this pass's output.
			const last = member.verdict.peek().kind;
			const tight = Math.min(cap, cap - (cap - target) / 10);
			const returning = last === "alone";
			// Only a member with a clock and arrivals that can hold some delay within its reach can place
			// the playhead: one whose own target is past it plays alone, and leaves it to the others.
			const able =
				!seat.apart &&
				seat.zero !== undefined &&
				seat.fresh !== undefined &&
				target <= (returning ? tight : cap);
			return {
				member,
				...seat,
				target,
				tight,
				returning,
				able,
				joined: last === "joined" && member.holding,
			};
		});

		// A new member showing video places from its arrivals once they settle, or at once while no
		// member has settled arrivals, as when a wall starts. Any member with settled arrivals counts,
		// audio included, so a video tile's backlog drags neither a tile playing audio alone nor, on a
		// tab's return, the one whose audio played on. Read before any promotion, so the order of the
		// members changes nothing.
		const anchored = members.some((m) => m.able && m.settled);
		for (const m of members) {
			if (
				m.member.standing.kind !== "new" ||
				!m.able ||
				!m.video ||
				m.zero === undefined ||
				m.fresh === undefined
			)
				continue;
			if (m.settled || !anchored)
				m.member.standing = { kind: "placed", zero: m.zero, epoch: m.epoch, place: m.fresh };
		}

		// A new member that fits places from then on, which may move the playhead: place it again until
		// no standing moves. Standings only move from new to placed here, so this ends within a round
		// per member.
		for (let round = 0; ; round++) {
			const { at, held, placers } = this.#place(members, cap);
			let moved = false;
			const verdicts = members.map(
				({ member, apart, zero, fresh, epoch, settled, target, tight, returning, video, able }) => {
					const reach = returning ? tight : cap;
					const standing = member.standing;
					if (apart) return { kind: "apart" } as Verdict;
					// No clock yet, as before its catalog arrives: nowhere to place it, nothing to flag.
					if (zero === undefined) return { kind: "waiting" } as Verdict;
					// Its own target is past its reach: nowhere within the cap, whatever the others do, frames
					// received or not.
					if (target > reach) return { kind: "alone" } as Verdict;
					if (at === undefined) return { kind: "waiting" } as Verdict;
					// A member placing the playhead is in step exactly when it holds it. Any other is judged on
					// its own arrivals, and one that has received nothing, as a hidden tile or captions alone,
					// follows it. Arrivals that may still be a backlog (a new member's not yet judged on this
					// timeline, unsettled, and later than the playhead allows; a backlog only ever reads later)
					// don't flag it: it follows the playhead, its backlog presenting late as it lands, until
					// they settle. The lock is the playhead in its own reference domain, from the very zero its
					// place was read with.
					const fits = placers.has(member)
						? held.has(member)
						: fresh === undefined || (fresh + target <= at && at <= fresh + reach);
					const backlog =
						!settled &&
						fresh !== undefined &&
						fresh + target > at &&
						standing.kind === "new" &&
						standing.judged !== epoch;
					// A new member judged on its arrivals is past its backlog on this timeline, so the call
					// doesn't depend on when the pass runs. One showing video that fits places from then on:
					// its arrivals sit at or under the playhead, so they move no one.
					if (standing.kind === "new" && fresh !== undefined && !(backlog && !fits)) {
						if (fits && video && able) {
							member.standing = { kind: "placed", zero, epoch, place: fresh };
							moved = true;
						} else member.standing = { kind: "new", judged: epoch };
					}
					return (fits || backlog ? { kind: "joined", lock: at + zero } : { kind: "alone" }) as Verdict;
				},
			);
			if (moved && round < members.length) continue;
			for (const [index, m] of members.entries()) {
				m.member.holding = held.has(m.member);
				m.member.verdict.set(verdicts[index]);
			}
			return;
		}
	}

	// As a group: where the playhead goes, from `members` as this pass read them, and who holds it.
	// Placed members showing video place it; the rest only follow it. Where none does, members without
	// video place it from their arrivals, as an audio-only wall does.
	#place(
		members: {
			member: Member;
			able: boolean;
			video: boolean;
			fresh?: number;
			target: number;
			tight: number;
			joined: boolean;
			returning: boolean;
		}[],
		cap: number,
	): { at?: number; held: Set<Member>; placers: Set<Member> } {
		const shown = members.flatMap((m) => {
			const standing = m.member.standing;
			return m.able && standing.kind === "placed" && m.video ? [{ ...m, place: standing.place }] : [];
		});
		const placing = shown.length
			? shown
			: members.flatMap((m) => (m.able && !m.video && m.fresh !== undefined ? [{ ...m, place: m.fresh }] : []));
		const chosen = playhead(
			placing.map((m) => ({
				lo: m.place + m.target,
				hi: m.place + cap,
				tight: m.place + m.tight,
				joined: m.joined,
				returning: m.returning,
			})),
		);
		return {
			at: chosen?.at,
			held: new Set(placing.flatMap((m, index) => (chosen?.holds.has(index) ? [m.member] : []))),
			placers: new Set(placing.map((m) => m.member)),
		};
	}

	/**
	 * Re-anchor playback to the next frame received. Call this at an utterance boundary
	 * in buffered mode (typically alongside flushing the audio buffer) so the new content
	 * plays from its own first frame instead of inheriting the previous reference.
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
	 * {@link Sync.now} in milliseconds, negative rather than zero before media time zero's turn, as
	 * when an opening waits for its output to sound it.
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
