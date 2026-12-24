/**
 * The non-UI truck steering session backend.
 *
 * A video pipeline pulled from `@moq/watch`, a `control` track this driver
 * publishes, and the truck's `status` track that every viewer reads, which
 * acknowledges each active driver. The UI layer reads
 * signals from this class to render video, the control panel, and telemetry.
 *
 * @module
 */
import { Duration } from "@moq/clock";
import * as Json from "@moq/json";
import * as Moq from "@moq/net";
import * as Watch from "@moq/watch";
import { normalize } from "./drivers.ts";
import { changed, REST, takeoverState } from "./input.ts";
import { driverId, driverPath, parseCamera } from "./paths.ts";
import type { DriveState, Gear, TruckStatus } from "./schemas.ts";
import { TruckStatusSchema } from "./schemas.ts";

/** Configuration for creating a Truck session. */
interface TruckConfig {
	/** Broadcast path as announced by the relay, e.g. "carla/truck1/front.hang". */
	broadcastId: Moq.Path.Valid;
	/** MoQ connection to the relay. */
	connection: Moq.Connection;
	/** Shared signal tracking which truck is currently being driven. */
	driving: Moq.Signals.Signal<string | undefined>;
	/** Shared signal tracking which truck is currently focused. */
	focused: Moq.Signals.Signal<string | undefined>;
	/** Only the hovered camera streams a fleet preview. */
	hovered?: Moq.Signals.Signal<string | undefined>;
}

/** A control command with captured timestamps, published via the command signal. */
interface Command {
	cmd: Record<string, unknown>;
	sequence: number;
	timestamps: { label: string; ts: number }[];
}

const CONTROL_HEARTBEAT = Duration.millis(250);
const MAX_PENDING_ACKS = 64;
// How long a legacy stop reset waits for the status to echo it. The
// truck finds the safety broadcast by announcement, then subscribes, then
// answers on `status`: a few round trips, well inside this on any real path.
const SAFETY_DEADLINE = Duration.millis(2_000);
const encoder = new TextEncoder();

/**
 * Publish a `control` broadcast at `path` in `origin`, closed with `effect`.
 *
 * Each command is a group of its own, so a late one never holds up the next.
 * A superseded command stays fresh for one heartbeat, which the truck's delay
 * budget matches: a burst, such as a reset right before a drive, arrives whole.
 */
function publishControl(
	effect: Moq.Signals.Effect,
	origin: Moq.Origin.Table,
	path: Moq.Path.Valid,
): Moq.Track.Producer {
	const route = origin.route(path, { hidden: true });
	effect.cleanup(() => route.close());
	const track = route.broadcast.createTrack("control", { maxAge: CONTROL_HEARTBEAT });
	if (!track) throw new Error("the track already exists");
	// Announced once the track exists, under a fresh identity: the truck binds each driver to this run.
	route.announce();
	return track;
}

/** Send one command as a group of its own. */
function write(track: Moq.Track.Producer, command: Command) {
	if (track.closed.peek() !== undefined) return;
	const message = { ...command.cmd, sequence: command.sequence, timestamps: command.timestamps };
	// The track is scale-less, so the frame names the key its group starts at: the next one.
	const group = track.appendGroup({
		payload: encoder.encode(JSON.stringify(message)),
		timestamp: Moq.Time.Timestamp.unscaled((track.largest()?.group ?? -1n) + 1n),
	});
	group.finishAt(group.start + 1n);
}

/**
 * A single truck streaming + steering session (the non-UI backend).
 */
export class Truck {
	/** Stable per-camera id, e.g. "truck1/front". */
	readonly id: string;
	/** The truck this camera belongs to, shared by all of its cameras' control. */
	readonly name: string;
	readonly broadcastId: Moq.Path.Valid;
	readonly #signals = new Moq.Signals.Effect();
	readonly #driving: Moq.Signals.Signal<string | undefined>;

	// Reactive state exposed to the UI.
	readonly active = new Moq.Signals.Signal(false);
	readonly status = new Moq.Signals.Signal<ReturnType<typeof normalize> | undefined>(undefined);
	readonly statusState = new Moq.Signals.Signal<"pending" | "available" | "unavailable">("pending");
	/** The id this player drives under, which `status` names while it holds the lease. */
	readonly driverId = new Moq.Signals.Signal<string | undefined>(undefined);
	readonly estopped = new Moq.Signals.Derived([this.status], (status) => status?.estopped === true);
	readonly respawning = new Moq.Signals.Signal(false);
	readonly roundTripMs = new Moq.Signals.Signal<number | undefined>(undefined);

	// The driver's locally-requested drive state (what we are sending).
	readonly drive = new Moq.Signals.Signal<DriveState>({ ...REST });

	// Watch API objects, exposed so the UI can attach a canvas.
	readonly broadcast: Watch.Broadcast;
	readonly sync: Watch.Sync;
	readonly videoSource: Watch.Video.Source;
	readonly videoDecoder: Watch.Video.Decoder;
	readonly videoRenderer: Watch.Video.Renderer;

	// Internal control publishing state.
	/** The control track while this player drives, which each command is written to at once. */
	#control?: Moq.Track.Producer;
	#safetyCommand = new Moq.Signals.Signal<Command | undefined>(undefined);
	#sequence = 0;
	#sentAt = new Map<number, number>();
	#sawStatusSource = false;
	/** A quick direction change can race an older worker's previous gear echo. */
	#shiftSequence?: number;
	/** Whether `status` has named this lease's driver as the holder. */
	#held = false;

	// The canvas is created by the UI layer after construction, so the renderer
	// takes it as a signal input rather than a property set afterwards.
	readonly #canvas = new Moq.Signals.Signal<HTMLCanvasElement | undefined>(undefined);

	constructor(config: TruckConfig) {
		const { broadcastId, connection, driving, focused, hovered } = config;
		const camera = parseCamera(broadcastId);
		if (!camera) throw new Error(`not a camera broadcast: ${broadcastId}`);
		this.broadcastId = broadcastId;
		this.id = camera.id;
		this.name = camera.truck;
		this.#driving = driving;

		// Active when this truck is the one being driven.
		this.#signals.run(this.#runActive.bind(this));
		this.#signals.run(this.#runControlLease.bind(this));
		this.#signals.run(this.#runLease.bind(this));
		this.#signals.interval(() => this.#heartbeat(), CONTROL_HEARTBEAT);

		// Video pipeline.
		this.broadcast = new Watch.Broadcast({
			origin: connection.origin,
			name: broadcastId,
			enabled: true,
		});
		this.#signals.cleanup(() => this.broadcast.close());

		// The source produces the jitter estimate Sync reads, so it is built first
		// to avoid a construction cycle.
		const videoTarget = new Moq.Signals.Computed<Watch.Video.Target>((effect) => ({
			name: effect.get(focused) === this.id ? "hd" : "sd",
		}));
		this.#signals.cleanup(() => videoTarget.close());
		this.videoSource = new Watch.Video.Source({
			broadcast: this.broadcast,
			target: videoTarget,
		});
		this.#signals.cleanup(() => this.videoSource.close());

		// Drive-by-wire wants the equivalent of `<moq-watch delay="instant">`: a
		// zero jitter buffer plus an unpaced decoder, so each frame paints the moment
		// it decodes instead of waiting on the playback clock. There is no audio to
		// keep in step.
		this.sync = new Watch.Sync({ delay: "instant" });
		this.#signals.cleanup(() => this.sync.close());

		// Keep status subscribed while idle; only an inspected camera owns video demand.
		const videoEnabled = new Moq.Signals.Signal(false);
		this.#signals.run((effect) => {
			const panel = effect.get(focused);
			videoEnabled.set(panel === this.id || (!panel && hovered !== undefined && effect.get(hovered) === this.id));
		});
		this.videoDecoder = new Watch.Video.Decoder({
			source: this.videoSource,
			sync: this.sync,
			enabled: videoEnabled,
		});
		this.#signals.cleanup(() => this.videoDecoder.close());

		this.videoRenderer = new Watch.Video.Renderer({ decoder: this.videoDecoder, canvas: this.#canvas });
		this.#signals.cleanup(() => this.videoRenderer.close());

		// Subscribe to the truck's status (telemetry) track.
		this.#signals.run(this.#runStatus.bind(this));

		// Publish control while driving this truck, or to clear a legacy stop.
		this.#signals.run(this.#runControl.bind(this, connection));
		this.#signals.run(this.#runSafetyControl.bind(this, connection));
	}

	/** Attach the canvas the UI created so the renderer can draw into it. */
	setCanvas(canvas: HTMLCanvasElement | undefined) {
		this.#canvas.set(canvas);
	}

	/** Take over with measured steering and gear, and both pedals released. */
	beginTakeover(): boolean {
		const status = this.status.peek();
		if (!status || status.estopped || (!status.shared && status.driver)) return false;
		this.drive.set(takeoverState(status.measured));
		this.#sentDrive = undefined;
		return true;
	}

	/** Merge a partial drive update and publish it. */
	setDrive(patch: Partial<DriveState>) {
		if (this.estopped.peek() || this.respawning.peek()) return;
		const next = { ...this.drive.peek(), ...patch };
		const status = this.status.peek();
		// Older workers keep the previous gear on any shift with throttle.
		// Repeat a valid shift until its echo, including on a quick W/S/W reversal.
		if (
			next.throttle > 0 &&
			status &&
			!status.shared &&
			(status.accepted.gear !== next.gear || this.#shiftSequence !== undefined)
		) {
			next.throttle = 0;
			next.brake = 1;
		}
		// The local state ALWAYS advances. Only the wire is throttled: a caller
		// integrating at frame rate hands us deltas far below the epsilon, and
		// dropping those on the floor would leave steering motionless.
		this.drive.set(next);
		if (this.#sentDrive && this.#sentDrive.gear === next.gear && !changed(this.#sentDrive, next)) return;
		this.#sendDrive(next);
	}

	/** Publish a drive command and remember it as the epsilon's baseline. */
	#sendDrive(state: DriveState) {
		// Copy: the heartbeat hands us the signal's live object, and an in-place
		// mutation of it would leave the epsilon comparing a value to itself.
		const previous = this.#sentDrive;
		this.#sentDrive = { ...state };
		this.#send({ type: "drive", ...state });
		const status = this.status.peek();
		if (state.brake > 0 && state.gear !== previous?.gear && status && !status.shared) {
			this.#shiftSequence = this.#sequence;
		}
	}

	/** Clear a confirmed legacy stop without claiming control. Wait for status before driving. */
	resetEstop() {
		if (!this.estopped.peek()) return;
		this.#safetyCommand.set(this.#makeCommand({ type: "reset_estop" }));
	}

	/** Return the truck to a spawn point while this player holds its lease. */
	respawn(): boolean {
		const status = this.status.peek();
		const id = this.driverId.peek();
		if (
			!this.active.peek() ||
			this.respawning.peek() ||
			!status ||
			status.estopped ||
			!id ||
			!Object.hasOwn(status.drivers, id)
		) {
			return false;
		}
		// Pause drive traffic until status confirms the server cleared the lease.
		// Otherwise the heartbeat could reclaim and brake the fresh spawn.
		this.respawning.set(true);
		this.drive.set({ ...REST });
		this.#sentDrive = undefined;
		this.#send({ type: "respawn" });
		return true;
	}

	/** The drive state last put on the wire, so the publish epsilon measures against it. */
	#sentDrive: DriveState | undefined;

	#send(cmd: Record<string, unknown>) {
		const command = this.#makeCommand(cmd);
		this.#sentAt.set(command.sequence, performance.now());
		while (this.#sentAt.size > MAX_PENDING_ACKS) {
			const oldest = this.#sentAt.keys().next().value;
			if (oldest == null) break;
			this.#sentAt.delete(oldest);
		}
		// Written now rather than through a signal, which would coalesce a burst
		// such as a reset right before a drive into its last command.
		if (this.#control) write(this.#control, command);
	}

	#makeCommand(cmd: Record<string, unknown>): Command {
		this.#sequence = (this.#sequence % Number.MAX_SAFE_INTEGER) + 1;
		return { cmd, sequence: this.#sequence, timestamps: this.#timestamps() };
	}

	#heartbeat() {
		if (!this.active.peek() || this.respawning.peek()) return;
		// Also send any small changes held back by the publish epsilon.
		if (!this.estopped.peek()) this.#sendDrive(this.drive.peek());
	}

	/** Collect media timestamps at each pipeline stage for latency measurement. */
	#timestamps(): { label: string; ts: number }[] {
		const entries: { label: string; ts: number }[] = [];
		const received = this.sync.out.timestamp.peek();
		if (received != null) entries.push({ label: "received", ts: received.asMillis() });
		const decoded = this.videoDecoder.out.timestamp.peek();
		if (decoded != null) entries.push({ label: "decoded", ts: decoded.asMillis() });
		const rendered = this.videoRenderer.out.timestamp.peek();
		if (rendered != null) entries.push({ label: "rendered", ts: rendered.asMillis() });
		return entries;
	}

	close() {
		this.#signals.close();
	}

	// --- Effect callbacks ---

	#runActive(effect: Moq.Signals.Effect) {
		this.active.set(effect.get(this.#driving) === this.id);
	}

	#runControlLease(effect: Moq.Signals.Effect) {
		if (!effect.get(this.active)) {
			this.respawning.set(false);
			this.drive.set({ ...REST });
		}
	}

	/**
	 * Let go once the truck stops naming this player as its driver.
	 *
	 * Before `status` first names it, the claim is still on its way. After, the
	 * lease ended on the truck's side: a respawn this player asked for, the
	 * watchdog, or a stuck truck's respawn revoking it. Holding on would
	 * heartbeat a claim on whatever the truck does next.
	 */
	#runLease(effect: Moq.Signals.Effect) {
		const id = effect.get(this.driverId);
		const status = effect.get(this.status);
		if (!id) return;
		if (!status) {
			if (effect.get(this.statusState) === "unavailable") this.#release();
			return;
		}
		if (status.estopped) {
			this.#release();
			return;
		}
		if (Object.hasOwn(status.drivers, id)) {
			this.#held = true;
			return;
		}
		// A respawn only the holder may ask for, so its own request counts as held.
		if (!this.#held && !effect.get(this.respawning)) return;
		this.respawning.set(false);
		this.#release();
	}

	#runStatus(effect: Moq.Signals.Effect) {
		const active = effect.get(this.broadcast.out.active);
		this.status.set(undefined);
		if (!active) {
			this.statusState.set(this.#sawStatusSource ? "unavailable" : "pending");
			return;
		}
		this.#sawStatusSource = true;
		this.statusState.set("pending");

		const consumer = new Json.Snapshot.Consumer({
			track: active.track("status"),
			schema: TruckStatusSchema,
			priority: 10,
		});
		effect.cleanup(() => consumer.close());

		effect.spawn(async () => {
			for (;;) {
				let status: TruckStatus | undefined;
				try {
					status = (await consumer.latest())?.value;
					if (effect.abort.aborted) break;
				} catch (err) {
					if (effect.abort.aborted) break;
					// Refuse a malformed track rather than guess: control stays
					// unavailable until the broadcast is announced afresh.
					console.warn("Invalid status JSON:", err);
					this.status.set(undefined);
					this.statusState.set("unavailable");
					break;
				}
				if (!status) {
					this.status.set(undefined);
					this.statusState.set("unavailable");
					break;
				}
				if (!status.estopped) this.#safetyCommand.set(undefined);
				const snapshot = normalize(status);
				const id = this.driverId.peek();
				if (id && Object.hasOwn(snapshot.drivers, id)) this.#acknowledge(snapshot.drivers[id].sequence);
				this.status.set(snapshot);
				this.statusState.set("available");
			}
		});
	}

	#runControl(connection: Moq.Connection, effect: Moq.Signals.Effect) {
		const origin = effect.get(connection.origin);
		if (!origin || !effect.get(this.active)) return;

		// A fresh id and broadcast per run prevent stale acknowledgements.
		const id = driverId();
		this.#held = false;
		this.driverId.set(id);
		effect.cleanup(() => {
			this.driverId.set(undefined);
			this.roundTripMs.set(undefined);
			this.#sentAt.clear();
			this.#shiftSequence = undefined;
		});

		const control = publishControl(effect, origin, driverPath(this.name, id));
		this.#control = control;
		effect.cleanup(() => {
			this.#control = undefined;
		});
		// A closed publication drops every command, so letting go beats staying active on it.
		// Nested, so the closure releases the lease instead of rerunning this effect with a fresh id.
		effect.run((inner) => {
			if (inner.get(control.closed) !== undefined) this.#release();
		});
		// The claim, which the activation's own heartbeat sent before the track existed.
		this.#heartbeat();
	}

	#runSafetyControl(connection: Moq.Connection, effect: Moq.Signals.Effect) {
		const command = effect.get(this.#safetyCommand);
		if (!command) return;
		// A publish never fails where the player can see it, so the truck's silence is the failure.
		effect.timer(() => this.#undelivered(command), SAFETY_DEADLINE);
		const origin = effect.get(connection.origin);
		if (!origin) return;

		const track = publishControl(effect, origin, driverPath(this.name, `safety-${driverId()}`));
		write(track, command);
	}

	#undelivered(command: Command) {
		if (this.#safetyCommand.peek() !== command) return;
		console.warn(`${String(command.cmd.type)} for ${this.name} was not delivered`);
		this.#safetyCommand.set(undefined);
	}

	/** Give up driving this truck, if this player still is. */
	#release() {
		if (this.#driving.peek() === this.id) this.#driving.set(undefined);
	}

	#acknowledge(sequence?: number) {
		// Without sequence echoes, only the accepted gear can confirm the shift.
		if (sequence === undefined || (this.#shiftSequence !== undefined && sequence >= this.#shiftSequence))
			this.#shiftSequence = undefined;
		if (sequence === undefined) return;
		const sentAt = this.#sentAt.get(sequence);
		if (sentAt == null) return;
		this.roundTripMs.set(performance.now() - sentAt);
		for (const pending of this.#sentAt.keys()) {
			if (pending <= sequence) this.#sentAt.delete(pending);
		}
	}
}

/** Gear order for the shift paddles, from reverse up through forward. */
const GEARS: readonly Gear[] = ["reverse", "neutral", "forward"];

/** Step one gear with a wheel paddle without wrapping. */
export function shiftGear(gear: Gear, direction: 1 | -1): Gear {
	const index = GEARS.indexOf(gear);
	if (index < 0) return gear;
	return GEARS[Math.max(0, Math.min(GEARS.length - 1, index + direction))] ?? gear;
}
