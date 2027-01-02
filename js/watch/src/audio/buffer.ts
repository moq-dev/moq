import { Duration, Instant, now } from "@moq/clock";
import { Effect, type Getter, Signal } from "@moq/signals";
import { Peak, ringHold, ringSamples } from "./latency.ts";
import type { Clock, Data, End, Init, Latency, Playing, Reading, Received, Reset, State, Truncate } from "./render.ts";

// The stretch's 30 ms processing window, in microseconds. @internal
const WINDOW = 30_000;

/**
 * How long an ordered reader waits for a missing group before giving it up as a gap: what the ring
 * holds of the delay, plus how far the ring lets audio trail the clock before skipping it, never less
 * than one stretch window. A group landing any later could no longer play.
 */
export function holeWait(held: Duration, bound: Duration): Duration {
	return held.add(bound.max(Duration.micros(WINDOW)));
}

// The least move, in milliseconds, of how far the worklet renders ahead of what sounds that is reported.
const LEAD_STEP = 5;

// How far the clock's offset from the context's time may fall per state report: far past any drift
// between the two clocks, and well short of the render callback a reading can land within.
const FALL = 100;

// An offset that moves further than this moved for real, as a delay or a reference change moves it,
// rather than by where a reading landed within a render callback.
// Hardware callbacks commonly span 10--23 ms. Treat their whole callback span as
// observation noise so the offset filter does not re-anchor on every report.
const JUMP = WINDOW;

// Browser latency fields are optional in practice and some devices briefly report NaN or
// a negative value during a route change. Treat those samples as unavailable.
function latency(value: number | undefined): Duration {
	return value !== undefined && Number.isFinite(value) && value > 0 ? Duration.secs(value) : Duration.ZERO;
}

/**
 * Decides when the decode loop may decode a frame, which is how the target delay is split between
 * the decoded ring and the encoded media upstream of it.
 *
 * The ring holds the floor as PCM, at most a receiver-chosen budget. The rest of the target (the
 * hold) and, in buffered mode, the lookahead stay encoded in the container consumer, so memory follows
 * the bytes actually received rather than whatever a catalog advertised. A frame at `timestamp` is due:
 *
 *   - before playback starts on a timeline, once the media queued behind it covers the hold, so
 *     playback starts with the whole target ahead of the playhead, decoded or not. A buffered start
 *     also stops once the PCM in the ring plus the frames still decoding reach the floor, since
 *     nothing drains the ring until it starts;
 *   - once it has started, while what the ring was given, landed or still decoding, reaches less
 *     than the floor and one stretch window past the playhead, so the ring holds its floor and a
 *     full window to stretch. The frame's own timestamp does not matter: across a hole the next
 *     frame lies far ahead, and the ring plays the hole as silence. A stall keeps releasing by the
 *     playhead: the ring resumes on a cushion and slows down to rebuild, and media past the floor
 *     stays encoded, counted toward the level the ring decides on. A playhead trailing the shared
 *     clock past the ring's bound, stalled or not, counts from the clock instead, where the ring
 *     skips to, so a backlog behind it goes at once rather than a window per state report.
 *
 * The playhead comes from the worklet's state messages.
 *
 * @internal Exported for the replay harness.
 */
export class Backpressure {
	readonly #rate: number;
	readonly #buffered: boolean;
	#closed = false;

	// The ring's floor in samples and as a duration, and the part of the target above it, held encoded.
	#floor = 0;
	#headroom = 0;
	#hold = 0;

	// The newest media timestamp queued ahead of the decoder, unset while none is.
	#queued?: number;
	// Whether the publisher finished the track, so the queue holds all the media it will send.
	#complete = false;

	// The ring as last observed. The playhead is undefined until one is known on the current timeline.
	#playhead?: number;
	// Where the shared clock stood as the ring played the playhead, unset without a clock.
	#clock?: number;
	// How far the playhead may trail the clock before the ring skips onto it.
	#bound = WINDOW;
	// Whether the ring has played on the current timeline.
	#started = false;

	// A buffered refill counts what reaches the ring, not what it released: output the decoder
	// discards (warmup, Opus pre-skip, a terminal trim) never lands, so counting released frames would
	// stop the refill short with the ring stalled and nothing left to decode. Releasing outright would
	// instead let the whole lookahead through before the output reaches the ring and un-stalls it.
	//
	// The frames released and not yet decoded, oldest first, and where the first PCM inserted on this
	// timeline starts (the ring anchors there) and the newest ends.
	#decoding: number[] = [];
	#inserted?: { start: number; end: number };
	// How far output lands in the ring behind the frame it was decoded from (Opus pre-skip). A playing
	// ring counts a frame still decoding where its output lands, or an offset past the floor would
	// drain it.
	#offset = 0;
	// The duration of the latest output, which a frame still decoding is taken to match.
	#frame = 0;

	#waiters: Array<{ timestamp: number; resolve: () => void }> = [];

	constructor(rate: number, buffered: boolean, delay: Duration, bound = Duration.ZERO) {
		this.#rate = rate;
		this.#buffered = buffered;
		this.setLatency(delay, bound);
	}

	/** Where the worklet has already rendered to, ahead of what the speaker is playing. */
	get playhead(): number | undefined {
		return this.#playhead;
	}

	/** The ring's floor in samples: the part of the target held as decoded PCM. */
	get floor(): number {
		return this.#floor;
	}

	/** How far output lands in the ring behind the frame it was decoded from, in microseconds. */
	get offset(): number {
		return this.#offset;
	}

	/**
	 * Split `delay` between the floor and the hold, and note how far audio may trail the clock before
	 * the ring skips onto it, at least a stretch window as the ring's own threshold is.
	 */
	setLatency(delay: Duration, bound = Duration.ZERO): void {
		this.#bound = Math.max(bound.asMicros(), WINDOW);
		this.#floor = ringSamples(this.#rate, delay);
		this.#headroom = (this.#floor / this.#rate) * 1_000_000;
		this.#hold = ringHold(delay).asMicros();
		this.#release();
	}

	/**
	 * Note the ring's playhead, whether it is stalled, and where the shared clock stood as it played
	 * there, and release every frame now due.
	 */
	observe(playhead: number | undefined, stalled: boolean, clock?: number): void {
		this.#playhead = playhead;
		this.#clock = clock;
		if (playhead !== undefined && !stalled) this.#started = true;
		this.#release();
	}

	/** Note the newest media timestamp queued ahead of the decoder, or undefined once none is. */
	queued(newest: number | undefined): void {
		this.#queued = newest;
		this.#release();
	}

	/** Note whether the publisher finished the track being decoded, so nothing more will queue. */
	complete(complete: boolean): void {
		this.#complete = complete;
		this.#release();
	}

	/**
	 * Note that the decoder produced output ending at `end`, which lands in the ring `offset` behind it
	 * (the codec's pre-skip, not what a trim removed) unless it was discarded. It answers the oldest
	 * frame still decoding and every one it reaches past: a decoder may emit nothing for a frame.
	 */
	decoded(end: number, offset?: number): void {
		if (offset !== undefined) this.#offset = offset;
		let answered = 0;
		while (answered < this.#decoding.length && (answered === 0 || this.#decoding[answered] < end)) answered++;
		this.#decoding.splice(0, answered);
		this.#release();
	}

	/** Note that the decoder closed or reset, dropping every frame still decoding. */
	dropped(): void {
		this.#decoding = [];
		this.#release();
	}

	/** Note that PCM from `start` to `end` reached the ring. */
	inserted(start: number, end: number): void {
		this.#frame = end - start;
		const inserted = this.#inserted;
		this.#inserted = { start: inserted?.start ?? start, end: inserted && inserted.end > end ? inserted.end : end };
		this.#release();
	}

	/** Note that the ring dropped what it held at or after `timestamp`, keeping what is already due. */
	truncated(timestamp: number): void {
		const inserted = this.#inserted;
		const start = this.#playhead ?? inserted?.start;
		if (!inserted || start === undefined || timestamp >= inserted.end) return;
		this.#inserted = { start: inserted.start, end: Math.max(timestamp, start) };
	}

	wait(timestamp: number, signal: AbortSignal): Promise<void> {
		if (this.#closed || signal.aborted || this.#admit(timestamp)) return Promise.resolve();
		return new Promise((resolve) => {
			// An aborted wait drops its waiter, so a retired decode loop leaves nothing queued here.
			const abort = () => {
				this.#waiters = this.#waiters.filter((w) => w !== waiter);
				resolve();
			};
			const waiter = {
				timestamp,
				resolve: () => {
					signal.removeEventListener("abort", abort);
					resolve();
				},
			};
			signal.addEventListener("abort", abort, { once: true });
			this.#waiters.push(waiter);
		});
	}

	/**
	 * Release a frame at once whose output the ring would skip unheard, so a backlog behind the clock
	 * decodes at the codec's pace, only to warm it, rather than at the pace the ring drains. It counts
	 * as decoding until its output answers it.
	 */
	pass(timestamp: number): void {
		this.#decoding.push(timestamp);
	}

	/**
	 * The ring was flushed for a new timeline: its playhead is unknown until the next frame anchors it.
	 * Ring-only transitions keep the encoded queue, while an interrupted playback drops it too.
	 */
	reset(dropQueued = false): void {
		this.#playhead = undefined;
		this.#clock = undefined;
		this.#started = false;
		if (dropQueued) {
			this.#queued = undefined;
			this.#complete = false;
			// An interrupted decode may be waiting on a target that the discarded queue can no
			// longer reach. Release it even when the new timeline has not anchored yet. The
			// decode loop observes the reset and exits before submitting the old frame.
			for (const { resolve } of this.#waiters) resolve();
			this.#waiters = [];
		}
		this.#decoding = [];
		this.#inserted = undefined;
		this.#offset = 0;
		this.#release();
	}

	/** Stop gating for good. Nothing advances a closed buffer, so a later wait would never settle. */
	close(): void {
		this.#closed = true;
		for (const { resolve } of this.#waiters) resolve();
		this.#waiters = [];
	}

	// Thresholds are recomputed live, so a moved target takes effect on queued waiters too.
	#release(): void {
		if (this.#waiters.length === 0) return;
		this.#waiters = this.#waiters.filter(({ timestamp, resolve }) => {
			if (!this.#admit(timestamp)) return true;
			resolve();
			return false;
		});
	}

	// Whether the queued media reaches the hold past `timestamp`, or is all a finished track has.
	#covered(timestamp: number): boolean {
		if (this.#hold === 0 || this.#complete) return true;
		return this.#queued !== undefined && this.#queued >= timestamp + this.#hold;
	}

	#admit(timestamp: number): boolean {
		const due = this.#due(timestamp);
		if (due) this.#decoding.push(timestamp);
		return due;
	}

	#due(timestamp: number): boolean {
		const playhead = this.#playhead;
		if (this.#started && playhead !== undefined) {
			// The ring skips onto the clock once it trails it past the bound, so it plays on from there.
			// Within the bound it stretches onto the clock, playing everything from its playhead.
			const clock = this.#clock;
			const from = clock !== undefined && clock - playhead > this.#bound ? clock : playhead;
			return this.#reach(from) - from < this.#headroom + WINDOW;
		}

		if (!this.#covered(timestamp)) return false;
		// A live ring holds no more than the hold leaves uncovered, so it fills from everything due. A
		// finished track covers all of itself, so it fills only to the floor, as a buffered ring does.
		if (!this.#buffered && !this.#complete) return true;

		// Fill while the PCM in the ring past its playhead, plus the span of frames still decoding, is
		// short of the floor. The ring starts once it holds the floor, and output the decoder discards
		// never counts, so the fill cannot stop with the ring short of it.
		const inserted = this.#inserted;
		const start = playhead ?? inserted?.start;
		const buffered = inserted && start !== undefined ? Math.max(0, inserted.end - start) : 0;
		const decoding = this.#decoding;
		const pending = decoding.length > 0 ? decoding[decoding.length - 1] - decoding[0] : 0;
		return buffered + pending < this.#headroom;
	}

	// Where what the ring was given ends, on its timeline: the newest frame still decoding, where its
	// output lands, or else the PCM it holds.
	#reach(playhead: number): number {
		const landed = this.#inserted?.end ?? playhead;
		const decoding = this.#decoding.at(-1);
		return decoding === undefined ? landed : Math.max(landed, decoding + this.#frame - this.#offset);
	}
}

/**
 * The decoder's side of the audio ring. Decoded PCM is transferred to the render worklet over its
 * port, and the worklet reports its playhead back in periodic state messages.
 */
export class AudioBuffer {
	readonly rate: number;
	readonly channels: number;
	#worklet: AudioWorkletNode;
	// The realtime context the worklet renders in, which reports where its output stands.
	#context: AudioContext;

	readonly #timestamp = new Signal<number>(0);
	/** The presentation timestamp sounding now, as of the worklet's last report. */
	readonly timestamp: Getter<number> = this.#timestamp;

	readonly #output = new Signal<Duration>(Duration.ZERO);
	/**
	 * How long the output takes to sound what the ring renders: the context's base latency plus the
	 * highest output latency it reported over the last five seconds.
	 */
	readonly output: Getter<Duration> = this.#output;

	readonly #lead = new Signal<Duration>(Duration.ZERO);
	/**
	 * How far the worklet renders ahead of what sounds now, as the context's output position last
	 * reported it, or `output` until it reports one. Unlike `output`, it follows an output latency
	 * that fell at once rather than holding its peak, and moves only by a few milliseconds at a time.
	 */
	readonly lead: Getter<Duration> = this.#lead;

	readonly #stalled = new Signal<boolean>(true);
	/** Whether the ring is stalled (waiting to fill). */
	readonly stalled: Getter<boolean> = this.#stalled;

	// The context time the worklet first reported rendering at since it last stalled, in seconds.
	#started?: number;

	readonly #underruns = new Signal<number>(0);
	/** How many times the ring has run dry mid-playback, cumulative. */
	readonly underruns: Getter<number> = this.#underruns;

	readonly #skips = new Signal<number>(0);
	/** How many times the ring skipped ahead, dropping queued audio, cumulative. */
	readonly skips: Getter<number> = this.#skips;

	readonly #trimmed = new Signal<Duration>(Duration.ZERO);
	/** Media the ring's skips dropped unplayed, less declared silence, cumulative. */
	readonly trimmed: Getter<Duration> = this.#trimmed;

	readonly #accelerated = new Signal<Duration>(Duration.ZERO);
	/** Media the stretch removed by playing faster, cumulative. */
	readonly accelerated: Getter<Duration> = this.#accelerated;

	readonly #silent = new Signal<boolean>(false);
	/** Whether playback is at a declared end, reached or announced before any audio, and nothing has played since. */
	readonly silent: Getter<boolean> = this.#silent;

	// Backpressure runs off the playhead the worklet reports in its state messages.
	#backpressure: Backpressure;
	// Where the latest declared end stands, until a reset that is not the next utterance. Audio before
	// it is a finite tail, which the ring plays out however far it trails the clock.
	#tail?: number;
	// Bumped per reset. A state message posted before the worklet saw it reports the ring on the old
	// timeline, which would open the gate.
	#epoch = 0;
	#playing?: Getter<boolean>;
	// How far audio may trail the shared clock before the ring skips ahead.
	#bound: Duration;
	// The peak output latency, between the render and the speaker, which the ring does not hold.
	#latency = new Peak();
	// What the worklet reported rendering, oldest first, back to what is sounding now.
	#rendered: { time: number; timestamp: number }[] = [];
	// The shared clock the ring plays onto, and the anchor its steps follow.
	#sync?: { position(): number | undefined; anchor(): number | undefined };
	// The shared clock less the context time sounding at the same instant, in microseconds, as last
	// sent. A browser that reads its output position only once per render callback reports it up to a
	// callback early, so the greatest offset is the reading taken nearest a callback's start. It falls
	// only slowly, as drift needs, unless it moves past any callback, as a delay or reference change
	// moves it.
	#offset?: number;
	// The shared clock's anchor as last sent, in milliseconds: its reference, or a group's playhead
	// while in step with one. One that moved earlier stepped the clock ahead, which the offset takes
	// whole rather than as where a reading landed.
	#reference?: number;

	#signals = new Effect();

	constructor(
		worklet: AudioWorkletNode,
		props: {
			channels: number;
			rate: number;
			/** The target delay. The ring holds up to a fixed floor of it decoded; the rest stays encoded. */
			delay: Duration;
			/** How far audio may trail the shared clock before the ring skips ahead. */
			bound?: Duration;
			/** Anchor to the first frame and hold the lookahead upstream until playback starts. */
			buffered: boolean;
			/** The shared clock the ring plays onto, and the anchor its steps follow. */
			clock?: { position(): number | undefined; anchor(): number | undefined };
			/** Hold consumption until the shared startup floor is ready. */
			playing?: Getter<boolean>;
		},
	) {
		const { channels, rate, buffered, playing, clock } = props;
		this.#playing = props.playing;
		this.#worklet = worklet;
		this.#context = worklet.context as AudioContext;
		this.channels = channels;
		this.rate = rate;
		this.#bound = props.bound ?? Duration.ZERO;
		this.#sync = clock;

		// The output latency the context already reports, so startup holds only what the ring must.
		this.#observeOutput();
		this.#lead.set(this.#output.peek());
		const held = this.held(props.delay);
		this.#backpressure = new Backpressure(rate, buffered, held, this.#bound);

		const msg: Init = {
			type: "init",
			channels,
			rate,
			...this.#terms(),
			...(playing && { playing: playing.peek() }),
		};
		worklet.port.postMessage(msg);
		if (playing) {
			this.#signals.run((effect) => {
				const msg: Playing = { type: "playing", playing: effect.get(playing), epoch: this.#epoch };
				// The first audio can be well after the opening picture. Give the
				// worklet its clock before it can play even one quantum early.
				if (buffered && msg.playing && clock) {
					const heard = this.#sounding() ?? this.#context.currentTime - this.#lead.peek().asSecs();
					this.#sendClock(heard);
				}
				worklet.port.postMessage(msg);
			});
		}

		this.#signals.event(worklet.port, "message", (ev: Event) => {
			const data = (ev as MessageEvent<State>).data;
			if (data?.type === "state") {
				const heard = this.#sounding();
				this.#observeOutput();
				this.#observeLead(heard);
				this.#timestamp.set(this.#heardAt(data, heard));
				this.#stalled.set(data.stalled);
				if (data.stalled) this.#started = undefined;
				else if (data.epoch === this.#epoch) this.#started ??= data.time;
				this.#underruns.set(data.underruns);
				this.#skips.set(data.skips);
				this.#trimmed.set(Duration.millis(data.trimmed));
				this.#accelerated.set(Duration.millis(data.accelerated));
				this.#silent.set(data.silent);
				if (data.epoch === this.#epoch) {
					this.#sendClock(heard);
					// The clock as the ring played the reported playhead, on the ring's timeline.
					const at = this.#offset === undefined ? undefined : this.#offset + data.time * 1_000_000;
					this.#backpressure.observe(data.anchored ? data.timestamp : undefined, data.stalled, at);
				}
			}
		});
		// addEventListener on a MessagePort requires start() to begin delivery.
		worklet.port.start();
	}

	/**
	 * What the ring holds of a delay: the delay less the output latency it renders ahead by, though
	 * never less than one callback, the least it can render from. Its floor, its startup, and what
	 * stays encoded upstream all follow this, so a start never queues media the clock then skips.
	 * @internal
	 */
	held(delay: Duration): Duration {
		const base = latency(this.#context.baseLatency);
		return delay.saturatingSub(this.#output.peek()).max(base.min(delay));
	}

	// The floor and bound as the worklet takes them.
	#terms(): Omit<Latency, "type" | "clock"> {
		return {
			latency: (this.#backpressure.floor / this.rate) * 1000,
			bound: this.#bound.asMillis(),
		};
	}

	/** Whether audio reached the speaker since the ring last stalled, not only the output's queue. */
	get sounding(): boolean {
		const heard = this.#sounding();
		return this.#started !== undefined && heard !== undefined && heard >= this.#started;
	}

	// The context time sounding now, in seconds, or undefined before the output has played anything.
	// The browser reports its output position with the instant it was heard, on the page's clock.
	#sounding(): number | undefined {
		const position = this.#context.getOutputTimestamp?.();
		if (position?.performanceTime && position.contextTime !== undefined) {
			const elapsed = (now().since(Instant.ZERO).asMillis() - position.performanceTime) / 1000;
			// Safari reports the position its device callback takes rather than the one sounding, which
			// leaves out the latency after it: 10 ms on a phone's speaker, 200 to 300 on Bluetooth.
			// Nothing sounds sooner than that after it renders.
			const heard = this.#context.currentTime - latency(this.#context.outputLatency).asSecs();
			return Math.min(position.contextTime + elapsed, heard);
		}
		// Chromium reports zero until the first audible callback. currentTime still advances,
		// so account for the complete device latency rather than dropping the clock update.
		if (!Number.isFinite(this.#context.currentTime) || this.#context.currentTime <= 0) return undefined;
		return (
			this.#context.currentTime -
			latency(this.#context.baseLatency).add(latency(this.#context.outputLatency)).asSecs()
		);
	}

	// Fold in the output latency the context reports now. `baseLatency` is the callback the context
	// renders at once; `outputLatency`, where reported, the rest of the way to the speaker.
	#observeOutput(): void {
		const context = this.#context;
		const heard = this.#latency.observe(latency(context.outputLatency), now());
		this.#output.set(latency(context.baseLatency).add(heard));
	}

	// Fold in how far the context renders ahead of the output position sounding at `heard`. The
	// position is only as fine as a render callback, so a smaller move is left alone, since a signal
	// that notifies on every state report would wake whatever reads it as often.
	#observeLead(heard: number | undefined): void {
		const lead =
			heard === undefined ? this.#output.peek() : Duration.secs(Math.max(0, this.#context.currentTime - heard));
		if (Math.abs(lead.asMillis() - this.#lead.peek().asMillis()) >= LEAD_STEP) this.#lead.set(lead);
	}

	// Where the playhead sounding at context time `heard` stands, from what the worklet rendered: the
	// report rendered last at or before it, advanced at real time up to the next. Without a position,
	// the reported playhead.
	#heardAt(state: State, heard: number | undefined): number {
		if (heard === undefined) {
			this.#rendered = [];
			return state.timestamp;
		}
		const rendered = this.#rendered;
		rendered.push({ time: state.time, timestamp: state.timestamp });
		while (rendered.length > 1 && rendered[1].time <= heard) rendered.shift();
		// A device can stop advancing its output timestamp while a page is hidden. Keep
		// interpolation bounded even when state reports continue arriving, while retaining
		// the bracket around `heard` so a stalled output never extrapolates backward.
		if (rendered.length > 64) rendered.splice(2, rendered.length - 64);
		const [at, next] = rendered;
		const projected = at.timestamp + (heard - at.time) * 1_000_000;
		return Math.max(0, next ? Math.min(projected, next.timestamp) : Math.min(projected, at.timestamp));
	}

	#sendClock(heard: number | undefined): void {
		const clock = this.#sync;
		if (!clock) return;
		const msg: Clock = { type: "clock", ...this.#read(clock.position(), clock.anchor(), heard) };
		this.#worklet.port.postMessage(msg);
	}

	// Where the shared clock stands, in the ring's coordinates, against the context time sounding at
	// the same instant, so the ring renders each sample to sound when the clock says it is due. The
	// reading carries the context's time it was taken at, so a late message misplaces neither.
	#read(position: number | undefined, reference: number | undefined, heard: number | undefined): Reading {
		const time = this.#context.currentTime;
		const last = this.#reference;
		this.#reference = reference;
		if (position === undefined || heard === undefined) {
			this.#offset = undefined;
			return { time };
		}
		// A reference move is a step of the clock, not where a reading landed, so the offset takes it whole.
		const moved = last !== undefined && reference !== undefined ? (last - reference) * 1000 : 0;
		// The ring already holds presentation time (Opus output lands a pre-skip before its frame
		// timestamp), so the clock maps onto it unshifted.
		const offset = position * 1000 - heard * 1_000_000;
		const previous = this.#offset === undefined ? undefined : this.#offset + moved;
		this.#offset =
			previous !== undefined && Math.abs(offset - previous) < JUMP ? Math.max(offset, previous - FALL) : offset;
		return { timestamp: this.#offset + time * 1_000_000, time };
	}

	/**
	 * Note that a frame arrived whose media ends at `end`, on the decoder's timeline. How far it reaches
	 * past the playhead is the depth the ring slows down to keep, decoded or not.
	 */
	received(end: Duration): void {
		const msg: Received = { type: "received", end: end.asMicros() - this.#backpressure.offset };
		this.#worklet.port.postMessage(msg);
	}

	/**
	 * Note that the decoder produced output ending at `end` on its own timeline, which lands in the ring
	 * `offset` behind it unless it was discarded.
	 */
	decoded(end: number, offset?: number): void {
		this.#backpressure.decoded(end, offset);
	}

	/** Note that the decoder closed or reset, dropping every frame still decoding. */
	dropped(): void {
		this.#backpressure.dropped();
	}

	/**
	 * Insert audio samples at the given timestamp, transferring their buffers. A write may land out of
	 * order, but samples behind what live playback already staged, up to 30 ms past the playhead, are dropped.
	 */
	insert(timestamp: number, data: Float32Array[]): void {
		const end = timestamp + ((data[0]?.length ?? 0) / this.rate) * 1_000_000;
		this.#backpressure.inserted(timestamp, end);
		const msg: Data = { type: "data", data, timestamp };
		// Transfer the ArrayBuffers to avoid a copy: the caller loses access to them.
		this.#worklet.port.postMessage(
			msg,
			data.map((d) => d.buffer),
		);
	}

	/**
	 * Update the target delay, and how far audio may trail the shared clock before the ring snaps onto
	 * it. The ring holds up to a fixed floor of the delay decoded, and the rest stays encoded upstream.
	 * A moved delay moves the clock, which the ring plays onto like any other lag.
	 */
	setLatency(delay: Duration, bound: Duration = this.#bound): void {
		this.#bound = bound;
		this.#backpressure.setLatency(this.held(delay), bound);
		// The clock moves with the delay, so its offset starts over, from a reading sent with the terms.
		this.#offset = undefined;
		const sync = this.#sync;
		const msg: Latency = {
			type: "latency",
			...this.#terms(),
			...(sync && { clock: this.#read(sync.position(), sync.anchor(), this.#sounding()) }),
		};
		this.#worklet.port.postMessage(msg);
	}

	/**
	 * Note the newest media timestamp queued ahead of the decoder, or undefined once none is. The
	 * queue is what covers the part of the target held encoded before playback starts.
	 */
	queued(newest: number | undefined): void {
		this.#backpressure.queued(newest);
	}

	/** Note whether the publisher finished the track being decoded, so nothing more will queue. */
	complete(complete: boolean): void {
		this.#backpressure.complete(complete);
	}

	/**
	 * Drop buffered samples at or after `timestamp`, keeping what is already due.
	 *
	 * Used when a new track takes over the timeline: its samples overwrite the slots they land on,
	 * but the previous track's write-ahead tail would otherwise play once the new audio runs out.
	 * Unlike `reset()` this keeps playing, so there's no gap at the handover. An end the previous
	 * track declared no longer holds: the new audio follows it like the next utterance.
	 */
	truncate(timestamp: number): void {
		this.#backpressure.truncated(timestamp);
		if (this.#tail !== undefined) this.#tail = Math.min(this.#tail, timestamp);
		const msg: Truncate = { type: "truncate", timestamp };
		this.#worklet.port.postMessage(msg);
	}

	/**
	 * Note that the publisher declared its audio ends at `timestamp`, less any codec delay that leaves
	 * the decoded audio short of it, so running dry there plays comfort noise rather than counting as
	 * an underrun, until the next audio plays.
	 */
	end(timestamp: number): void {
		this.#tail = timestamp;
		const msg: End = { type: "end", timestamp };
		this.#worklet.port.postMessage(msg);
	}

	/**
	 * Flush buffered samples and re-stall, ready to anchor the next utterance (buffered mode).
	 * `dropQueued` also clears the encoded admission state for an interrupted playback.
	 */
	reset(dropQueued = false): void {
		this.#reset(false, dropQueued);
	}

	/**
	 * The next utterance after a declared end: flush and re-anchor once playback ran out at the end,
	 * or keep playing into it while the end's audio still plays. The playhead is unknown here until
	 * the worklet reports which.
	 */
	next(): void {
		this.#reset(true);
	}

	#reset(next: boolean, dropQueued = false): void {
		if (!next) {
			this.#tail = undefined;
			this.#started = undefined;
		}
		this.#epoch++;
		const msg: Reset = {
			type: "reset",
			epoch: this.#epoch,
			...(next && { next }),
			...(this.#playing && { playing: this.#playing.peek() }),
		};
		this.#worklet.port.postMessage(msg);
		this.#backpressure.reset(dropQueued);
		this.#offset = undefined;
		this.#rendered = [];
	}

	/**
	 * Resolve once a frame at `timestamp` may be decoded, so the caller holds it encoded until then
	 * instead of decoding it too far ahead of the floor-sized ring. Resolves at once for live playback
	 * whose whole target fits the floor. Resolves early, releasing the wait, once `signal` aborts.
	 */
	wait(timestamp: number, signal: AbortSignal): Promise<void> {
		// An aborted loop already dropped what it was decoding, so it must not count another frame.
		if (signal.aborted) return Promise.resolve();
		if (this.stale(timestamp)) {
			this.#backpressure.pass(timestamp);
			return Promise.resolve();
		}
		// The worklet-reported playhead lags by a state-message interval, which only holds frames longer.
		return this.#backpressure.wait(timestamp, signal);
	}

	/** Whether the output device already holds this entire packet, even if it hasn't sounded yet. */
	rendered(end: number): boolean {
		const head = this.#backpressure.playhead;
		return head !== undefined && end <= head;
	}

	/**
	 * Whether media at `timestamp`, in microseconds, trails the shared clock past the bound, so the ring
	 * would skip it unheard, as a publisher's replayed backlog does on a rejoin. The decoder still
	 * decodes it to warm the codec, but writes none of it: a ring anchored on it would play catch-up
	 * instead of the live edge. Audio up to a declared end is never stale, since the ring plays a
	 * finite tail out rather than skip it.
	 */
	stale(timestamp: number): boolean {
		if (this.#tail !== undefined && timestamp <= this.#tail) return false;
		const position = this.#sync?.position();
		if (position === undefined) return false;
		return position * 1000 - timestamp > Math.max(this.#bound.asMicros(), WINDOW);
	}

	/** Stop observing the worklet and release every pending wait. */
	close(): void {
		this.#backpressure.close(); // never leave a decode loop awaiting a closed buffer
		this.#signals.close();
	}
}
