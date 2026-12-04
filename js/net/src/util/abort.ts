import { race } from "@moq/signals";

// Settle with `promise`, or reject with the signal's reason once it aborts. An already-aborted
// signal rejects at once. There's no cancellation of `promise` itself; the caller releases
// whatever it holds when this rejects.
export async function untilAborted<T>(promise: Promise<T>, signal?: AbortSignal): Promise<T> {
	if (!signal) return promise;
	if (signal.aborted) {
		// Observed, since the caller drops it: a later rejection is not unhandled.
		promise.catch(() => undefined);
		throw signal.reason;
	}

	const { promise: aborted, reject } = Promise.withResolvers<never>();
	const onAbort = () => reject(signal.reason);
	signal.addEventListener("abort", onAbort, { once: true });
	try {
		return await race([promise, aborted]);
	} finally {
		signal.removeEventListener("abort", onAbort);
	}
}

// Settle with the first of `values`, as `race` does, or reject with `cause` of the signal's reason
// once it aborts. One race holds every listener, so whichever settles first drops them all.
export async function raceAborted<const T extends readonly unknown[]>(
	values: T,
	signal: AbortSignal | undefined,
	cause: (reason: unknown) => unknown = (reason) => reason,
): Promise<Awaited<T[number]>> {
	if (!signal) return race(values);
	const { promise: aborted, reject } = Promise.withResolvers<never>();
	const onAbort = () => reject(cause(signal.reason));
	if (signal.aborted) onAbort();
	else signal.addEventListener("abort", onAbort, { once: true });
	try {
		return await race([...values, aborted]);
	} finally {
		signal.removeEventListener("abort", onAbort);
	}
}
