/**
 * What a route's failure says about what it served, for a front to judge.
 *
 * @module
 */
import { Retry, retry, SessionError, StreamCode, StreamError, sessionClosed } from "./error.ts";

/** A copy claiming the same content with different metadata: refused rather than reinterpreted. */
export class Incompatible extends Error {
	constructor(name: string) {
		super(`track ${name} changed its properties across routes`);
		this.name = "Incompatible";
	}
}

/**
 * Whether `err` says the route is going away rather than that it gave up on the copy: its
 * answer is no verdict, and the next route is asked. Mirrors the Rust front's `closing`.
 */
export function closing(err: Error): boolean {
	if (err instanceof StreamError) return err.code === StreamCode.GoingAway || err.code === StreamCode.SessionClosed;
	return err instanceof SessionError || sessionClosed(err);
}

/**
 * A source losing its route to the content: only another route continues it. Mirrors the Rust
 * `Error::unroutable`.
 */
export function unroutable(err: Error): boolean {
	return retry(err) === Retry.Reroute;
}

/**
 * The peer failing one stream on a session that serves on, so no route change follows. Mirrors the
 * Rust `Error::stream_failed`.
 */
export function streamFailed(err: Error): boolean {
	return err instanceof StreamError && retry(err) === Retry.Same && !closing(err);
}
