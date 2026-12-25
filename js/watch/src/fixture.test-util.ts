import { onTestFinished } from "bun:test";
import { Duration } from "@moq/clock";
import { manual } from "../../net/src/mock.ts";

/**
 * A test's clock and resources, released the moment it ends. Bun starts the next test while a timed-out
 * one is still suspended, so its own `using` and `finally` would run too late.
 */
export function fixture() {
	const scope = new DisposableStack();
	const clock = manual();
	const advance = clock.advance.bind(clock);
	let advancing: Promise<unknown> | undefined;
	onTestFinished(async () => {
		using _installed = clock;
		scope.dispose();
		// Let the in-flight advance finish before draining close notifications.
		await advancing;
		await advance(Duration.ZERO);
	});
	/** Await `work`, never resuming a test that has ended: its next step would land in another test. */
	async function during<T>(work: PromiseLike<T>): Promise<T> {
		await Promise.allSettled([work]);
		if (scope.disposed) await new Promise<never>(() => {});
		return work;
	}
	clock.advance = (duration) => {
		const work = advance(duration);
		advancing = Promise.allSettled([work]);
		return during(work);
	};
	return { scope, clock, during, advance: clock.advance };
}
