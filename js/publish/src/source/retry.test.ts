import { expect, onTestFinished, spyOn, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Signal } from "@moq/signals";
import { Camera } from "./camera.ts";
import { Microphone } from "./microphone.ts";
import { Retry } from "./retry.ts";
import { Screen } from "./screen.ts";
import type { Media } from "./types.ts";

// A MediaStreamTrack ends on its own when the device disappears or the OS revokes it. Only the bits
// the sources touch, plus end() to fire it.
class FakeTrack extends EventTarget {
	readyState: MediaStreamTrackState = "live";
	stopped = false;

	getSettings(): MediaTrackSettings {
		return { deviceId: "default" };
	}

	stop(): void {
		this.stopped = true;
		this.readyState = "ended";
	}

	/** Die the way an unplugged device does. */
	end(): void {
		this.readyState = "ended";
		this.dispatchEvent(new Event("ended"));
	}
}

class FakeMediaDevices extends EventTarget {
	tracks: FakeTrack[] = [];
	errors: Error[] = [];

	// getUserMedia rejects, the way it does once the last device is gone.
	missing = false;
	denied = false;

	// Hand back an already-dead track, the way a device that vanished mid-call would.
	bornDead = false;

	// What enumerateDevices reports; replacing it and firing devicechange simulates a replug.
	devices: MediaDeviceInfo[] = [device("cam")];

	async enumerateDevices(): Promise<MediaDeviceInfo[]> {
		return this.devices;
	}

	// Devices that are physically gone, and the error opening one gives.
	unplugged = new Set<string>();
	absent = "OverconstrainedError";

	// Every capture attempt, including the ones that never produce a track. `tracks` can't stand in:
	// a missing device rejects without pushing one.
	attempts = 0;

	// The deviceId each attempt pinned, or undefined when it left the choice to the browser.
	pins: (string | undefined)[] = [];

	async getUserMedia({ audio, video }: MediaStreamConstraints): Promise<MediaStream> {
		this.attempts += 1;
		const pin = ((video ?? audio) as { deviceId?: { exact: string } }).deviceId?.exact;
		this.pins.push(pin);
		// The hardware answers for itself, however stale the enumerated list is.
		if (pin !== undefined && this.unplugged.has(pin)) throw new DOMException("no such device", this.absent);
		const error = this.errors.shift();
		if (error) throw error;
		if (this.denied) throw new DOMException("Permission denied", "NotAllowedError");
		if (this.missing) throw new Error("NotFoundError");

		const track = new FakeTrack();
		if (this.bornDead) track.readyState = "ended";
		this.tracks.push(track);

		return {
			getTracks: () => [track],
			getAudioTracks: () => [track],
			getVideoTracks: () => [track],
		} as unknown as MediaStream;
	}

	/** The track handed to the most recent capture. */
	latest(): FakeTrack {
		const track = this.tracks.at(-1);
		if (!track) throw new Error("no track captured");
		return track;
	}

	/** Swap the device list and announce it, the way a replug does. */
	replug(devices: MediaDeviceInfo[]): void {
		this.devices = devices;
		this.dispatchEvent(new Event("devicechange"));
	}
}

// Screen capture hands back independent video and audio tracks, which can end separately.
class FakeScreenDevices extends EventTarget {
	readonly video = new FakeTrack();
	readonly audio = new FakeTrack();
	displays = 0;

	constructor(bornDead = false) {
		super();
		if (bornDead) this.video.readyState = "ended";
	}

	async getDisplayMedia(): Promise<MediaStream> {
		this.displays += 1;
		return {
			getTracks: () => [this.video, this.audio],
			getVideoTracks: () => [this.video],
			getAudioTracks: () => [this.audio],
		} as unknown as MediaStream;
	}
}

function device(deviceId: string, kind: MediaDeviceKind = "videoinput"): MediaDeviceInfo {
	return { deviceId, label: deviceId, groupId: deviceId, kind, toJSON: () => ({}) };
}

function install<T extends EventTarget>(media: T): T & Disposable {
	const originalMediaDevices = Object.getOwnPropertyDescriptor(navigator, "mediaDevices");
	Object.defineProperty(navigator, "mediaDevices", { configurable: true, value: media });

	// Screen capture probes self.CaptureController.
	const originalSelf = Object.getOwnPropertyDescriptor(globalThis, "self");
	Object.defineProperty(globalThis, "self", { configurable: true, value: globalThis });

	return Object.assign(media, {
		[Symbol.dispose]() {
			if (originalMediaDevices) Object.defineProperty(navigator, "mediaDevices", originalMediaDevices);
			else Reflect.deleteProperty(navigator, "mediaDevices");

			if (originalSelf) Object.defineProperty(globalThis, "self", originalSelf);
			else Reflect.deleteProperty(globalThis, "self");
		},
	});
}

function installOrientation(type: OrientationType): { orientation: ScreenOrientation } & Disposable {
	const original = Object.getOwnPropertyDescriptor(globalThis, "screen");
	const orientation = new EventTarget() as ScreenOrientation;
	Object.defineProperty(orientation, "type", { configurable: true, value: type });
	Object.defineProperty(globalThis, "screen", { configurable: true, value: { orientation } });

	return {
		orientation,
		[Symbol.dispose]() {
			if (original) Object.defineProperty(globalThis, "screen", original);
			else Reflect.deleteProperty(globalThis, "screen");
		},
	};
}

const flush = () => new Promise<void>((resolve) => queueMicrotask(resolve));
async function settle(times = 20): Promise<void> {
	for (let i = 0; i < times; i++) await flush();
}

/** Wait out the longest backoff, so any reopen already scheduled has happened. */
async function backoff(clock: Manual): Promise<void> {
	// Let pending reruns arm their backoff before moving past it.
	await clock.advance(Duration.ZERO);
	await clock.advance(Duration.millis(Retry.DELAY.max));
}

/**
 * Wait out backoffs until the capture stops reopening, meaning the budget is spent.
 *
 * Watches for quiet rather than an exact attempt count: a device-list change can refund the budget
 * mid-cascade and buy another round. Each step outlasts the largest backoff, so a quiet step means
 * stopped rather than mid-wait.
 */
async function waitSpent(media: FakeMediaDevices, clock: Manual): Promise<void> {
	let seen = -1;
	while (seen !== media.attempts) {
		seen = media.attempts;
		await backoff(clock);
	}
}

/** The track a source published, or undefined. */
function published(media: Media | undefined): unknown {
	const source = media?.audio ?? media?.video;
	if (!source) return undefined;
	return "track" in source ? source.track : source;
}

// Why a source ended: its error, or the reason when it carries none. Undefined until it ends.
function ending(source: Camera | Microphone): Error | "stopped" | "dismissed" | undefined {
	const state = source.out.state.peek();
	if (state.kind !== "ended") return undefined;
	return state.reason === "error" ? state.error : state.reason;
}

function fakeTime(): Manual & Disposable {
	const clock = new Manual();
	const installed = clock.install();
	return Object.assign(clock, { [Symbol.dispose]: () => installed.close() });
}

for (const [kind, create] of [
	["camera", (enabled: Signal<boolean>) => new Camera({ enabled })],
	["microphone", (enabled: Signal<boolean>) => new Microphone({ enabled })],
] as const) {
	const input = kind === "camera" ? "videoinput" : "audioinput";

	for (const absent of ["OverconstrainedError", "NotFoundError"]) {
		test(`${kind} falls back when its pinned device is unplugged before devicechange (${absent})`, async () => {
			using time = fakeTime();
			using media = install(new FakeMediaDevices());
			media.absent = absent;
			media.devices = [device("usb", input), device("builtin", input)];
			const enabled = new Signal(false);
			const source = create(enabled);
			try {
				source.device.preferred.set("usb");
				await settle();
				enabled.set(true);
				await settle();
				expect(media.pins).toEqual(["usb"]);
				expect(published(source.out.source.peek())).toBe(media.latest());

				// The browser knows the device is gone, but devicechange never fires.
				media.unplugged.add("usb");
				media.devices = [device("builtin", input)];
				media.latest().end();
				await settle();
				expect(source.out.state.peek().kind).toBe("prompting");
				await backoff(time);

				expect(media.pins).toEqual(["usb", undefined]);
				expect(published(source.out.source.peek())).toBe(media.latest());
				// The choice survives, so the device is pinned again once it returns.
				expect(source.device.preferred.peek()).toBe("usb");
			} finally {
				source.close();
			}
		});

		test(`${kind} reports ${absent} from its first open as terminal`, async () => {
			using time = fakeTime();
			using media = install(new FakeMediaDevices());
			media.absent = absent;
			media.devices = [device("usb", input), device("builtin", input)];
			// Listed but impossible to open.
			media.unplugged.add("usb");
			const enabled = new Signal(false);
			const source = create(enabled);
			try {
				source.device.preferred.set("usb");
				await settle();
				enabled.set(true);
				await settle();
				expect((ending(source) as Error | undefined)?.name).toBe(absent);
				await time.advance(Duration.millis(Retry.SETTLED));
				await settle();
				expect(media.pins).toEqual(["usb"]);
			} finally {
				source.close();
			}
		});
	}

	test(`${kind} reopens the same pinned device when it is still listed, within its budget`, async () => {
		using time = fakeTime();
		using media = install(new FakeMediaDevices());
		// Browsers hand out a new list each time, which must not read as a device change.
		spyOn(media, "enumerateDevices").mockImplementation(async () => [device("usb", input)]);
		const enabled = new Signal(false);
		const source = create(enabled);
		try {
			source.device.preferred.set("usb");
			await settle();
			enabled.set(true);
			await settle();
			for (let i = 0; i < Retry.LIMIT; i++) {
				media.latest().end();
				await backoff(time);
			}
			media.latest().end();
			await waitSpent(media, time);
			expect(media.pins).toEqual(Array(Retry.LIMIT + 1).fill("usb"));
			expect((ending(source) as Error | undefined)?.name).toBe("AbortError");
		} finally {
			source.close();
		}
	});

	for (const name of ["NotAllowedError", "NotReadableError"]) {
		test(`${kind} retry() immediately reopens after ${name}`, async () => {
			using _time = fakeTime();
			using media = install(new FakeMediaDevices());
			const enabled = new Signal(false);
			const source = create(enabled);
			try {
				await settle();
				media.errors = [new DOMException("unavailable", name)];
				enabled.set(true);
				await settle();
				expect(media.attempts).toBe(1);
				expect(source.out.state.peek().kind).toBe(name === "NotAllowedError" ? "ended" : "prompting");
				source.retry();
				await settle();
				expect(media.attempts).toBe(2);
				expect(published(source.out.source.peek())).toBe(media.latest());
			} finally {
				source.close();
			}
		});
	}

	for (const name of ["NotReadableError", "AbortError"]) {
		test(`${kind} retries ${name} without reporting a terminal error`, async () => {
			using time = fakeTime();
			using media = install(new FakeMediaDevices());
			const enabled = new Signal(false);
			const source = create(enabled);
			try {
				// Settle discovery before starting so it cannot refund this attempt's budget.
				await settle();
				media.errors = [new DOMException("temporarily unavailable", name)];
				enabled.set(true);
				await settle();
				expect(media.attempts).toBe(1);
				expect(ending(source)).toBeUndefined();
				expect(source.out.source.peek()).toBeUndefined();

				// A redundant notification halfway through backoff must not restart the timer.
				await time.advance(Duration.millis(Retry.DELAY.initial / 2));
				if (!source.out.source.peek()) enabled.set(true, true);
				await settle();
				await time.advance(Duration.millis(Retry.DELAY.initial / 2));
				await settle();
				expect(media.attempts).toBe(2);
				source.retry();
				await settle();
				expect(media.attempts).toBe(2);
				expect(published(source.out.source.peek())).toBe(media.latest());
				expect(ending(source)).toBeUndefined();
			} finally {
				source.close();
			}
		});

		test(`${kind} retains ${name} after exhausting the retry budget`, async () => {
			using time = fakeTime();
			using media = install(new FakeMediaDevices());
			const enabled = new Signal(false);
			const source = create(enabled);
			try {
				await settle();
				const errors = Array.from(
					{ length: Retry.LIMIT + 1 },
					(_, i) => new DOMException(`failure ${i}`, name),
				);
				media.errors = [...errors];
				enabled.set(true);
				await settle();
				for (let i = 0; i < Retry.LIMIT; i++) {
					expect(media.attempts).toBe(i + 1);
					expect(ending(source)).toBeUndefined();
					await time.fire();
					await settle();
				}
				expect(media.attempts).toBe(Retry.LIMIT + 1);
				expect(source.out.source.peek()).toBeUndefined();
				expect(ending(source)).toBe(errors.at(-1));
				await time.advance(Duration.millis(Retry.SETTLED));
				await settle();
				expect(media.attempts).toBe(Retry.LIMIT + 1);
				expect(ending(source)).toBe(errors.at(-1));

				enabled.set(false);
				await settle();
				expect(source.out.state.peek()).toEqual({ kind: "off" });
				enabled.set(true);
				await settle();
				expect(media.attempts).toBe(Retry.LIMIT + 2);
				expect(published(source.out.source.peek())).toBe(media.latest());
			} finally {
				source.close();
			}
		});
	}

	for (const error of [
		new DOMException("denied", "NotAllowedError"),
		new TypeError("bad constraints"),
		new Error("unknown"),
	]) {
		test(`${kind} does not retry ${error.name}`, async () => {
			using time = fakeTime();
			using media = install(new FakeMediaDevices());
			const enabled = new Signal(false);
			const source = create(enabled);
			try {
				await settle();
				media.errors = [error];
				enabled.set(true);
				await settle();
				const expected = error.name === "NotAllowedError" ? "dismissed" : error;
				expect(ending(source)).toBe(expected);
				await time.advance(Duration.millis(Retry.SETTLED));
				await settle();
				expect(media.attempts).toBe(1);
				expect(source.out.source.peek()).toBeUndefined();
				expect(ending(source)).toBe(expected);
			} finally {
				source.close();
			}
		});
	}

	for (const close of [false, true]) {
		test(`${kind} cancels a pending retry when ${close ? "closed" : "disabled"}`, async () => {
			using time = fakeTime();
			using media = install(new FakeMediaDevices());
			const enabled = new Signal(false);
			const source = create(enabled);
			try {
				await settle();
				media.errors = [new DOMException("busy", "NotReadableError")];
				enabled.set(true);
				await settle();
				expect(media.attempts).toBe(1);
				expect(ending(source)).toBeUndefined();
				if (close) source.close();
				else enabled.set(false);
				source.retry();
				await settle();
				await time.advance(Duration.millis(Retry.SETTLED));
				await settle();
				expect(media.attempts).toBe(1);
				expect(source.out.source.peek()).toBeUndefined();
				expect(ending(source)).toBeUndefined();
			} finally {
				source.close();
			}
		});
	}

	for (const reject of [false, true]) {
		test(`${kind} ignores a ${reject ? "rejection" : "stream"} arriving after cancellation`, async () => {
			using time = fakeTime();
			using media = install(new FakeMediaDevices());
			const pending = Promise.withResolvers<MediaStream>();
			const open = spyOn(media, "getUserMedia").mockImplementationOnce(() => pending.promise);
			const enabled = new Signal(false);
			const source = create(enabled);
			try {
				await settle();
				enabled.set(true);
				await settle();
				expect(open).toHaveBeenCalledTimes(1);
				enabled.set(false);
				await settle();
				const track = new FakeTrack();
				if (reject) pending.reject(new DOMException("aborted", "AbortError"));
				else pending.resolve({ getTracks: () => [track] } as unknown as MediaStream);
				await settle();
				if (!reject) expect(track.stopped).toBe(true);
				await time.advance(Duration.millis(Retry.SETTLED));
				await settle();
				expect(open).toHaveBeenCalledTimes(1);
				expect(ending(source)).toBeUndefined();
				expect(source.out.source.peek()).toBeUndefined();
			} finally {
				source.close();
				open.mockRestore();
			}
		});
	}

	test(`${kind} retries a refusal after toggling enabled`, async () => {
		using _time = fakeTime();
		using media = install(new FakeMediaDevices());
		media.denied = true;
		const enabled = new Signal(true);
		const source = create(enabled);
		try {
			await settle();
			expect(ending(source)).toBe("dismissed");
			media.denied = false;
			enabled.set(false);
			await settle();
			enabled.set(true);
			await settle();
			expect(enabled.peek()).toBe(true);
			expect(ending(source)).toBeUndefined();
			expect(source.out.source.peek()).toBeDefined();
			expect(media.attempts).toBe(2);
		} finally {
			source.close();
		}
	});

	test(`${kind} reports a refusal and stops retrying until capture is reset`, async () => {
		using time = fakeTime();
		using media = install(new FakeMediaDevices());
		media.denied = true;
		const enabled = new Signal(true);
		const source = create(enabled);
		await settle();

		expect(ending(source)).toBe("dismissed");
		// The user's choice, not a failure.
		expect(source.out.error.peek()).toBeUndefined();
		expect(source.out.source.peek()).toBeUndefined();
		await backoff(time);
		expect(media.attempts).toBe(1);

		media.denied = false;
		enabled.set(false);
		await settle();
		expect(ending(source)).toBeUndefined();
		enabled.set(true);
		await settle();
		expect(source.out.source.peek()).toBeDefined();
		expect(media.attempts).toBe(2);
		source.close();
	});

	test(`${kind} reports an ended track that exhausts the retry budget`, async () => {
		using time = fakeTime();
		using media = install(new FakeMediaDevices());
		const enabled = new Signal(false);
		const source = create(enabled);
		try {
			// Settle discovery before starting so it cannot refund this attempt's budget.
			await settle();
			enabled.set(true);
			await settle();
			expect(published(source.out.source.peek())).toBe(media.latest());
			expect(ending(source)).toBeUndefined();

			for (let i = 0; i < Retry.LIMIT; i++) {
				media.latest().end();
				await settle();
				expect(ending(source)).toBeUndefined();
				await time.fire();
				await settle();
				expect(media.attempts).toBe(i + 2);
				expect(published(source.out.source.peek())).toBe(media.latest());
				expect(ending(source)).toBeUndefined();
			}

			media.latest().end();
			await settle();
			expect(media.attempts).toBe(Retry.LIMIT + 1);
			expect(source.out.source.peek()).toBeUndefined();
			const error = ending(source) as Error | undefined;
			expect(error?.name).toBe("AbortError");
			expect(error?.message).toBe("The media track ended");

			await time.advance(Duration.millis(Retry.SETTLED));
			await settle();
			expect(media.attempts).toBe(Retry.LIMIT + 1);
			expect(ending(source)).toBe(error);
			expect(source.out.error.peek()).toBe(error);

			enabled.set(false);
			await settle();
			expect(ending(source)).toBeUndefined();
			expect(source.out.error.peek()).toBeUndefined();
			enabled.set(true);
			await settle();
			expect(media.attempts).toBe(Retry.LIMIT + 2);
			expect(published(source.out.source.peek())).toBe(media.latest());
			expect(ending(source)).toBeUndefined();
		} finally {
			source.close();
		}
	});
}

test("a microphone re-opens when its track dies", async () => {
	using time = fakeTime();
	using media = install(new FakeMediaDevices());

	const mic = new Microphone({ enabled: true });
	await settle();
	expect(media.tracks).toHaveLength(1);

	media.latest().end();
	await backoff(time);
	expect(media.tracks).toHaveLength(2);

	// A second capture happened, and the live replacement is what got published.
	expect(published(mic.out.source.peek())).toBe(media.latest());

	mic.close();
});

test("a camera re-opens when its track dies", async () => {
	using time = fakeTime();
	using media = install(new FakeMediaDevices());

	const camera = new Camera({ enabled: true });
	await settle();
	expect(media.tracks).toHaveLength(1);

	media.latest().end();
	await backoff(time);
	expect(media.tracks).toHaveLength(2);

	expect(published(camera.out.source.peek())).toBe(media.latest());

	camera.close();
});

test("a camera reports the turn a portrait screen needs", async () => {
	onTestFinished(new Manual().install().close);
	using _media = install(new FakeMediaDevices());
	using display = installOrientation("portrait-primary");
	const turn = (type: OrientationType) => {
		Object.defineProperty(display.orientation, "type", { configurable: true, value: type });
		display.orientation.dispatchEvent(new Event("change"));
	};

	const enabled = new Signal(true);
	const camera = new Camera({ enabled });
	await settle();
	expect(camera.out.orientation.peek()).toBe(90);

	turn("portrait-secondary");
	await settle();
	expect(camera.out.orientation.peek()).toBe(270);

	turn("landscape-primary");
	await settle();
	expect(camera.out.orientation.peek()).toBe(0);

	turn("portrait-primary");
	await settle();
	expect(camera.out.orientation.peek()).toBe(90);

	enabled.set(false);
	await settle();
	expect(camera.out.orientation.peek()).toBe(0);

	camera.close();
});

test("running out of retries clears the source instead of publishing a corpse", async () => {
	using time = fakeTime();
	using media = install(new FakeMediaDevices());

	const mic = new Microphone({ enabled: true });
	await settle();

	// Kill every replacement the moment it arrives; the budget allows one reopen per failure.
	for (let i = 0; i < Retry.LIMIT; i++) {
		const before = media.tracks.length;
		media.latest().end();
		await backoff(time);
		expect(media.tracks.length).toBeGreaterThan(before);
	}

	// The budget is spent, so this death schedules nothing at all: a settle is enough to catch a
	// reopen that shouldn't happen.
	media.latest().end();
	await settle();

	// The first capture plus one retry per allowed failure, and nothing after.
	expect(media.tracks).toHaveLength(Retry.LIMIT + 1);

	// Critically, the dead track is not left published: encoders would get no frames while the UI
	// still reported a live source.
	expect(mic.out.source.peek()).toBeUndefined();

	mic.close();
});

test("a track that arrives dead is not published", async () => {
	onTestFinished(new Manual().install().close);
	using media = install(new FakeMediaDevices());
	media.bornDead = true;

	const mic = new Microphone({ enabled: true });
	await settle();

	expect(mic.out.source.peek()).toBeUndefined();

	mic.close();
});

test("a replug recovers a capture whose retries all failed", async () => {
	using time = fakeTime();
	using media = install(new FakeMediaDevices());

	const camera = new Camera({ enabled: true });
	await settle();
	expect(media.tracks).toHaveLength(1);

	// Unplug the only camera: the track dies and every reopen finds nothing.
	media.missing = true;
	media.replug([]);
	media.latest().end();
	await waitSpent(media, time);

	const spent = media.tracks.length;
	expect(camera.out.source.peek()).toBeUndefined();

	// Plug it back in. Without the device-list refund this stays dead forever, because an unpinned
	// `requested` is undefined both before and after, so nothing else reruns the capture.
	media.missing = false;
	media.replug([device("cam")]);
	await backoff(time);

	expect(media.tracks.length).toBeGreaterThan(spent);
	expect(published(camera.out.source.peek())).toBe(media.latest());

	camera.close();
});

test("picking a different device revives a capture whose retries all failed", async () => {
	using time = fakeTime();
	using media = install(new FakeMediaDevices());
	media.devices = [device("cam"), device("cam2")];

	const camera = new Camera({ enabled: true });
	await settle();

	// Burn the budget: every attempt hands back a dead track.
	media.bornDead = true;
	camera.device.preferred.set("cam");
	await waitSpent(media, time);

	const spent = media.tracks.length;
	expect(camera.out.source.peek()).toBeUndefined();

	// Selecting another device is the user's obvious recovery, and the device list has not changed,
	// so nothing else would rerun the capture.
	media.bornDead = false;
	camera.device.preferred.set("cam2");
	await backoff(time);

	expect(media.tracks.length).toBeGreaterThan(spent);
	expect(published(camera.out.source.peek())).toBe(media.latest());

	camera.close();
});

test("changing the constraints revives a capture whose retries all failed", async () => {
	using time = fakeTime();
	using media = install(new FakeMediaDevices());

	const mic = new Microphone({ enabled: true, constraints: { channelCount: 99 } });
	await settle();

	// The fake ignores constraints, so `missing` causes a terminal failure. The next
	// constraint edit is new intent and reopens the capture.
	media.missing = true;
	mic.constraints.set({ channelCount: 98 });
	await waitSpent(media, time);

	const spent = media.tracks.length;
	expect(mic.out.source.peek()).toBeUndefined();

	// Editing a constraint is new intent rather than another go at the same thing, so it buys a
	// fresh budget. Nothing else here would rerun the capture: the device list never changed.
	media.missing = false;
	mic.constraints.set({ channelCount: 1 });
	await backoff(time);

	expect(media.tracks.length).toBeGreaterThan(spent);
	expect(published(mic.out.source.peek())).toBe(media.latest());

	mic.close();
});

test("unrelated device churn does not disturb a healthy capture", async () => {
	onTestFinished(new Manual().install().close);
	using media = install(new FakeMediaDevices());

	const camera = new Camera({ enabled: true });
	await settle();
	expect(media.tracks).toHaveLength(1);

	// A second camera appears. Re-opening here would drop frames for no reason.
	media.replug([device("cam"), device("cam2")]);
	await settle(40);

	expect(media.tracks).toHaveLength(1);
	expect(published(camera.out.source.peek())).toBe(media.latest());

	camera.close();
});

test("screen capture releases every track when the video ends", async () => {
	using media = install(new FakeScreenDevices());

	const screen = new Screen({ enabled: true });
	await settle();
	expect(media.displays).toBe(1);
	expect(screen.out.source.peek()).toBeDefined();

	// Only the video track ends, as it does when the shared window closes. The audio track has to be
	// released too, or it keeps capturing invisibly.
	media.video.end();
	await settle();

	expect(screen.out.source.peek()).toBeUndefined();
	expect(media.audio.stopped).toBe(true);

	// getDisplayMedia needs a user gesture, so it must not re-prompt.
	expect(media.displays).toBe(1);

	screen.close();
});

test("screen capture releases every track when the audio ends", async () => {
	using media = install(new FakeScreenDevices());

	const screen = new Screen({ enabled: true });
	await settle();

	media.audio.end();
	await settle();

	expect(screen.out.source.peek()).toBeUndefined();
	expect(media.video.stopped).toBe(true);
	expect(media.displays).toBe(1);

	screen.close();
});

test("screen capture releases a share whose track arrives dead", async () => {
	using media = install(new FakeScreenDevices(true));

	const screen = new Screen({ enabled: true });
	await settle();

	// It fired "ended" before anything could listen, so publishing it would strand a dead share that
	// nothing clears.
	expect(screen.out.source.peek()).toBeUndefined();
	expect(media.audio.stopped).toBe(true);
	expect(media.displays).toBe(1);

	screen.close();
});

test("screen capture prompts again after being switched off and on", async () => {
	using media = install(new FakeScreenDevices());
	const enabled = new Signal(true);

	const screen = new Screen({ enabled });
	await settle();
	media.video.end();
	await settle();
	expect(media.displays).toBe(1);

	// Toggling the source off is the app's reset, so enabling it again is a fresh user action.
	enabled.set(false);
	await settle();
	enabled.set(true);
	await settle();

	expect(media.displays).toBe(2);

	screen.close();
});

for (const screenPixelRatio of [undefined, 2]) {
	test(`screen capture maps pixel ratio ${screenPixelRatio} into source scale`, async () => {
		using media = install(new FakeScreenDevices());
		const settings = spyOn(media.video, "getSettings").mockReturnValue({
			deviceId: "default",
			screenPixelRatio,
		} as MediaTrackSettings);
		const screen = new Screen({ enabled: true });
		try {
			await settle();
			const source = screen.out.source.peek()?.video;
			expect(source).toMatchObject({ track: media.video, scale: screenPixelRatio });
			settings.mockReturnValue({ deviceId: "default", screenPixelRatio: 1 } as MediaTrackSettings);
			expect(source).toMatchObject({ track: media.video, scale: 1 });
			expect(screen.out.source.peek()?.video).toBe(source);
		} finally {
			screen.close();
			settings.mockRestore();
		}
	});
}
