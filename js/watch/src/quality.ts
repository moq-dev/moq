import { Duration, now } from "@moq/clock";
import * as Hang from "@moq/hang";
import type * as Moq from "@moq/net";
import { type Dispose, Effect, type Getter, Signal } from "@moq/signals";
import type * as Audio from "./audio/index.ts";
import { collect, type Received } from "./feedback.ts";
import type { PlayerState } from "./state.ts";
import type * as Video from "./video/index.ts";

/** A viewer quality evidence item, grouped by the part of playback that produced it. */
export type PlayerQualityEvidence = {
	/** Evidence from the receive transport. */
	transport: Hang.Health.Evidence[];
	/** Evidence from each selected media rendition. */
	renditions: Record<string, Hang.Health.Evidence[]>;
};

/** The serializable quality numbers for the selected video rendition. */
export type PlayerVideoQuality = {
	/** The selected rendition ID. */
	rendition?: string;
	/** The selected codec. */
	codec?: string;
	/** The coded width in pixels. */
	width?: number;
	/** The coded height in pixels. */
	height?: number;
	/** Receive bitrate measured over the last report interval. */
	bitrateBps?: number;
	/** Decoded frames per second measured over the last report interval. */
	fps?: number;
	/** Contiguous buffered media ahead of the playhead, in milliseconds. */
	bufferedMs: number;
	/** Cumulative decoded frames. */
	frames: number;
	/** Cumulative encoded bytes received. */
	bytes: number;
	/** Cumulative late frames. */
	late: number;
	/** Cumulative decoder errors. */
	errors: number;
	/** Cumulative playback stalls. */
	stalls: number;
	/** Cumulative time stalled, including a stall in progress, in milliseconds. */
	stalledMs: number;
};

/** The serializable quality numbers for the selected audio rendition. */
export type PlayerAudioQuality = {
	/** The selected rendition ID. */
	rendition?: string;
	/** The selected codec. */
	codec?: string;
	/** The decoded sample rate in Hz. */
	sampleRate?: number;
	/** The decoded channel count. */
	channels?: number;
	/** Receive bitrate measured over the last report interval. */
	bitrateBps?: number;
	/** Measured arrival jitter, in milliseconds. */
	jitterMs?: number;
	/** Contiguous buffered media ahead of the playhead, in milliseconds. */
	bufferedMs: number;
	/** Cumulative decoded frames. */
	frames: number;
	/** Cumulative encoded bytes received. */
	bytes: number;
	/** Cumulative late frames. */
	late: number;
	/** Cumulative decoder errors. */
	errors: number;
	/** Cumulative playback stalls. */
	stalls: number;
	/** Cumulative time stalled, including a stall in progress, in milliseconds. */
	stalledMs: number;
	/** Cumulative audio underruns. */
	underruns: number;
	/** Cumulative audio skips. */
	skips: number;
	/** Cumulative trimmed audio, in milliseconds. */
	trimmedMs: number;
	/** Cumulative accelerated audio, in milliseconds. */
	acceleratedMs: number;
};

/** A demand-driven, plain-data snapshot of playback quality. */
export type PlayerQuality = {
	/** Elapsed monotonic time to the first painted video frame or audible audio, in milliseconds. */
	startupMs?: number;
	/** The resolved playback delay, in milliseconds. */
	delayMs: number;
	/** Signed video timestamp minus audio timestamp, in milliseconds. */
	avSkewMs?: number;
	/** Quality of the selected video rendition. */
	video?: PlayerVideoQuality;
	/** Quality of the selected audio rendition. */
	audio?: PlayerAudioQuality;
	/** Receive transport measurements. */
	transport?: {
		/** The wire transport in use. */
		transport?: Moq.Connection.Transport;
		/** Latest round-trip estimate, in milliseconds. */
		rttMs?: number;
		/** Peer receive estimate, in bits per second. */
		estimatedRecvBps?: number;
		/** This player's receive grant, in bits per second. */
		grantBps?: number;
	};
	/** Viewer health verdict. */
	verdict: Hang.Health.Verdict;
	/** Health evidence grouped by transport and rendition. */
	evidence: PlayerQualityEvidence;
};

type QualityProps = {
	started: Getter<ReturnType<typeof now> | undefined>;
	first: Getter<ReturnType<typeof now> | undefined>;
	state: Getter<PlayerState>;
	grant: Getter<number | undefined>;
	connection: Getter<Moq.Connection | undefined>;
	broadcast: Getter<QualityBroadcast>;
	sync: QualitySync;
	video: QualityVideo;
	audio: QualityAudio;
	renderer: QualityRenderer;
};

type QualityBroadcast = {
	path: Getter<Moq.Path.Valid>;
	out: { active: Getter<Moq.Broadcast.Consumer | undefined> };
};

type QualitySync = {
	out: { delay: Getter<Duration> };
	now(): Duration | undefined;
};

type QualityVideo = {
	source: { out: { config: Getter<QualityVideoConfig | undefined>; track: Getter<string | undefined> } };
	out: Pick<Video.DecoderOutput, "stats" | "timestamp" | "buffered" | "stalled" | "ended">;
	feedback(path: Moq.Path.Valid): Record<string, Received>;
};

type QualityAudio = {
	in: { enabled: Getter<boolean> };
	source: { out: { config: Getter<QualityAudioConfig | undefined>; track: Getter<string | undefined> } };
	out: Pick<Audio.DecoderOutput, "stats" | "timestamp" | "blocked" | "stalled" | "jitter" | "buffered" | "ended">;
	feedback(path: Moq.Path.Valid): Record<string, Received>;
	corrections?: (path: Moq.Path.Valid) => Record<string, AudioCorrection>;
};

type QualityRenderer = { out: Pick<Video.RendererOutput, "timestamp"> };

type QualityVideoConfig = { codec: string; codedWidth?: number; codedHeight?: number };
type QualityAudioConfig = { codec: string; sampleRate?: number; numberOfChannels?: number };
type AudioCorrection = { skips: number; trimmedMs: number; acceleratedMs: number };

type CounterSample = {
	at: ReturnType<typeof now>;
	v?: { bytes: number; frames: number };
	a?: { bytes: number; frames: number };
};

type VideoTotals = {
	bytes: number;
	decoded: number;
	late: number;
	errors: number;
	stalls: number;
	stalled: number;
};

type AudioTotals = Pick<VideoTotals, "bytes" | "decoded" | "late" | "errors" | "stalls" | "stalled"> & {
	underruns: number;
	skips: number;
	trimmedMs: number;
	acceleratedMs: number;
};

type HealthReport = Hang.Health.Report<Hang.Echo.Snapshot>;

const EMPTY_EVIDENCE: PlayerQualityEvidence = { transport: [], renditions: {} };

/** Build a demand-driven quality getter and stop all observation when its last reader leaves. */
export function observeQuality(parent: Effect, props: QualityProps): Getter<PlayerQuality> {
	let observation: Observation | undefined;
	const output = new DemandSignal(initial(props.state.peek()), {
		initial: () => initial(props.state.peek()),
		start() {
			observation = new Observation(props, (quality) => output.set(quality));
		},
		stop() {
			observation?.close();
			observation = undefined;
		},
	});
	parent.cleanup(() => output.close());
	return output;
}

function initial(state: PlayerState): PlayerQuality {
	return {
		delayMs: 0,
		verdict: state.kind === "failed" || state.kind === "unsupported" ? "unhealthy" : "unknown",
		evidence: EMPTY_EVIDENCE,
	};
}

/** A Signal that starts and stops its producer with its first and last observer. */
class DemandSignal<T> implements Getter<T> {
	readonly #signal: Signal<T>;
	readonly #initial: () => T;
	readonly #start: () => void;
	readonly #stop: () => void;
	#observers = 0;
	#stopping = false;
	#closed = false;

	constructor(value: T, handlers: { initial: () => T; start: () => void; stop: () => void }) {
		this.#signal = new Signal(value);
		this.#initial = handlers.initial;
		this.#start = handlers.start;
		this.#stop = handlers.stop;
	}

	peek(): T {
		return this.#observers === 0 && !this.#stopping ? this.#initial() : this.#signal.peek();
	}

	changed(): Promise<T>;
	changed(fn: (value: T) => void): Dispose;
	changed(fn?: (value: T) => void): Promise<T> | Dispose {
		if (!fn) return new Promise<T>((resolve) => this.changed(resolve));
		let active = true;
		const dispose = this.#signal.changed((value) => {
			if (!active) return;
			active = false;
			try {
				fn(value);
			} finally {
				release();
			}
		});
		const release = this.#observe();
		return () => {
			if (!active) return;
			active = false;
			dispose();
			if (this.#closed) return;
			release();
		};
	}

	subscribe(fn: (value: T) => void): Dispose {
		const dispose = this.#signal.subscribe(fn);
		const release = this.#observe();
		return () => {
			dispose();
			if (this.#closed) return;
			release();
		};
	}

	watch(fn: (value: T) => void): Dispose {
		const dispose = this.#signal.watch(fn);
		const release = this.#observe();
		return () => {
			dispose();
			if (this.#closed) return;
			release();
		};
	}

	set(value: T): void {
		this.#signal.set(value);
	}

	close(): void {
		if (this.#closed) return;
		const observed = this.#observers > 0 || this.#stopping;
		this.#closed = true;
		this.#stopping = false;
		if (observed) this.#stop();
		this.#observers = 0;
		this.#signal.set(this.#initial());
	}

	#observe(): Dispose {
		if (this.#closed) return () => {};
		if (this.#observers++ === 0) {
			if (this.#stopping) this.#stopping = false;
			else this.#start();
		}
		let active = true;
		return () => {
			if (!active) return;
			active = false;
			if (--this.#observers !== 0) return;
			this.#stopping = true;
			queueMicrotask(() => {
				if (!this.#stopping || this.#observers !== 0 || this.#closed) return;
				this.#stopping = false;
				this.#stop();
				this.#signal.set(this.#initial());
			});
		};
	}
}

class Observation {
	readonly #props: QualityProps;
	readonly #set: (quality: PlayerQuality) => void;
	readonly #timer = new Effect();
	readonly #disposes: Dispose[] = [];
	#connectionDisposes: Dispose[] = [];
	#previous?: HealthReport;
	#health?: Hang.Health.Health;
	#lastCounters?: CounterSample;
	#rates: { video?: { bitrateBps?: number; fps?: number }; audio?: { bitrateBps?: number } } = {};
	#broadcast?: Moq.Broadcast.Consumer;
	// Which playheads moved since each was last held. A held one keeps its old position until the
	// first report after it resumes, so comparing it to the other's reads the whole hold as skew.
	#moved = { audio: false, video: false };

	constructor(props: QualityProps, set: (quality: PlayerQuality) => void) {
		this.#props = props;
		this.#set = set;
		this.#subscribe(props.state, ({ kind }) => {
			if (kind !== "playing" && kind !== "buffering") this.#moved = { audio: false, video: false };
		});
		this.#subscribe(props.grant);
		const resetBroadcast = () => {
			this.#broadcast = undefined;
			this.#previous = undefined;
			this.#health = undefined;
			this.#lastCounters = undefined;
			this.#rates = {};
		};
		let activeDispose: Dispose | undefined;
		const attachBroadcast = (broadcast: QualityBroadcast) => {
			activeDispose?.();
			activeDispose = broadcast.out.active.subscribe(() => {
				resetBroadcast();
				this.#publish();
			});
			resetBroadcast();
			this.#publish();
		};
		const broadcastDispose = props.broadcast.subscribe(attachBroadcast);
		this.#disposes.push(() => {
			broadcastDispose();
			activeDispose?.();
		});
		attachBroadcast(props.broadcast.peek());
		this.#subscribe(props.video.source.out.track, () => {
			this.#lastCounters = undefined;
			this.#rates = {};
		});
		this.#subscribe(props.sync.out.delay);
		this.#subscribe(props.video.source.out.config);
		this.#subscribe(props.video.out.stats, undefined, false);
		const videoMoved = () => {
			this.#moved.video = true;
		};
		this.#subscribe(props.video.out.timestamp, videoMoved, false);
		this.#subscribe(props.video.out.ended, undefined, false);
		this.#subscribe(props.video.out.buffered, undefined, false);
		this.#subscribe(props.audio.source.out.config);
		this.#subscribe(props.audio.source.out.track, () => {
			this.#lastCounters = undefined;
			this.#rates = {};
		});
		this.#subscribe(
			props.audio.out.timestamp,
			() => {
				this.#moved.audio =
					props.audio.in.enabled.peek() && !props.audio.out.blocked.peek() && !props.audio.out.stalled.peek();
			},
			false,
		);
		const audioHeld = () => {
			this.#moved.audio = false;
		};
		// Muted, or at a DVR speed other than 1, audio stops where it was.
		this.#subscribe(props.audio.in.enabled, audioHeld, false);
		this.#subscribe(props.audio.out.blocked, audioHeld, false);
		this.#subscribe(props.audio.out.stalled, audioHeld, false);
		this.#subscribe(props.audio.out.ended, undefined, false);
		this.#subscribe(props.audio.out.jitter, undefined, false);
		this.#subscribe(props.audio.out.buffered, undefined, false);
		this.#subscribe(props.renderer.out.timestamp, videoMoved, false);
		this.#subscribe(props.connection, (connection) => this.#attachConnection(connection));
		this.#attachConnection(props.connection.peek());
		this.#timer.interval(() => this.#report(), Hang.Report.INTERVAL);
		this.#report();
	}

	close(): void {
		this.#timer.close();
		for (const dispose of this.#disposes.splice(0)) dispose();
		for (const dispose of this.#connectionDisposes.splice(0)) dispose();
	}

	#subscribe<T>(source: Getter<T>, callback?: (value: T) => void, publish = true): void {
		const dispose = source.subscribe((value) => {
			callback?.(value);
			if (publish) this.#publish();
		});
		this.#disposes.push(dispose);
	}

	#attachConnection(connection: Moq.Connection | undefined): void {
		for (const dispose of this.#connectionDisposes.splice(0)) dispose();
		if (!connection) {
			this.#publish();
			return;
		}
		for (const source of [connection.probe, connection.sample, connection.transport]) {
			this.#connectionDisposes.push(source.subscribe(() => {}));
		}
		this.#publish();
	}

	#report(): void {
		const at = now();
		const video = this.#videoTotals();
		const audio = this.#audioTotals();
		const previous = this.#lastCounters;
		if (previous) {
			const elapsed = at.since(previous.at).asMillis();
			if (elapsed > 0) {
				this.#rates.video = rates(previous.v, video && { bytes: video.bytes, frames: video.decoded }, elapsed);
				this.#rates.audio = { bitrateBps: rate(previous.a?.bytes, audio?.bytes, elapsed) };
			}
		}
		this.#lastCounters = {
			at,
			v: video && { bytes: video.bytes, frames: video.decoded },
			a: audio && { bytes: audio.bytes, frames: audio.decoded },
		};

		const state = this.#props.state.peek();
		const current = this.#healthReport();
		let health: Hang.Health.Health | undefined;
		if ((state.kind === "playing" || state.kind === "buffering") && this.#previous) {
			const sample = Hang.Health.withUptime(
				{ current, interval: Duration.ZERO, age: Duration.ZERO },
				this.#previous,
			);
			health = Hang.Health.viewer(sample);
		} else {
			this.#previous = undefined;
			this.#health = undefined;
		}
		this.#health = health;
		if (state.kind === "playing" || state.kind === "buffering") this.#previous = current;
		this.#publish(health);
	}

	#healthReport(): HealthReport {
		const broadcast = this.#props.broadcast.peek();
		const path = broadcast.path.peek();
		const active = broadcast.out.active.peek();
		const input: Hang.Echo.SnapshotInput = {
			transport: Hang.Report.transport(
				"receive",
				this.#props.started.peek() ?? now(),
				this.#props.connection.peek()?.probe.peek(),
				this.#props.connection.peek()?.sample.peek(),
				this.#props.connection.peek()?.transport.peek(),
			),
			renditions: collect([this.#props.video, this.#props.audio], path),
		};
		const snapshot = Hang.Echo.SnapshotSchema.parse(input);
		return { observer: { path, identity: active?.identity }, snapshot };
	}

	#publish(health?: Hang.Health.Health): void {
		const state = this.#props.state.peek();
		const active = this.#props.broadcast.peek().out.active.peek();
		let changed = false;
		if (active !== this.#broadcast) {
			changed = true;
			this.#broadcast = active;
			this.#lastCounters = undefined;
			this.#rates = {};
		}
		const rendererTimestamp = this.#props.renderer.out.timestamp.peek();
		const audioTimestamp = this.#props.audio.out.timestamp.peek();
		const started = this.#props.started.peek();
		const first = this.#props.first.peek();
		const startupMs =
			!changed && started !== undefined && first !== undefined
				? Math.floor(first.since(started).asMillis())
				: undefined;
		const videoTimestamp = rendererTimestamp ?? this.#props.video.out.timestamp.peek();
		const avSkewMs =
			(state.kind === "playing" || state.kind === "buffering") &&
			this.#moved.audio &&
			this.#moved.video &&
			!state.audioBlocked &&
			!state.videoHidden &&
			!this.#props.audio.out.blocked.peek() &&
			!this.#props.audio.out.stalled.peek() &&
			!this.#props.video.out.stalled.peek() &&
			!this.#props.audio.out.ended.peek() &&
			!this.#props.video.out.ended.peek() &&
			videoTimestamp !== undefined &&
			audioTimestamp !== undefined
				? Math.floor(videoTimestamp.asMillis() - audioTimestamp.asMillis())
				: undefined;
		const currentHealth = health ?? this.#health;
		const gated =
			state.kind === "failed" || state.kind === "unsupported"
				? "unhealthy"
				: state.kind === "playing" || state.kind === "buffering"
					? (currentHealth?.verdict ?? "unknown")
					: "unknown";
		const evidence =
			state.kind === "playing" || state.kind === "buffering"
				? evidenceOf(currentHealth, [
						this.#props.video.source.out.track.peek(),
						this.#props.audio.source.out.track.peek(),
					])
				: EMPTY_EVIDENCE;
		const quality: PlayerQuality = {
			...(startupMs === undefined ? {} : { startupMs }),
			delayMs: Math.floor(this.#props.sync.out.delay.peek().asMillis()),
			...(avSkewMs === undefined ? {} : { avSkewMs }),
			...this.#videoQuality(),
			...this.#audioQuality(),
			...this.#transportQuality(),
			verdict: gated,
			evidence,
		};
		this.#set(quality);
	}

	#videoQuality(): { video?: PlayerVideoQuality } {
		const config = this.#props.video.source.out.config.peek();
		if (!config) return {};
		const rendition = this.#props.video.source.out.track.peek();
		const totals = this.#videoTotals();
		return {
			video: {
				rendition,
				codec: config.codec,
				width: config.codedWidth,
				height: config.codedHeight,
				...this.#rates.video,
				bufferedMs: buffered(
					this.#props.video.out.buffered.peek(),
					later(
						this.#props.sync.now(),
						later(this.#props.renderer.out.timestamp.peek(), this.#props.video.out.timestamp.peek()),
					),
				),
				frames: totals.decoded,
				bytes: totals.bytes,
				late: totals.late,
				errors: totals.errors,
				stalls: totals.stalls,
				stalledMs: Math.floor(totals.stalled),
			},
		};
	}

	#audioQuality(): { audio?: PlayerAudioQuality } {
		const config = this.#props.audio.source.out.config.peek();
		if (!config) return {};
		const rendition = this.#props.audio.source.out.track.peek();
		const totals = this.#audioTotals();
		return {
			audio: {
				rendition,
				codec: config.codec,
				sampleRate: config.sampleRate,
				channels: config.numberOfChannels,
				...this.#rates.audio,
				jitterMs: this.#props.audio.out.jitter.peek()?.asMillis(),
				bufferedMs: buffered(
					this.#props.audio.out.buffered.peek(),
					later(this.#props.sync.now(), this.#props.audio.out.timestamp.peek()),
				),
				frames: totals.decoded,
				bytes: totals.bytes,
				late: totals.late,
				errors: totals.errors,
				stalls: totals.stalls,
				stalledMs: Math.floor(totals.stalled),
				underruns: totals.underruns,
				skips: totals.skips,
				trimmedMs: totals.trimmedMs,
				acceleratedMs: totals.acceleratedMs,
			},
		};
	}

	#videoTotals(): VideoTotals {
		const rendition = this.#props.video.source.out.track.peek();
		const received = rendition
			? this.#props.video.feedback(this.#props.broadcast.peek().path.peek())[rendition]
			: undefined;
		return {
			bytes: received?.bytes ?? 0,
			decoded: received?.decoded ?? 0,
			late: received?.late ?? 0,
			errors: received?.errors ?? 0,
			stalls: received?.stalls ?? 0,
			stalled: received?.stalled ?? 0,
		};
	}

	#audioTotals(): AudioTotals {
		const rendition = this.#props.audio.source.out.track.peek();
		const path = this.#props.broadcast.peek().path.peek();
		const received = rendition ? this.#props.audio.feedback(path)[rendition] : undefined;
		const correction = rendition ? this.#props.audio.corrections?.(path)[rendition] : undefined;
		return {
			bytes: received?.bytes ?? 0,
			decoded: received?.decoded ?? 0,
			late: received?.late ?? 0,
			errors: received?.errors ?? 0,
			stalls: received?.stalls ?? 0,
			stalled: received?.stalled ?? 0,
			underruns: received?.underruns ?? 0,
			skips: correction?.skips ?? 0,
			trimmedMs: correction?.trimmedMs ?? 0,
			acceleratedMs: correction?.acceleratedMs ?? 0,
		};
	}

	#transportQuality(): { transport?: PlayerQuality["transport"] } {
		const connection = this.#props.connection.peek();
		if (!connection) return {};
		const probe = connection.probe.peek();
		const transport = connection.transport.peek();
		const grant = this.#props.grant.peek();
		return {
			transport: {
				transport,
				rttMs: probe?.rtt?.asMillis(),
				estimatedRecvBps: probe?.estimatedRecvRate,
				grantBps: grant,
			},
		};
	}
}

function evidenceOf(health: Hang.Health.Health | undefined, renditions: (string | undefined)[]): PlayerQualityEvidence {
	if (!health) return EMPTY_EVIDENCE;
	const selected = new Set(renditions.filter((id): id is string => id !== undefined));
	return {
		transport: health.transport.evidence.map((item) => ({ ...item })),
		renditions: Object.fromEntries(
			Object.entries(health.renditions)
				.filter(
					([id, rendition]) =>
						selected.has(id) || rendition.verdict === "degraded" || rendition.verdict === "unhealthy",
				)
				.map(([id, rendition]) => [id, rendition.evidence.map((item) => ({ ...item }))]),
		),
	};
}

function rate(previous: number | undefined, current: number | undefined, elapsed: number): number | undefined {
	if (previous === undefined || current === undefined || current < previous || elapsed <= 0) return undefined;
	return Math.floor(((current - previous) * 8000) / elapsed);
}

function rates(
	previous: { bytes: number; frames: number } | undefined,
	current: { bytes: number; frames: number } | undefined,
	elapsed: number,
): { bitrateBps?: number; fps?: number } {
	const bitrateBps = rate(previous?.bytes, current?.bytes, elapsed);
	const fps =
		previous && current && current.frames >= previous.frames && elapsed > 0
			? (current.frames - previous.frames) * (1000 / elapsed)
			: undefined;
	return { ...(bitrateBps === undefined ? {} : { bitrateBps }), ...(fps === undefined ? {} : { fps }) };
}

function later(a: Duration | undefined, b: Duration | undefined): Duration | undefined {
	if (!a) return b;
	if (!b) return a;
	return a.max(b);
}

function buffered(ranges: { start: Duration; end: Duration }[], playhead: Duration | undefined): number {
	if (!playhead) return 0;
	for (const range of ranges) {
		// Only the range containing the playhead contributes. A future, disjoint range
		// cannot be part of the contiguous buffer ahead of it.
		if (range.start.gt(playhead)) return 0;
		if (range.end.gt(playhead)) {
			return Math.floor(range.end.saturatingSub(playhead).asMillis());
		}
	}
	return 0;
}
