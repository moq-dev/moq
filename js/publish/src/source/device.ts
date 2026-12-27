import { Derived, type Dispose, Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import { availableDevices } from "./media-devices.ts";

/** Signals the device list reads. */
export type DeviceInput = {
	/**
	 * Whether to discover devices. Defaults to true. When false the device and permission listeners
	 * are removed and the outputs keep their last values.
	 */
	enabled: Getter<boolean>;
};

/** Constructor options for {@link Device}. */
export interface DeviceProps extends Inputs<DeviceInput> {
	/** Seed the preferred device; also live-editable via `device.preferred`. */
	preferred?: string | Signal<string | undefined>;
}

/** Signals the device list derives. */
export type DeviceOutput = {
	/**
	 * The enumerated devices, or undefined when their identities are unavailable.
	 * An empty inventory can be reported before capture permission is granted.
	 */
	available: Getter<MediaDeviceInfo[] | undefined>;
	/**
	 * The device the platform names as its default, or undefined when it names none.
	 * Informational only: it never pins a capture.
	 */
	default: Getter<string | undefined>;
	/** The device to pin the next capture to, or undefined to let the browser choose. */
	requested: Getter<string | undefined>;
	/** The device backing the live capture, as reported by the owner via capture(). */
	active: Getter<string | undefined>;
	/** Whether capture permission has been established. */
	permission: Getter<boolean>;
};

/**
 * Report the device backing a live capture, granting permission as a side effect, for the source
 * that owns `device`.
 *
 * Call it with the deviceId once `getUserMedia` succeeds, even if no track came back (the grant
 * still happened). Dispose the returned handle when the capture stops to clear `out.active`.
 */
export let captureDevice: (device: Device<"audio" | "video">, deviceId: string | undefined) => Dispose;

/**
 * Re-enumerate before opening the pinned `deviceId`, returning whether it is still the one to open.
 *
 * An unplugged device's track can end before `devicechange` updates the list, and opening a pin that
 * is gone fails for good. False means `effect` was cancelled or `out.requested` moved on, which
 * reruns whichever effect reads it.
 */
export let confirmDevice: (device: Device<"audio" | "video">, effect: Effect, deviceId: string) => Promise<boolean>;

/**
 * The available capture devices of one {@link kind}, and which of them to use.
 *
 * Owned by a source ({@link Camera}, {@link Microphone}), which reports the device backing its live
 * capture. Set {@link preferred} to choose one; leave it unset and the capture
 * omits the `deviceId` constraint, following the browser and OS.
 */
export class Device<Kind extends "audio" | "video"> {
	/** Whether this tracks audio inputs or video inputs. */
	readonly kind: Kind;

	/** The wired inputs, read-only. */
	readonly in: Readonlys<DeviceInput>;

	/** The deviceId to capture from, or undefined to let the browser and OS choose. Only the app writes this. */
	readonly preferred: Signal<string | undefined>;

	readonly #out = {
		available: new Signal<MediaDeviceInfo[] | undefined>(undefined),
		default: new Signal<string | undefined>(undefined),
		active: new Signal<string | undefined>(undefined),
		permission: new Signal<boolean>(false),
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<DeviceOutput>;

	#signals = new Effect();

	constructor(kind: Kind, props?: DeviceProps) {
		this.kind = kind;
		this.in = {
			enabled: getter(props?.enabled ?? true),
		};
		this.preferred = Signal.from(props?.preferred);
		this.out = {
			...this.#out,
			requested: new Requested([this.preferred, this.#out.available], (preferred, available) =>
				available?.some((device) => device.deviceId === preferred) ? preferred : undefined,
			),
		};

		this.#signals.run((effect) => {
			if (!effect.get(this.in.enabled)) return;
			// Nothing to discover on an insecure page; a capture reports why.
			const devices = availableDevices();
			if (!devices) return;
			effect.spawn(this.#run.bind(this, effect));
			effect.event(devices, "devicechange", () => this.#out.permission.mutate(() => {}));
		});

		// A grant after an explicit denial is new information. The capture source listens to this
		// permission signal while stopped and reopens without requiring a page reload.
		this.#signals.run((effect) => {
			if (!effect.get(this.in.enabled)) return;
			effect.spawn(async () => {
				const status = await navigator.permissions
					?.query({ name: (kind === "video" ? "camera" : "microphone") as PermissionName })
					.catch(() => undefined);
				if (!status || effect.abort.aborted) return;
				const update = () => this.#out.permission.set(status.state === "granted");
				update();
				effect.event(status, "change", update);
			});
		});
	}

	static {
		captureDevice = (device, deviceId) => device.#capture(deviceId);
		confirmDevice = (device, effect, deviceId) => device.#confirm(effect, deviceId);
	}

	async #confirm(effect: Effect, deviceId: string): Promise<boolean> {
		// Discovery that is switched off keeps its last values.
		if (this.in.enabled.peek()) await this.#enumerate(effect);
		return !effect.abort.aborted && this.out.requested.peek() === deviceId;
	}

	#capture(deviceId: string | undefined): Dispose {
		this.#out.permission.set(true);
		this.#out.active.set(deviceId);

		return () => {
			if (this.#out.active.peek() === deviceId) this.#out.active.set(undefined);
		};
	}

	async #run(effect: Effect) {
		// Force a reload of the devices list if we don't have permission.
		// We still try anyway.
		effect.get(this.out.permission);
		await this.#enumerate(effect);
	}

	async #enumerate(effect: Effect): Promise<void> {
		// Ignore permission errors for now.
		let devices = await effect.race([
			availableDevices()
				?.enumerateDevices()
				.catch(() => undefined),
		]);
		if (!devices || effect.abort.aborted) return;

		devices = devices.filter((d) => d.kind === `${this.kind}input`);

		// An empty deviceId means no permissions, or at the very least, no useful information.
		if (devices.some((d) => d.deviceId === "")) {
			console.warn(`no ${this.kind} permission`);
			this.#out.available.set(undefined);
			this.#out.default.set(undefined);
			return;
		}

		// Only exposed device IDs are evidence of permission.
		if (devices.length > 0) {
			this.#out.permission.set(true);
		} else {
			console.warn(`no ${this.kind} devices found`);
		}

		// Chrome seems to have a "default" deviceId that we also need to filter out, but can be used to help us find the default device.
		const alias = devices.find((d) => d.deviceId === "default");

		// Remove the default device from the list.
		devices = devices.filter((d) => d.deviceId !== "default");

		// Only the alias resolves a default. Guessing by label or position is unsound: Android
		// enumerates output routes ("Headset earpiece", "Speakerphone") as audioinput devices, so
		// the first entry is a speaker rather than a microphone.
		const defaultDevice = alias ? devices.find((d) => d.groupId === alias.groupId) : undefined;

		this.#out.available.set(devices);
		this.#out.default.set(defaultDevice?.deviceId);
	}

	/** Manually request permission for the device, ignoring the result. */
	// fallow-ignore-next-line unused-class-member
	requestPermission() {
		if (this.out.permission.peek()) return;

		availableDevices()
			?.getUserMedia({ [this.kind]: true })
			.then((stream) => {
				this.#out.permission.set(true);

				stream.getTracks().forEach((track) => {
					track.stop();
				});
			})
			.catch(() => undefined);
	}

	/** Stop discovering devices. */
	close() {
		this.#signals.close();
	}
}

// Read the preference synchronously, but never restart capture for an unrelated inventory change.
class Requested extends Derived<[Getter<string | undefined>, DeviceOutput["available"]], string | undefined> {
	override subscribe(fn: (id: string | undefined) => void): Dispose {
		let previous = this.peek();
		return super.subscribe((id) => {
			if (id === previous) return;
			previous = id;
			fn(id);
		});
	}
}
