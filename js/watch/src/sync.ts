import { Duration, Instant, now, sleep } from "@moq/clock";
import { Container } from "@moq/hang";
import type * as Catalog from "@moq/hang/catalog";
import { Derived, Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import { state, Timeline, type TimelineState, type Verdict, zeroOf } from "./timeline.ts";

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
	 * A {@link Timeline} to play in step with other players on, or none to play alone (the default).
	 *
	 * Its delay replaces this sync's own while it takes it; where this stands reads in
	 * {@link SyncOutput.timeline}. A delay of `"instant"` or a nonzero lookahead is refused, since a
	 * shared playhead can honor neither.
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
	 * Where this stands with its {@link SyncInput.timeline}: `joined` while the timeline's delay
	 * applies, `apart` while it plays alone at its own, and why when refused. Written by the timeline
	 * alone; a member that falls apart rejoins on its own once it fits again.
	 */
	timeline: Getter<TimelineState>;
};

/**
 * What a track holds from the opening of its timeline, and how long its output takes to sound the
 * opening once released, which counts toward the delay and holds the opening's turn back as long.
 * `complete` once the publisher finished the track, so nothing extends it and it is ready however short.
 * @internal
 */
export type Span = { start: Duration; end: Duration; lead?: Duration; complete?: boolean };

/**
 * What lets a frame past the decode gate early: one within the delay of `opening`, the first fed
 * to the codec since it opened, and any while `prime`, as a codec yet to answer may need more input.
 * @internal
 */
export type Gate = { opening: Duration; prime: boolean };

/** What a track holds in the shared clock. @internal */
export type TrackProps = {
	/** The track's "auto" playout target, unset until it has one. */
	target: Getter<Duration | undefined>;
	/** Whether its frames are pictures, whose anchor places a timeline's playhead before audio's. */
	video?: boolean;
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
	// The catalog clock's PTS zero when its timeline's first arrival anchored it: its anchor and
	// evidence place it on that clock only.
	zero?: number;
	// Whether its arrivals settled: see `Evidence`. The owner's is the clock's.
	evidence?: Evidence;
	// The publisher finished it and its last frame played: its anchor still paces the others, but it
	// no longer counts as a live track holding the anchor.
	finished?: boolean;
};

/**
 * Settle evidence for one track's arrivals: the arrival its wait began at (its timeline's first, or its
 * anchor's last drop in total of more than half the need, as a join's backlog makes it drop while it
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
	// Whether the media consumers are released.
	readonly playing = new Derived([this.phase], (phase) => phase !== "starting");

	// Bumped by every `reset()`. A frame that waited across a bump belongs to the previous timeline,
	// even when the next frame restores the same reference value.
	readonly epoch = new Signal(0);

	// Bumped with every new timeline, and when the reference passes to a later anchor whose arrivals
	// may still be a backlog: a timeline judges its member's place over again from then.
	readonly era = new Signal(0);

	// The furthest playhead a skip has jumped to on this timeline. A frame below it was passed over.
	floor: number | undefined;

	// The delay this would hold with no group playhead to follow: the group's fixed delay while one
	// applies, else its own resolved delay. What it holds before the group places it, and what a
	// lasting step in its path delay is measured against.
	readonly need = new Signal<Duration>(Duration.ZERO);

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
		this.in = {
			delay: getter(props?.delay ?? ("auto" as Delay)),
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
		this.settled.set(steady(this.owner?.evidence));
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
		const late = this.#receive(part, timestamp, arrival);
		this.settle();
		return late;
	}

	#receive(part: Part, timestamp: Duration, arrival: Instant): boolean {
		part.finished = undefined;
		this.out.timestamp.update((current) => (current === undefined || timestamp.gt(current) ? timestamp : current));
		const ref = millis(arrival) - timestamp.asMillis();
		const current = this.out.reference.peek();
		const before = part.anchor;
		part.anchor = this.fold(part.anchor, ref);
		// A track's first arrival, or its anchor dropping in total more than half the need, restarts the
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
		if (before === undefined) part.zero = zeroOf(this.in.clock.peek());
		if (before === undefined || part.mark === undefined) part.mark = part.anchor;
		if (before === undefined || part.mark - part.anchor > this.need.peek().asMillis() / 2) {
			part.mark = part.anchor;
			part.evidence = { since: at, counted: at, instants: 1, latest: at };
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

		// In step with a timeline, the playhead is the timeline's: an earlier reference leaves it alone,
		// so nothing skips.
		if (this.lock() !== undefined) return late;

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
		if (current !== undefined && anchor > current && !steady(owner.evidence)) {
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
		part.window = undefined;
		part.evidence = undefined;
		part.finished = undefined;
		if (this.owner !== part) return;

		// The earliest remaining track holds the reference, else the next frame anchors a new one.
		const earliest = this.earliest();
		if (earliest?.anchor === undefined) {
			this.unanchor();
			return;
		}
		const current = this.out.reference.peek();
		const reference = earliest.anchor;
		this.#take(earliest, reference, current);

		// The floor marked frames a skip on the departed track's reference passed over. Moving back
		// to the survivor's puts its frames ahead of the playhead again, except those its own skips
		// passed over; moving forward is a skip.
		this.floor = earliest.floor;
		if (this.lock() !== undefined) return;
		if (current !== undefined && reference < current && this.in.delay.peek() !== "instant") {
			this.floor = wall() - reference - this.out.delay.peek().asMillis();
		}
	}

	// The publisher finished `part` and its last frame played: it stops counting as live.
	finish(part: Part): void {
		if (part.anchor === undefined) return;
		part.finished = true;
		this.settle();
	}

	// Clear the reference so the next frame anchors a new timeline. Every parked frame belongs to
	// the old one.
	unanchor(): void {
		for (const part of this.parts.peek()) part.window = undefined;
		this.epoch.update((epoch) => epoch + 1);
		this.era.update((era) => era + 1);
		this.floor = undefined;
		this.owner = undefined;
		this.phase.set(this.out.buffered.peek() ? "starting" : "idle");
		this.out.reference.set(undefined);
		this.settle();
	}

	reset(): void {
		for (const part of this.parts.peek()) {
			part.anchor = undefined;
			part.zero = undefined;
			part.floor = undefined;
			part.evidence = undefined;
			part.finished = undefined;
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

	// In step with a timeline, hold a frame at `timestamp` encoded until it sits within the need of its
	// turn: a member waiting seconds for a slower one then holds no more decoded pictures than it would
	// alone at its own delay. Resolves at once alone, where nothing arrives further ahead than the need,
	// and for a frame within the need of `opening`, the first fed to the codec since it opened, so a
	// joining tile shows its poster at once without decoding its whole wait before the codec answers.
	// With `prime`, a frame the gate would hold goes on at once instead, and resolves true so the caller
	// can count it against its priming allowance.
	// Never drops a frame: whether it presents is `wait()`'s call once decoded, and a frame whose
	// timeline ended meanwhile goes on at once, for `wait()` to drop.
	async ready(part: Part, timestamp: Duration, gate: Gate, signal?: AbortSignal): Promise<boolean> {
		const epoch = this.epoch.peek();
		const own = part.epoch.peek();
		for (;;) {
			if (this.closed.peek() || signal?.aborted) return false;
			if (this.epoch.peek() !== epoch || part.epoch.peek() !== own) return false;
			const lock = this.lock();
			if (lock === undefined) return false;
			const need = this.need.peek().asMillis();
			if (timestamp.asMillis() - gate.opening.asMillis() <= need) return false;
			const sleep = lock + timestamp.asMillis() - need - wall();
			if (sleep < 5) return false;
			if (gate.prime) return true;
			// A rising need releases it sooner; the verdict carries any move of the lock.
			await this.sleep(part, sleep, signal, [this.need]);
		}
	}

	// Sleeps for `ms`, or wakes early once anything the sleep was computed from changes or `signal`
	// aborts. Releases every listener either way: frames sleep once each, so a listener left on a
	// signal that never changes would pile up for the life of the player.
	sleep(part: Part, ms: number | undefined, signal?: AbortSignal, also: Getter<unknown>[] = []): Promise<void> {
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
				...also.map((getter) => getter.changed(wake)),
				this.in.delay.changed(wake),
				this.verdict.changed(wake),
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
	 * Resolve once a frame at `timestamp` may be decoded: at once alone, and in step with a timeline
	 * once it sits within this player's own delay of its turn, so the gap to a slower member is held
	 * encoded. A frame within that delay of `gate.opening` decodes at once, and with `gate.prime` so
	 * does any other, resolving true when the gate would have held it. Never drops it;
	 * {@link Track.wait} decides that once it is decoded.
	 */
	ready(timestamp: Duration, gate: Gate, signal?: AbortSignal): Promise<boolean> {
		return this.#clock.ready(this.#part, timestamp, gate, signal);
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
	/** Whether buffered startup has released the media consumers. @internal */
	readonly playing: Getter<boolean>;

	// The largest registered playout target, at most DELAY_MAX: the "auto" delay.
	#target = new Signal<Duration>(Duration.ZERO);

	#signals: Effect;

	constructor(props?: SyncProps) {
		this.#clock = new Clock(props);
		this.#signals = new Effect();
		this.in = this.#clock.in;
		this.out = this.#clock.out;
		this.playing = this.#clock.playing;

		this.#signals.run(this.#runInstant.bind(this));
		this.#signals.run(this.#runTarget.bind(this));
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
		clock.settle();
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
	// the deepest track's target, so every track plays from one clock. While a timeline's delay
	// applies, as before its first frame, its mode replaces the member's own, so the member joins the
	// live edge as far behind as it will play. In step with it, the delay is whatever puts the
	// reference at its playhead.
	#runDelay(effect: Effect): void {
		const clock = this.#clock;
		let mode = effect.get(this.in.delay);
		const timeline = this.#applies(effect);
		if (timeline) mode = effect.get(timeline.in.delay);
		let need = Duration.ZERO;
		if (Duration.is(mode)) need = mode;
		else if (mode === "auto") need = effect.get(this.#target);
		clock.need.set(need);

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
		clock.out.delay.set(held === undefined ? need : Duration.millis(held));
	}

	// In step with a timeline, the reference its last arrivals held: kept while its own restarts, as
	// a hidden tile's does, so its delay keeps following the lock and a new subscription joins the
	// live edge as far behind as it will play, rather than at its own target, which would hold its
	// first picture until the playhead came.
	#read: number | undefined;
	// The PTS zero of the clock `#read` was read on.
	#zero: number | undefined;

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
