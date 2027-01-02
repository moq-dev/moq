import { onTestFinished } from "bun:test";
import { Duration, timeout } from "@moq/clock";
import { manual } from "./mock.ts";

/**
 * A test's clock and resources, released the moment it ends. Bun starts the next test while a timed-out
 * one is still suspended, so its own `using` and `finally` would run too late.
 */
export function fixture() {
	const scope = new DisposableStack();
	const clock = manual();
	// Don't run the rest of an advance or a stalled read's deadline after a test ends.
	scope.defer(() => clock.interrupt());
	const advance = clock.advance.bind(clock);
	let advancing: Promise<unknown> | undefined;
	onTestFinished(async () => {
		using _installed = clock;
		scope.dispose();
		// Manual forbids overlapping advances, including one made by drive.
		// The caller observes failures while live. An interrupt rejects during teardown.
		await advancing?.catch(() => {});
		await advance(Duration.ZERO);
	});
	/** Await `work`, never resuming a test that has ended: its next step would land in another test. */
	async function during<T>(work: PromiseLike<T>): Promise<T> {
		try {
			return await work;
		} finally {
			if (scope.disposed) await new Promise<never>(() => {});
		}
	}
	function track<T>(work: Promise<T>): Promise<T> {
		advancing = work;
		return during(work);
	}
	function drive<T>(limit: Duration, work: PromiseLike<T>): Promise<T> {
		return track(clock.drive(timeout(limit, work)));
	}
	clock.advance = (duration) => track(advance(duration));
	return { scope, clock, during, advance: clock.advance, drive };
}
