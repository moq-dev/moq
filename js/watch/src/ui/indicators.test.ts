import { expect, mock, onTestFinished, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Origin, Path } from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import { Player } from "../player.ts";
import { indicators, observeIndicators } from "./indicators.ts";

mock.module("../audio/render-worklet.ts?worklet", () => ({ default: "" }));

function connection(error?: Error) {
	return {
		url: new Signal<URL | undefined>(new URL("https://relay.test/")),
		status: new Signal<"connecting" | "connected" | "disconnected">(error ? "disconnected" : "connected"),
		error: new Signal<Error | undefined>(error),
	};
}

test("a video failure replaces the spinner and live badge with a notice", () => {
	const input = {
		url: new URL("https://relay.test/"),
		connection: "connected",
		broadcast: "live",
		paused: false,
		videoStalled: true,
		audioStalled: false,
		audioBlocked: false,
	} as const;
	expect(indicators(input)).toMatchObject({ badge: { variant: "live" }, buffering: true, failed: undefined });

	const videoError = new DOMException("invalid encoded video", "EncodingError");
	const failed = "Could not play this video";
	for (const broadcast of ["live", "loading"] as const) {
		const shown = indicators({ ...input, broadcast, videoError });
		expect(shown).toMatchObject({ badge: undefined, buffering: false, failed });
	}
	// Audio still buffering behind the notice doesn't stack a spinner on it.
	expect(indicators({ ...input, videoError, audioStalled: true }).buffering).toBe(false);
	// Only one notice holds the center, and losing the broadcast says more.
	expect(indicators({ ...input, videoError, broadcast: "offline" })).toMatchObject({
		failed: undefined,
		offline: true,
	});
	expect(indicators({ ...input, videoError, connectionError: new Error("gone") }).failed).toBeUndefined();
	expect(indicators({ ...input, videoError, connection: "disconnected" }).badge?.text).toBe("Disconnected");
});

test("blocked audio prompts for a gesture instead of buffering", () => {
	const input = {
		url: new URL("https://relay.test/"),
		connection: "connected",
		broadcast: "live",
		paused: false,
		videoStalled: false,
		audioStalled: true,
		audioBlocked: true,
	} as const;
	expect(indicators(input)).toMatchObject({ badge: { variant: "live" }, buffering: false, audioBlocked: true });
	// Audio that may play but ran dry is buffering, and so is video whatever audio does.
	expect(indicators({ ...input, audioBlocked: false })).toMatchObject({ buffering: true, audioBlocked: false });
	expect(indicators({ ...input, videoStalled: true })).toMatchObject({ buffering: true, audioBlocked: true });

	// A gesture brings no sound to a player with nothing to play.
	for (const patch of [
		{ paused: true },
		{ broadcast: "connecting" },
		{ broadcast: "offline" },
		{ broadcast: "unsupported" },
		{ broadcast: "error", broadcastError: new Error("unauthorized") },
		{ connectionError: new Error("gone") },
		{ codec: { kind: "audio" as const, names: ["x-refused"] } },
	] satisfies Partial<Parameters<typeof indicators>[0]>[]) {
		expect(indicators({ ...input, ...patch }).audioBlocked).toBe(false);
	}
});

// A lent connection swapped in while the broadcast stays put must still move the notices.
test("indicators follow a swapped connection while the broadcast is unchanged", async () => {
	onTestFinished(new Manual().install().close);
	const refusing = connection(new Error("unauthorized"));
	const healthy = connection();
	const active = new Signal(refusing);
	// A real player on a broadcast nobody announces, so it reads "connecting" throughout.
	const origin = new Origin.Producer();
	const player = new Player({ origin, name: Path.from("live.hang") });
	const viewer = {
		video: player.video,
		audio: player.audio,
		broadcast: player.broadcast,
		controls: player.in,
		connection: refusing,
		out: { connection: active },
	};

	const effect = new Effect();
	try {
		const indicators = observeIndicators(effect, viewer);
		await yieldNow();
		expect(indicators.peek()?.refused).toBe("Could not connect");
		active.set(healthy);
		await yieldNow();
		expect(indicators.peek()?.refused).toBeUndefined();
		expect(indicators.peek()?.badge?.variant).toBe("connecting");
	} finally {
		effect.close();
		player.close();
		origin.close();
	}
});
