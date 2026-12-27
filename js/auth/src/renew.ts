import { Duration, now, sleep, wall } from "@moq/clock";
import { base64url, decodeJwt } from "jose";
import * as Json from "./json.ts";
import { boundToken, UnixSecondsSchema } from "./wire.ts";

/** Options for {@link renew}. */
export interface RenewOptions {
	/** Abort signing or waiting, rejecting a pending read with the signal's reason. */
	signal?: AbortSignal;
	/** How much earlier than the midpoint to renew. Defaults to zero. */
	margin?: Duration;
	/** Signing failures use exponential backoff with equal jitter. */
	retry?: {
		/** First retry ceiling, defaulting to one second. */
		initial?: Duration;
		/** Maximum retry ceiling, defaulting to thirty seconds. */
		max?: Duration;
	};
}

// Even if sign ignores cancellation, don't hold the caller until it settles.
// Each attempt removes its listener before starting another.
async function request(sign: (signal: AbortSignal) => Promise<string>, signal: AbortSignal): Promise<string> {
	signal.throwIfAborted();
	let resolve!: (value: string | PromiseLike<string>) => void;
	let reject!: (reason?: unknown) => void;
	const promise = new Promise<string>((res, rej) => {
		resolve = res;
		reject = rej;
	});
	const abort = () => reject(signal.reason);
	signal.addEventListener("abort", abort, { once: true });
	try {
		sign(signal).then(resolve, reject);
		return await promise;
	} finally {
		signal.removeEventListener("abort", abort);
	}
}

async function waitFor(
	delay: number,
	signal: AbortSignal,
	received = wall().asUnixMillis(),
	start = now(),
): Promise<void> {
	for (;;) {
		signal.throwIfAborted();
		const elapsed = Math.max(now().since(start).asMillis(), wall().asUnixMillis() - received);
		const left = delay - elapsed;
		if (left <= 0) return;
		await sleep(Duration.millis(Math.min(1000, Math.ceil(left))), { signal });
	}
}

/**
 * Yield a signed JWT on demand, then renew halfway from issuance (or receipt if iat
 * is absent) to expiry. Only the schedule uses the unverified timestamps. A JWT
 * without exp is yielded once. Malformed tokens fail the iterator.
 *
 * A suspended monotonic clock can lag wall time. Check both at least once per
 * second while a read is pending, matching the resolution of MoQ's JWT timestamps.
 */
export async function* renew(
	sign: (signal: AbortSignal) => Promise<string>,
	options: RenewOptions = {},
): AsyncGenerator<string, void, void> {
	const signal = options.signal ?? new AbortController().signal;
	const margin = options.margin?.asMillis() ?? 0;
	const initial = options.retry?.initial?.asMillis() ?? 1000;
	const max = options.retry?.max?.asMillis() ?? 30_000;
	if (!(initial >= 1 && initial <= max && Number.isFinite(max))) {
		throw new RangeError("Expected 1ms <= initial <= max for signing retries");
	}

	let retry = initial;
	for (;;) {
		signal.throwIfAborted();
		const token = await request(sign, signal).catch(() => undefined);
		signal.throwIfAborted();
		const received = wall().asUnixMillis();
		const start = now();
		if (token !== undefined) {
			boundToken(token);
			const [, encodedPayload] = token.split(".");
			if (encodedPayload === undefined) throw new Error("malformed JWT");
			Json.parse(new TextDecoder("utf-8", { fatal: true }).decode(base64url.decode(encodedPayload)));
			const { exp, iat } = decodeJwt(token);
			const issued = iat === undefined ? received : UnixSecondsSchema.parse(iat) * 1000;
			if (exp === undefined) {
				yield token;
				return;
			}
			const expires = UnixSecondsSchema.parse(exp) * 1000;
			// With iat, use the token's declared lifetime. This is independent of a
			// device clock being fast or slow, and gives the relay's actual schedule.
			const lifetime = expires - issued;
			if (lifetime > 0 && (iat !== undefined || exp > Math.floor(received / 1000))) {
				const age = Math.min(lifetime, Math.max(0, received - issued));
				// A quarter-life floor prevents a fast clock or a large margin from
				// turning each successful renewal into a tight signing loop.
				const floor = Math.max(1, lifetime / 4);
				const target = Math.max(floor, lifetime / 2 - age - Math.min(margin, lifetime / 4));
				retry = initial;
				yield token;
				await waitFor(target, signal, received, start);
				continue;
			}
		}
		const retryDelay = Math.max(retry / 2 + 1, retry * (0.5 + Math.random() / 2));
		await waitFor(retryDelay, signal);
		retry = Math.min(max, retry * 2);
	}
}
