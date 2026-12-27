import { expect, onTestFinished, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import * as Moq from "@moq/net";
import { publish } from "./examples/publish.ts";
import { subscribe } from "./examples/subscribe.ts";

test("a late subscriber drains the finished chat track", async () => {
	onTestFinished(new Manual().install().close);
	const origin = new Moq.Origin.Producer();
	const { route, track } = publish(origin);
	const messages: string[] = [];
	try {
		await subscribe(origin, (message) => messages.push(message));
		expect(messages).toEqual(["Hello", "MoQ!"]);
	} finally {
		route.close();
		track.close();
		origin.close();
	}
});
