import { onTestFinished, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import { roundTrip } from "./examples/snapshot-and-stream.ts";

test("canonical JSON examples round trip in process", async () => {
	onTestFinished(new Manual().install().close);
	await roundTrip();
});
