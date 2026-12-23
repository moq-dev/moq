import { Duration, Instant, now, sleep } from "@moq/clock";
import { Container } from "@moq/hang";
import type { Path } from "@moq/net";
import { Derived, Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import { bound } from "./audio/latency.ts";
import { CAP } from "./audio/stretch.ts";

/**
 * How far playback trails the live edge.
 *
 * `"auto"` (the default) holds the largest playout target the registered decoders measure from how
 * late their frames arrive (see doc/concept/audio-jitter/SPEC.md), at most 10 s. A `Duration` fixes the
 * delay at exactly that value and disables adaptation.
 *
 * `"instant"` drops the buffer and the pacing together: nothing is held, and the wait before
 * presenting a frame never sleeps, so it presents as soon as it exists. It also overrides
 * {@link SyncInput.lookahead}, since holding a lookahead would contradict holding nothing. Audio is
 * off: a ring with no depth underruns, so the audio decoder unsubscribes and flushes its ring.
 */
export type Delay = "instant" | "auto" | Duration;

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
const FOLLOW = 2000;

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
export type Origin = { start: Duration; id: number };

/** Signals the sync reads. */
export type SyncInput = {
	/**
	 * How fast historical playback advances, positive and finite (default: 1). It only paces the clock:
	 * `Player` drives it, and owns stopping audio, skimming, and the return to 1 at the live edge.
	 * @internal
	 */
	speed?: Getter<number>;
	/** DVR paces retained media from its opening, independent of the live edge. Defaults to live. */
	mode?: Getter<Mode>;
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
	 * the most held ahead, not the amount required to start. Cold subscriptions then join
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
};

/** Constructor options for {@link Sync}. */
export type SyncProps = Inputs<SyncInput>;

/** Signals the sync derives. */
export type SyncOutput = {
	/**
	 * Derived: whether the delay is "instant". Numeric and "auto" delays share `false`, so readers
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
	 * The resolved delay from the live edge to the playhead: the configured number, or in "auto" the
	 * largest registered playout target, at most DELAY_MAX. Zero for "instant".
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
	 * subscription and the container consumer, which bound the same span and join this far behind the
	 * live edge. Always finite.
	 */
	maxDelay: Getter<Duration>;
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
	target: Getter<TrackTarget | undefined>;
	/** Whether this track is audio and currently has an established output. @internal */
	sounding?: () => boolean;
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
	// The furthest playhead this track's own skips jumped to, restored when it takes the reference.
	floor?: number;
	// The window of arrivals that decides whether the anchor follows a lasting step later.
	window?: Window;
};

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
	readonly in: Required<Readonlys<SyncInput>>;
	readonly out = {
		instant: new Signal<boolean>(false),
		reference: new Signal<number | undefined>(undefined),
		delay: new Signal<Duration>(Duration.ZERO),
		timestamp: new Signal<Duration | undefined>(undefined),
		buffered: new Signal<boolean>(false),
		maxDelay: new Signal<Duration>(Duration.ZERO),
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

	// The furthest playhead a skip has jumped to on this timeline. A frame below it was passed over.
	floor: number | undefined;

	// Releases parked waits on `close()`.
	readonly closed = new Signal(false);

	// The track whose arrivals set the reference, which releases it when its timeline ends.
	owner?: Part;

	constructor(props?: SyncProps) {
		this.in = {
			mode: getter<Mode>(props?.mode ?? "live"),
			speed: getter(props?.speed ?? 1),
			delay: getter(props?.delay ?? ("auto" as Delay)),
			lookahead: getter(props?.lookahead ?? Duration.ZERO),
			stretch: getter(props?.stretch ?? STRETCH),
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
	// delay, as after a lasting increase in path delay. Reports whether the anchor moved.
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
		if (part.anchor === undefined || window.least - part.anchor <= this.#network.asMillis() / 2) {
			return false;
		}
		part.anchor = window.least;
		return true;
	}

	received(part: Part, timestamp: Duration, arrival: Instant): boolean {
		this.out.timestamp.update((current) => (current === undefined || timestamp.gt(current) ? timestamp : current));
		const ref = millis(arrival) - timestamp.asMillis();
		const current = this.out.reference.peek();
		// History arrives as fast as storage can serve it. Only startup sets its origin.
		if (this.in.mode.peek() === "dvr") {
			if (current === undefined) this.anchor(ref);
			return false;
		}
		part.anchor = this.fold(part.anchor, ref);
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
		const delay = this.out.delay.peek().asMillis();
		const late = current - ref + delay < 0;

		const reference = this.fold(current, ref);
		if (reference === current) {
			// The owner's anchor moving later moves the reference to the earliest anchor left, which only
			// a whole window of every track's arrivals trailing it moves.
			if (followed && this.owner === part) this.handoff(current);
			return late;
		}
		this.out.reference.set(reference);
		this.owner = part;

		// A small correction to the reference can make queued frames late without
		// skipping them. Only discard media passed over by a jump beyond the delay.
		if (this.in.delay.peek() !== "instant" && current - reference > delay) {
			const floor = wall() - reference - delay;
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

	// End one track's timeline: its parked frames drop and it releases its part of the reference.
	end(part: Part): void {
		part.epoch.update((epoch) => epoch + 1);
		part.anchor = undefined;
		part.floor = undefined;
		part.window = undefined;
		part.minimum.set(undefined);
		if (this.owner !== part) return;
		if (this.in.mode.peek() === "dvr") {
			this.owner = undefined;
			return;
		}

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

		// The floor marked frames a skip on the departed track's reference passed over. Moving back
		// to the survivor's puts its frames ahead of the playhead again, except those its own skips
		// passed over; moving forward beyond the delay is a skip.
		this.floor = earliest.floor;
		const delay = this.out.delay.peek().asMillis();
		if (current !== undefined && current - reference > delay && this.in.delay.peek() !== "instant") {
			this.floor = wall() - reference - delay;
		}
	}

	// Set history's reference, from which the playhead advances at the configured speed.
	anchor(reference: number): void {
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
	unanchor(): void {
		for (const part of this.parts.peek()) {
			part.window = undefined;
			part.minimum.set(undefined);
		}
		this.epoch.update((epoch) => epoch + 1);
		this.floor = undefined;
		this.line.set(undefined);
		this.owner = undefined;
		if (this.#pacing !== "manual") this.#pacing = "steady";
		this.phase.set(this.out.buffered.peek() ? "starting" : "idle");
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

	// Only presentation eases onto a moved target, so video neither freezes on a rise nor releases its
	// parked frames at once on a fall. Audio needs the full output lead from its first read, and
	// subscriptions and buffer sizes must follow the target immediately.
	#pacing: "manual" | "steady" | { at: number; from: number; sounding: boolean } = "manual";
	#network = Duration.ZERO;
	#output = Duration.ZERO;
	// The reference the delay was last set against.
	#reference: number | undefined;

	setDelay(delay: Duration, network: Duration, output: Duration, auto: boolean): void {
		const previous = this.out.delay.peek();
		const deviceRise = output.saturatingSub(this.#output).asMillis();
		this.#network = network;
		this.#output = output;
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
		const reference = this.out.reference.peek();
		if (reference === undefined || this.phase.peek() === "starting") return undefined;
		const at = this.paused.peek() ?? wall();
		return Duration.millis(Math.max(0, this.playhead(at, reference)));
	}

	// The audio target in milliseconds, negative before media zero's turn.
	position(): number | undefined {
		if (!this.playing.peek()) return undefined;
		const reference = this.out.reference.peek();
		if (reference === undefined) return undefined;
		const at = wall();
		// Audio only plays at normal speed.
		if (this.line.peek()) return this.playhead(at, reference);
		return at - reference - this.out.delay.peek().asMillis();
	}

	async wait(
		part: Part | undefined,
		timestamp: Duration,
		signal?: AbortSignal,
		publicWait = false,
	): Promise<boolean> {
		const epoch = this.epoch.peek();
		const own = part?.epoch.peek();

		for (;;) {
			// Closing or aborting wakes the sleep below, so frames parked here leave.
			if (this.closed.peek() || signal?.aborted) return false;

			// A reset clears the reference, so an unanchored frame predates the current timeline.
			const reference = this.out.reference.peek();
			if (publicWait && this.epoch.peek() !== epoch) return false;
			// A range can drain before the first frame has anchored playback.
			if (!part && (reference === undefined || !this.playing.peek())) {
				await this.sleep(part, undefined, signal);
				continue;
			}
			if (
				reference === undefined ||
				(part !== undefined && this.epoch.peek() !== epoch) ||
				this.skipped(timestamp)
			)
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
			const remaining = reference + timestamp.asMillis() - at;
			// The playhead eases at 1 - CAP onto a higher delay or 1 + CAP onto a lower one, then runs at
			// real time. A rise is due on whichever line reaches this frame first and a fall on whichever
			// reaches it last, even across the bend.
			const delay = this.out.delay.peek().asMillis();
			const presentation = this.#presentation(at);
			const sleep = line
				? line.at + (timestamp.asMillis() - line.position) / line.speed - at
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
			const disposes = [
				this.in.delay.changed(wake),
				this.out.delay.changed(wake),
				this.out.reference.changed(wake),
				this.epoch.changed(wake),
				this.closed.changed(wake),
				this.phase.changed(wake),
				this.paused.changed(wake),
				this.line.changed(wake),
				...(part ? [part.epoch.changed(wake)] : []),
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
		this.#part = { props, epoch: new Signal(0), minimum: new Signal<number | undefined>(undefined) };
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

/** The playback clock: decides when each frame plays so audio and video stay together at the configured delay. */
export class Sync {
	/** The wired inputs, read-only. */
	readonly in: Readonlys<SyncInput>;
	/** The derived outputs, read-only. */
	readonly out: Readonlys<SyncOutput>;

	readonly #clock: Clock;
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

	#signals = new Effect();

	constructor(props?: SyncProps) {
		this.#clock = new Clock(props);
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
			this.#clock.origin.update(({ start, id }) => ({
				start: next === "live" ? Duration.ZERO : start,
				id: id + 1,
			}));
		});
		this.#signals.run(this.#runInstant.bind(this));
		this.#signals.run(this.#runSpeed.bind(this));
		this.#signals.run(this.#runDelay.bind(this));
		this.#signals.run(this.#runMaxDelay.bind(this));
		this.#signals.run(this.#runStartup.bind(this));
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
		if (this.mode.peek() === "dvr") clock.anchor(anchored);
		else clock.out.reference.set(anchored);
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

	// A fixed delay is taken literally and "auto" holds the deepest track's target, so every track
	// plays from one clock. See doc/concept/audio-jitter/SPEC.md for how a target is measured.
	#runDelay(effect: Effect): void {
		const mode = effect.get(this.in.delay);
		const dvr = effect.get(this.mode) === "dvr";
		// Once anchored, a burst from storage must not change playback speed or position.
		if (dvr && effect.get(this.#clock.phase) === "playing") return;

		let delay = Duration.ZERO;
		let network = Duration.ZERO;
		let output = Duration.ZERO;
		if (Duration.is(mode)) {
			delay = mode;
		} else if (mode === "auto") {
			const reference = effect.get(this.out.reference);
			for (const part of effect.get(this.#clock.parts)) {
				const { props } = part;
				const target = effect.get(props.target);
				if (!target) continue;
				const parts = targetParts(target);
				const minimum = effect.get(part.minimum);
				const offset =
					reference !== undefined &&
					minimum !== undefined &&
					part.anchor !== undefined &&
					part.anchor > reference
						? Math.max(0, minimum - reference)
						: 0;
				delay = delay.max(parts.network.add(parts.extra.max(Duration.millis(offset))));
				network = network.max(parts.network).min(DELAY_MAX);
				if (parts.output) output = output.max(parts.output);
			}
			// Capped once, on the resolved delay, so audio and video stay on one clock. The
			// subscription's live join max follows it.
			delay = delay.min(DELAY_MAX);
		}

		if (mode !== "auto") network = delay;
		this.#clock.setDelay(delay, network, output, !dvr && mode === "auto");
	}

	/** Wait for the playhead to need more history, even before startup. @internal */
	waitForWindow(timestamp: Duration, signal: AbortSignal): Promise<boolean> {
		return this.#clock.wait(undefined, timestamp, signal);
	}

	/** Wait until playout reaches `timestamp`, or return `false` when this timeline cannot present it. */
	wait(timestamp: Duration, signal?: AbortSignal): Promise<boolean> {
		return this.#clock.wait(undefined, timestamp, signal, true);
	}

	/**
	 * Restart historical playback at `timestamp`, or at the next group when it falls between groups
	 * or before the oldest retained one. Requires DVR mode.
	 * A Broadcast follows the sought DVR origin when its `sync` input is wired to this instance.
	 */
	seek(timestamp: Duration): void {
		if (this.mode.peek() !== "dvr") throw new Error("seeking requires DVR mode");
		const clock = this.#clock;
		clock.origin.update(({ id }) => ({ start: timestamp, id: id + 1 }));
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
	 * media time zero's turn. Undefined before ingress or while buffered startup is filling.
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

	/** Stop and release everything this holds. */
	close() {
		this.#clock.closed.set(true);
		this.#signals.close();
	}
}
