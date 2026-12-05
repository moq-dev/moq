import { Duration, Instant } from "@moq/clock";
import * as MediaClock from "../media-clock.ts";
import { follow } from "../media-timeline.ts";

/**
 * Maps a file's presentation timeline onto our clock, repeating it forever.
 *
 * One instance is shared by a file's audio and video so both restart at the same instant. Without
 * that they would drift apart by the difference between the two tracks' durations on every loop.
 *
 * Not exported from `source/index.ts`: this is an implementation detail of the file source.
 */
export class Timeline {
	readonly #zero: Instant;
	// The file timestamp published at `zero`, in signed microseconds.
	readonly #start: number;
	readonly #duration: Duration;
	// How far the file is placed past the installed clock on the media clock, in microseconds.
	readonly #shift: number;
	// The media clock's suspend jumps since the file was placed, in microseconds.
	readonly #jumps: () => number;

	/**
	 * Anchor a file spanning `start` to `end` seconds at clock time `zero`, so its first sample goes
	 * out at `zero` however far into the recording it is stamped, such as an MPEG-TS PTS.
	 *
	 * A file with no usable span (unknown, empty, or infinite) can't be looped, only played once.
	 */
	constructor(zero: Instant, span: { start: number; end: number }) {
		this.#zero = zero;
		this.#start = Number.isFinite(span.start) ? Math.round(span.start * 1_000_000) : 0;
		this.#shift = MediaClock.capture(zero).asMicros() - zero.since(Instant.ZERO).asMicros();
		this.#jumps = follow();
		const duration = span.end - span.start;
		this.#duration = Number.isFinite(duration) && duration > 0 ? Duration.secs(duration) : Duration.ZERO;
	}

	/** Whether the file repeats rather than ending after one pass. */
	get loops(): boolean {
		return !this.#duration.isZero();
	}

	/**
	 * When a file timestamp, in signed microseconds, on the given pass should be published, on our
	 * clock. A timestamp before the span's start, such as an open-GOP frame presented before the
	 * first packet's timestamp, stays signed until it lands on the clock, which saturates at the
	 * clock's origin.
	 */
	at(micros: number, loop: number): Instant {
		const start = this.#zero.saturatingAdd(this.#duration.mul(loop));
		const offset = micros - this.#start;
		if (offset >= 0) return start.saturatingAdd(Duration.micros(offset));
		return start.saturatingSub(Duration.micros(-offset));
	}

	/**
	 * The media clock timestamp of a clock time from {@link at}. A file is placed on the media clock
	 * where it starts and keeps its own spacing after that, so its audio stays contiguous, until the
	 * media clock jumps a suspend ahead of it: the file then jumps with it, rather than publish late.
	 */
	stamp(at: Instant): Duration {
		const shift = this.#shift + this.#jumps();
		return Duration.micros(Math.max(at.since(Instant.ZERO).asMicros() + shift, 0));
	}

	/**
	 * The file timestamp, in signed microseconds, and pass due at the given clock time, the inverse
	 * of {@link at}.
	 */
	position(at: Instant): { micros: number; loop: number } {
		const elapsed = at.since(this.#zero);
		let loop = this.loops ? Math.floor(elapsed.divDuration(this.#duration)) : 0;
		// The quotient is a float, so step back a pass if it rounded up past the elapsed time.
		if (loop > 0 && this.#duration.mul(loop).gt(elapsed)) loop -= 1;
		return { micros: this.#start + elapsed.sub(this.#duration.mul(loop)).asMicros(), loop };
	}
}
