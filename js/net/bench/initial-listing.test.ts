import { expect, onTestFinished, spyOn, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import * as Identity from "../src/identity.ts";
import { ownClaim } from "../src/lite/announce.ts";
import * as Path from "../src/path.ts";
import { prepare } from "./initial-listing-browser.ts";

test("a buffered initial listing syncs before live withdrawals and reannouncements", async () => {
	onTestFinished(new Manual().install().close);
	const count = 1000;
	const prefix = Path.from("room/0");
	const bench = await prepare(count, [
		{ status: "endedId", id: 0n },
		{ status: "start", suffix: prefix, identity: Identity.parse("new"), claim: ownClaim(0n) },
		{ status: "endedId", id: 1n, lost: true },
	]);
	const debug = spyOn(console, "debug").mockImplementation(() => {});
	const scheduled = spyOn(globalThis, "queueMicrotask");
	try {
		const { pending } = await bench.run();
		expect(await pending).toMatchObject({ prefix, kind: "absent" });
		expect(await bench.listing.next()).toMatchObject({ prefix, kind: "present" });
		expect(await bench.listing.next()).toMatchObject({ prefix: "room/1", kind: "absent" });
		// One origin notification per claim plus sync and live changes. Neither the
		// session queue nor the listing queue should schedule a flush per claim.
		expect(scheduled.mock.calls.length).toBeLessThan(2 * count);
	} finally {
		scheduled.mockRestore();
		debug.mockRestore();
		bench.close();
	}
});
