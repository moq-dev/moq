// A bun test preload: tests fail on host-clock reads or timers unless they install Manual or call hostTime().
import { afterEach, beforeEach } from "bun:test";
import { reset } from "./ambient.ts";
import { guard } from "./host.ts";

beforeEach(() => {
	// A timed-out test's clock is still installed, since its own cleanup hasn't run.
	reset();
	guard.test = { real: false };
});

afterEach(() => {
	const denied = guard.test?.denied;
	guard.test = undefined;
	if (denied !== undefined) throw new Error(denied);
});
