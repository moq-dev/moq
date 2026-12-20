import { expect, onTestFinished, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Origin, Path } from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import { Player } from "../player.ts";
import { observeIndicators } from "./indicators.ts";

function connection(error?: Error) {
	return {
		url: new Signal<URL | undefined>(new URL("https://relay.test/")),
		status: new Signal<"connecting" | "connected" | "disconnected">(error ? "disconnected" : "connected"),
		error: new Signal<Error | undefined>(error),
	};
}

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
		expect(indicators.peek()?.refused).toBe("Could not connect: unauthorized");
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
