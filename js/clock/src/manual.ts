import { type Installed, install } from "./ambient.ts";
import type { Backend } from "./backend.ts";
import { drain, host } from "./host.ts";
import { type Duration, type Instant, instantOf, type Wall, wallMillis, wallOf } from "./types.ts";

type Timer = { at: number; order: number; index: number; ready: () => void };

/**
 * A clock that starts at zero and advances only when a test moves it.
 * Drive it serially: overlapping advance, jump, fire, or drive calls fail immediately.
 */
export class Manual {
	/** The reproducible starting wall time, 2025-01-01T00:00:00Z. */
	static readonly WALL_START: Wall = wallOf(1_735_689_600_000);
	// Nanoseconds since the origin.
	#now = 0;
	// Wall time is derived from an anchor so tiny advances don't vanish into an epoch-sized float.
	#wallAnchor = wallMillis(Manual.WALL_START);
	#wallAnchorAt = 0;
	// The wall time at instant zero, which a wall step moves and a suspend leaves.
	#origin = wallMillis(Manual.WALL_START);
	#timers: Timer[] = [];
	#order = 0;
	#revision = 0;
	#fired = 0;
	#tasks = 0;
	#driving: boolean | "interrupted" = false;
	#advancing = false;
	#armed?: () => void;
	#backend: Backend = {
		now: () => this.#now,
		wall: () => this.#wall(),
		origin: () => this.#origin,
		arm: (at, ready) => {
			const timer = { at, order: this.#order++, index: this.#timers.length, ready };
			this.#timers.push(timer);
			this.#up(timer.index);
			this.#revision++;
			if (at <= this.#now && !this.#advancing) this.#ready(timer);
			this.#armed?.();
			return () => {
				this.#remove(timer);
			};
		},
		// Yields stay real host tasks, so the host's other work still gets a turn, but the clock counts them.
		task: (ready) => {
			this.#tasks++;
			this.#revision++;
			host.task(() => {
				this.#tasks--;
				ready();
			});
		},
	};

	/** Install this clock in the current realm until the returned handle closes. */
	install(): Installed {
		return install(this.#backend);
	}

	/** Reject the active driver at its next turn so a test can drain teardown at the current time. @internal */
	interrupt(): void {
		if (!this.#driving) return;
		this.#driving = "interrupted";
		// A driver waiting for a timer may never see another one armed.
		this.#armed?.();
	}

	/** Read this clock's instant without installing it. */
	now(): Instant {
		return instantOf(this.#now);
	}

	/** Read this clock's wall time without installing it. */
	wall(): Wall {
		return wallOf(this.#wall());
	}

	#wall(): number {
		return this.#wallAnchor + (this.#now - this.#wallAnchorAt) / 1_000_000;
	}

	/** Jump forward without draining tasks, firing due timers late as a stalled event loop would. */
	jump(duration: Duration): void {
		if (this.#driving) throw new Error("time driver already pending");
		this.#driving = true;
		try {
			this.#now += duration.asNanos();
			this.#fire();
		} finally {
			this.#driving = false;
		}
	}

	/** Advance through each due deadline, draining tasks and pending yields before continuing to the target. */
	async advance(duration: Duration): Promise<void> {
		if (this.#driving) throw new Error("time driver already pending");
		this.#driving = true;
		try {
			await this.#advance(this.#now + duration.asNanos());
		} finally {
			this.#driving = false;
		}
	}

	/**
	 * Wait until a timer is armed, advance exactly to the earliest deadline, then drain like
	 * `advance` and return the instant reached. Awaits forever if no timer is ever armed.
	 */
	async fire(): Promise<Instant> {
		if (this.#driving) throw new Error("time driver already pending");
		this.#driving = true;
		try {
			await this.#advance();
			return instantOf(this.#now);
		} finally {
			this.#driving = false;
		}
	}

	/**
	 * Fire timers like repeated `fire` calls until `work` settles, then settle the same way.
	 * Time stops at the deadline being fired when `work` settles, and no wait outlives the call.
	 * Promise-based I/O such as a stream delivery lands before each deadline; a dynamic `import()`
	 * may not, so load modules first. Await it directly: bun's `expect(...).rejects` runs it nested,
	 * ahead of microtasks the caller already queued.
	 */
	async drive<T>(work: PromiseLike<T>): Promise<T> {
		if (this.#driving) throw new Error("time driver already pending");
		this.#driving = true;
		const done = Promise.resolve(work);
		let settled = false;
		const stop = () => {
			settled = true;
			// Settled work may never arm the timer a parked wait expects.
			this.#armed?.();
		};
		done.then(stop, stop);
		try {
			while (!settled) await this.#advance(undefined, () => settled);
		} finally {
			this.#driving = false;
		}
		return await done;
	}

	/** Set wall time forward or backward without passing monotonic time, moving the origin with it. */
	stepWall(wall: Wall): void {
		this.#wallAnchor = wallMillis(wall);
		this.#wallAnchorAt = this.#now;
		this.#origin = this.#wallAnchor - this.#now / 1_000_000;
	}

	/**
	 * Sleep the host for `duration`: wall time jumps forward while monotonic time and the origin
	 * stand still, as a page sees across a system suspend.
	 */
	suspend(duration: Duration): void {
		this.#wallAnchor = this.#wall() + duration.asMillis();
		this.#wallAnchorAt = this.#now;
	}

	// Without a target, advances to the earliest deadline unless `stop` holds first.
	async #advance(target?: number, stop?: () => boolean): Promise<void> {
		const fired = this.#fired;
		// Reached timers armed while draining join the heap once a target is chosen.
		this.#advancing = target !== undefined;
		try {
			for (;;) {
				const revision = this.#revision;
				await drain();
				if (this.#driving === "interrupted") throw new Error("time driver interrupted");
				// A yield armed while draining is still queued: time must not pass a yielding loop.
				if (this.#tasks > 0) continue;
				if (target === undefined) {
					if (stop?.()) return;
					// Select fire's target in the same turn that readies its first timer.
					const at = this.#fired !== fired ? this.#now : this.#timers[0]?.at;
					if (at === undefined) {
						// A later host task, such as I/O, may arm a timer after any drain.
						await new Promise<void>((resolve) => {
							this.#armed = resolve;
						});
						this.#armed = undefined;
						continue;
					}
					target = Math.max(this.#now, at);
					this.#advancing = true;
				}
				const first = this.#timers[0];
				if (first !== undefined && first.at <= target) {
					this.#now = Math.max(this.#now, first.at);
					this.#ready(first);
				} else if (this.#now < target) {
					this.#now = target;
				} else if (revision === this.#revision) {
					return;
				}
			}
		} finally {
			this.#advancing = false;
		}
	}

	#before(a: Timer, b: Timer): boolean {
		return a.at < b.at || (a.at === b.at && a.order < b.order);
	}

	#swap(a: number, b: number): void {
		const left = this.#timers[a];
		const right = this.#timers[b];
		this.#timers[a] = right;
		this.#timers[b] = left;
		left.index = b;
		right.index = a;
	}

	#up(index: number): void {
		while (index > 0) {
			const parent = (index - 1) >> 1;
			if (!this.#before(this.#timers[index], this.#timers[parent])) return;
			this.#swap(index, parent);
			index = parent;
		}
	}

	#down(index: number): void {
		for (;;) {
			let child = index * 2 + 1;
			if (child >= this.#timers.length) return;
			if (child + 1 < this.#timers.length && this.#before(this.#timers[child + 1], this.#timers[child])) child++;
			if (!this.#before(this.#timers[child], this.#timers[index])) return;
			this.#swap(index, child);
			index = child;
		}
	}

	#remove(timer: Timer): void {
		if (timer.index < 0) return;
		const index = timer.index;
		const last = this.#timers.pop();
		timer.index = -1;
		if (!last || last === timer) return;
		this.#timers[index] = last;
		last.index = index;
		this.#up(index);
		this.#down(last.index);
	}

	#ready(timer: Timer): void {
		this.#remove(timer);
		this.#revision++;
		this.#fired++;
		timer.ready();
	}

	#fire(): void {
		for (;;) {
			const first = this.#timers[0];
			if (!first || first.at > this.#now) return;
			this.#ready(first);
		}
	}
}
