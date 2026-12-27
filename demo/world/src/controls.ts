/**
 * Publishes this viewer's input as a `control` broadcast, only while it gives any.
 *
 * @module
 */

import { Duration, Instant, now } from "@moq/clock";
import * as Json from "@moq/json";
import * as Moq from "@moq/net";
import type { Latency } from "./latency.ts";
import type { Control } from "./schemas.ts";

/** The `KeyboardEvent.code` values that steer. */
const KEYS: ReadonlySet<string> = new Set([
	"KeyW",
	"KeyA",
	"KeyS",
	"KeyD",
	"ArrowUp",
	"ArrowDown",
	"ArrowLeft",
	"ArrowRight",
]);

// Stop publishing after a minute without input or a held key.
const IDLE = Duration.secs(60);

/** Inputs of {@link Controls}. */
interface ControlsProps {
	/** Where to publish, or undefined while disconnected. */
	origin: Moq.Signals.Getter<Pick<Moq.Origin.Table, "route"> | undefined>;
	/** The prefix viewers publish beneath. */
	viewerPrefix: Moq.Signals.Getter<Moq.Path.Valid>;
	/** Told of each input event sent. */
	latency: Latency;
}

interface Session {
	id: string;
	route: Moq.Origin.Route;
	producer: Json.Snapshot.Producer<Control>;
}

/** This viewer's held keys and drag, and the broadcast that carries them. */
export class Controls {
	#latency: Latency;
	#in: Pick<ControlsProps, "origin" | "viewerPrefix">;
	#session = new Moq.Signals.Signal<Session | undefined>(undefined);
	// Never restarts, so a sequence from an earlier broadcast cannot pass for a later one's.
	#sequence = new Moq.Signals.Signal(0);
	#held = new Moq.Signals.Signal(false);
	#keys = new Set<string>();
	#pointer: [number, number] = [0, 0];
	#micros = 0;
	#signals = new Moq.Signals.Effect();

	/** This viewer's id, the last segment of its broadcast, while it publishes. */
	readonly viewer: Moq.Signals.Getter<string | undefined>;

	constructor(props: ControlsProps) {
		this.#latency = props.latency;
		this.#in = props;
		this.viewer = new Moq.Signals.Derived([this.#session], (session) => session?.id);
		// Input for a lost connection or another world must not replay into the next.
		this.#signals.run((effect) => {
			effect.get(props.origin);
			effect.get(props.viewerPrefix);
			effect.cleanup(() => this.#stop());
		});
		this.#signals.run(this.#runIdle.bind(this));
	}

	/** Start publishing if connected, with nothing held and no drag. Does nothing while publishing. */
	start(): void {
		const origin = this.#in.origin.peek();
		if (!origin || this.#session.peek()) return;
		// A new id each time, so a producer never mistakes the broadcast for one that ended.
		const id = randomId();
		const route = origin.route(Moq.Path.from(this.#in.viewerPrefix.peek(), id));
		const track = route.broadcast.createTrack("control", { timescale: Moq.Time.Timescale.MICRO });
		if (!track) throw new Error("the control track already exists");
		this.#session.set({ id, route, producer: new Json.Snapshot.Producer<Control>({ track, deltas: false }) });
		// The producer measures drags from its first snapshot, so send this one before any.
		this.#send();
	}

	/** Press a key at the event time `at`, returning whether it is a control. */
	press(code: string, at: number): boolean {
		if (!KEYS.has(code)) return false;
		this.start();
		if (this.#session.peek() && !this.#keys.has(code)) {
			this.#keys.add(code);
			this.#send(at);
		}
		return true;
	}

	/** Release a key. */
	release(code: string): void {
		if (this.#keys.delete(code)) this.#send();
	}

	/** Release every key, as when focus leaves. */
	releaseAll(): void {
		if (!this.#keys.size) return;
		this.#keys.clear();
		this.#send();
	}

	/** Drag by a distance in pixels at the event time `at`. */
	drag(dx: number, dy: number, at: number): void {
		this.start();
		if (!this.#session.peek()) return;
		const before = this.#rounded();
		this.#pointer = [this.#pointer[0] + dx, this.#pointer[1] + dy];
		const [x, y] = this.#rounded();
		if (x !== before[0] || y !== before[1]) this.#send(at);
	}

	/** Stop publishing. Idempotent. */
	close(): void {
		this.#signals.close();
	}

	#rounded(): [number, number] {
		return [Math.round(this.#pointer[0]), Math.round(this.#pointer[1])];
	}

	// Publish the current state, awaiting its picture if an event at `at` changed it.
	#send(at?: number): void {
		const session = this.#session.peek();
		if (!session) return;
		const sequence = (this.#sequence.peek() + 1) >>> 0;
		this.#sequence.set(sequence);
		this.#held.set(this.#keys.size > 0);
		if (at !== undefined) this.#latency.sent(sequence, at);
		// Each snapshot opens a group keyed by its timestamp, so no two may share one.
		this.#micros = Math.max(this.#micros + 1, Math.round(now().since(Instant.ZERO).asMicros()));
		session.producer.update(
			{ sequence, keys: [...this.#keys], pointer: this.#rounded() },
			Moq.Time.Timestamp.fromMicros(this.#micros),
		);
	}

	#stop(): void {
		const session = this.#session.peek();
		if (!session) return;
		this.#session.set(undefined);
		this.#keys.clear();
		this.#held.set(false);
		this.#pointer = [0, 0];
		this.#latency.reset();
		session.producer.finish();
		session.route.close();
	}

	#runIdle(effect: Moq.Signals.Effect): void {
		if (!effect.get(this.#session) || effect.get(this.#held)) return;
		// Every snapshot restarts the timer.
		effect.get(this.#sequence);
		effect.timer(() => this.#stop(), IDLE);
	}
}

// Six random base-36 characters: unique enough among one world's viewers.
function randomId(): string {
	const bytes = crypto.getRandomValues(new Uint8Array(6));
	return Array.from(bytes, (byte) => (byte % 36).toString(36)).join("");
}
