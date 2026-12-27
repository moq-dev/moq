import { afterEach, beforeEach, onTestFinished } from "bun:test";
import type { Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";

/**
 * Install one Manual clock per test and keep it through the test's teardown callbacks.
 *
 * Returns a `manual()` helper that hands out the current test's clock (or replaces it cleanly if
 * called again inside a loop), never stacking a second frozen clock underneath.
 */
export function useManualClock(): () => Manual & Disposable {
	let clock: Manual;
	let installed: Installed | undefined;
	let used = false;

	beforeEach(() => {
		clock = new Manual();
		installed = clock.install();
		used = false;
	});

	afterEach(() => {
		// Bun runs finish callbacks in registration order, after all afterEach hooks.
		if (installed) onTestFinished(installed.close);
		installed = undefined;
	});

	return () => {
		if (used || !installed) {
			installed?.close();
			clock = new Manual();
			installed = clock.install();
		}
		used = true;
		return Object.assign(clock, { [Symbol.dispose]() {} });
	};
}
