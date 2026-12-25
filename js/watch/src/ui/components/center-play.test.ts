import { expect, test } from "bun:test";
import { Effect, Signal } from "@moq/signals";
import type MoqWatch from "../../element.ts";

test("hides the play button while the catalog needs a newer player, audio-only playback fails, or the connection stopped", async () => {
	// Effects run asynchronously, so each write to `style.display` resolves the pending wait.
	let wake = () => {};
	const written = () => new Promise<void>((resolve) => (wake = resolve));
	let display: string | undefined;
	const style = {
		get display() {
			return display;
		},
		set display(value) {
			display = value;
			wake();
		},
	};

	// The only DOM the component touches: a button holding an icon span.
	const original = globalThis.document;
	const originalHTMLElement = globalThis.HTMLElement;
	globalThis.HTMLElement ??= class {} as unknown as typeof HTMLElement;
	globalThis.document = {
		createElement: () => ({
			style,
			setAttribute: () => {},
			replaceChildren: () => {},
			addEventListener: () => {},
			removeEventListener: () => {},
		}),
	} as unknown as Document;

	const status = new Signal<"connecting" | "offline" | "loading" | "live" | "error" | "unsupported">("live");
	const video = {
		catalog: new Signal<{ renditions: Record<string, unknown> } | undefined>({ renditions: { hd: {} } }),
		config: new Signal<object | undefined>({}),
		error: new Signal<Error | undefined>(undefined),
	};
	const failed = new Signal<Error | undefined>(undefined);
	const audio = { error: new Signal<Error | undefined>(undefined) };
	const refusing = { error: new Signal<Error | undefined>(undefined) };
	const connection = new Signal(refusing);
	const watch = {
		controls: { paused: new Signal(true) },
		video: { out: { error: failed }, source: { out: video } },
		audio: { source: { out: audio } },
		out: { connection, broadcast: new Signal({ out: { error: new Signal(undefined), status } }) },
	} as unknown as MoqWatch;

	const effect = new Effect();
	try {
		const { centerPlay } = await import("./center-play.ts");
		let next = written();
		centerPlay(effect, watch);
		await next;
		expect(display).toBe("");

		next = written();
		status.set("unsupported");
		await next;
		expect(display).toBe("none");

		next = written();
		status.set("live");
		await next;
		expect(display).toBe("");

		// The Retry notice takes its place.
		next = written();
		failed.set(new DOMException("invalid encoded video", "EncodingError"));
		await next;
		expect(display).toBe("none");

		// Unless the publisher muted the video that failed.
		next = written();
		video.config.set(undefined);
		await next;
		expect(display).toBe("");
		video.config.set({});
		failed.set(undefined);
		next = written();
		await next;
		expect(display).toBe("");

		// Audio that can't play speaks for the broadcast only once there is no video rendition.
		audio.error.set(new DOMException("no supported audio renditions", "NotSupportedError"));
		next = written();
		video.catalog.set({ renditions: {} });
		await next;
		expect(display).toBe("none");

		next = written();
		video.catalog.set({ renditions: { hd: {} } });
		await next;
		expect(display).toBe("");

		// The connection notice takes the center, on whichever connection is in use.
		next = written();
		refusing.error.set(new Error("unreachable"));
		await next;
		expect(display).toBe("none");

		next = written();
		connection.set({ error: new Signal<Error | undefined>(undefined) });
		await next;
		expect(display).toBe("");
	} finally {
		effect.close();
		globalThis.document = original;
		globalThis.HTMLElement = originalHTMLElement;
	}
});
