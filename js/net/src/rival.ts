/**
 * The evidence that the identity a path resolves to went silent while another identity at the path
 * still advances. Mirrors `model::rival` in `rs/moq-net`.
 *
 * With standbys on, the origin keeps one {@link Judge} per path and identity an unpinned request
 * for the path resolves to, shared by every front serving it (see `resume.ts`). While any of those
 * fronts has a reader of a track's payload, the judge watches one other identity at the path, its
 * rival, through a metadata subscription on each such track. Independent identities number and
 * stamp their groups each their own way, so unlike a standby's alternate route (see `standby.ts`),
 * the rival owes the serving identity nothing, and the evidence is activity: once no read track of
 * the serving identity shows progress for the widest of its readers' budgets while the rival
 * reports a frame, the serving identity is silent, and the origin demotes it at the path for the
 * rival. Comparison is still the only evidence, never silence: both quiet demotes nothing. A window
 * opens no earlier than the rival's feed of a track was accepted, so the frames that arrive the
 * moment it opens prove nothing.
 *
 * Progress is a frame the track's copy commits, or a frame the serving identity's own standby
 * reported that the copy still owes: a route that stalled while its publisher still delivers moves
 * to another route of the same identity, never to another identity. Before a verdict, the judge
 * asks each silent probe's standby to sweep the identity's other routes ({@link Sweep}): the
 * standby, which owns its route, counts each one it watched a full budget without a frame the copy
 * owes, however it got there ({@link Examined}), and moves on until it examined every one there when
 * the sweep began, so routes coming and going never hold it up. Any of them delivering is progress,
 * and only once every probe it asked finished, and the rival reports a frame afresh, does the rival
 * replace the identity.
 *
 * When neither identity shows progress for the judge's patience, the widest budget its probes'
 * readers ask now, the rival is no evidence either way, as when its route never answers: the judge
 * moves to the next other identity in turn. A pass reaches every one at the path when it began, one
 * arriving since waiting for the next pass, so every pass ends, and the patience doubles once a pass
 * ends. A first pass at one budget each reaches a live identity however many quiet
 * ones rank first. Progress on either side brings the patience back to one budget.
 *
 * @module
 */
import { Duration, type Instant, now, sleepUntil } from "@moq/clock";
import { type Dispose, type Getter, race, Signal } from "@moq/signals";
import type * as broadcast from "./broadcast.ts";
import type * as Identity from "./identity.ts";
import { hooks } from "./internal.ts";
import type * as Meta from "./meta.ts";
import { DEFAULT_BUDGET, Feed, live, MAX_DOUBLINGS } from "./standby.ts";
import type * as track from "./track.ts";

/** What the serving identity, and the rival, showed across the probes. Mirrors the Rust `Silence`. */
export class Silence {
	/** When the serving identity last showed progress on a probe, or the watching began. */
	heard: Instant;
	/** When either identity last showed progress, or the watching began. */
	active: Instant;

	/** Watching from `at`, with nothing heard yet. */
	constructor(at: Instant = now()) {
		this.heard = at;
		this.active = at;
	}

	/** The serving identity showed progress at `at`, which restarts the window. */
	hear(at: Instant): void {
		this.heard = at;
		this.active = at;
	}

	/** Whether the serving identity showed no progress for `widest` by `at`. */
	silent(at: Instant, widest: Duration): boolean {
		return this.heard.saturatingAdd(widest).le(at);
	}

	/** When neither identity having shown progress since means the rival is quiet, under `patience`. */
	deadline(patience: Duration): Instant {
		return this.active.saturatingAdd(patience);
	}

	/** Whether neither identity showed progress for `patience` by `at`. */
	quiet(at: Instant, patience: Duration): boolean {
		return this.deadline(patience).le(at);
	}
}

/**
 * How long the judge waits for either identity to show progress before the rival moves on: the
 * widest budget its probes' readers ask now, doubled for each full pass of quiet rivals since
 * either identity last showed progress.
 */
export function patience(widest: Duration, doublings: number): Duration {
	return widest.mul(2 ** Math.min(doublings, MAX_DOUBLINGS));
}

/** The serving identity's progress on one probe as last seen. Mirrors the Rust `Seen`. */
export class Seen {
	#seen?: string;
	#watched?: { copy: track.Producer; dispose: Dispose };
	/** Whether the copy committed a frame since last asked, though its newest group may hold only a header. */
	#committed = false;

	/** Seeing `copy` as it stands. */
	constructor(copy: track.Producer | undefined) {
		this.#watch(copy);
		this.#seen = copy && hooks.cachedProgress(copy);
	}

	#watch(copy: track.Producer | undefined): void {
		if (copy === this.#watched?.copy) return;
		this.close();
		this.#watched = copy && {
			copy,
			dispose: hooks.watchDebt(copy, (committed) => {
				this.#committed ||= committed;
			}),
		};
	}

	/**
	 * Whether the serving identity showed progress on the probe since last asked: `copy` committed a
	 * frame, or its standby `owes` one.
	 */
	heard(copy: track.Producer | undefined, owes: boolean): boolean {
		const seen = copy && hooks.cachedProgress(copy);
		const moved = this.#committed || seen !== this.#seen;
		this.#watch(copy);
		this.#committed = false;
		this.#seen = seen;
		return moved || owes;
	}

	/** Stop watching the copy. Idempotent. */
	close(): void {
		this.#watched?.dispose();
		this.#watched = undefined;
	}
}

/** One probe's watch on the rival's copy of its track. */
export class Watch {
	readonly #feed: Feed;
	#budget: Duration;
	/** Whether the rival reported a frame since the last {@link poll}. */
	#reported = false;

	/**
	 * A watch reading `feed`, a metadata subscription on the rival's copy of the track (undefined
	 * when there is none) at the live edge as far back as `budget`. `wake` runs on each report and
	 * once the feed is accepted.
	 */
	constructor(feed: Meta.Subscriber | undefined, budget: Duration, wake: () => void) {
		this.#feed = new Feed(feed);
		this.#budget = budget;
		void this.#feed.read(() => {
			this.#reported = true;
			wake();
		}, wake);
	}

	/**
	 * Take what the rival reported under the readers' `budget` at `at`, after `silence` heard what
	 * the serving identity showed: true once the rival reported a frame a full budget into a window
	 * in which `silence` heard nothing.
	 */
	poll(silence: Silence, budget: Duration, at: Instant): boolean {
		if (!budget.eq(this.#budget)) {
			this.#budget = budget;
			this.#feed.update(budget);
		}
		const reported = this.#reported;
		this.#reported = false;
		if (reported) silence.active = at;
		const since = this.#feed.since;
		if (!reported || since === undefined) return false;
		return since.max(silence.heard).saturatingAdd(budget).le(at);
	}

	/** Close the rival's subscription. Idempotent. */
	close(): void {
		this.#feed.close();
	}
}

/**
 * A judge's ask that each silent probe's standby sweep the serving identity's other routes before a
 * verdict: the probes it asked, as they stood when it began, and the generation numbering it. A
 * probe that came since is not waited for, though its progress still counts, and one that left is
 * waited for no more. Mirrors the Rust `Sweep`.
 */
export class Sweep<K> {
	readonly generation: number;
	#members: Set<K>;

	/** The sweep numbered `generation`, asking `members`. */
	constructor(generation: number, members: Iterable<K>) {
		this.generation = generation;
		this.#members = new Set(members);
	}

	/** Whether it asked `key`. */
	asks(key: K): boolean {
		return this.#members.has(key);
	}

	/**
	 * Whether every probe it asked that is still `active`, each with the latest generation its
	 * standby finished, finished this one. Lets go of the probes that left.
	 */
	done(active: Iterable<[K, number]>): boolean {
		const present = new Set<K>();
		let finished = true;
		for (const [key, swept] of active) {
			if (!this.#members.has(key)) continue;
			if (swept < this.generation) finished = false;
			present.add(key);
		}
		this.#members = present;
		return finished;
	}
}

/** What a standby sweeping its routes does next; see {@link Examined.step}. */
export type Examine = "done" | "move" | "wait" | Instant;

/**
 * How long a sweep waits for a route to accept the standby's feed: twice the readers' `budget`, and
 * no less than {@link DEFAULT_BUDGET}, whatever the standby's own backed-off patience. A route slower
 * than that to answer is passed over. Mirrors the Rust `rival::setup`.
 */
export function setup(budget: Duration): Duration {
	return budget.mul(2).max(DEFAULT_BUDGET);
}

/**
 * What one probe's standby examined of the serving identity's other routes for a {@link Sweep}: each
 * route counts once the standby watched it a full budget from its feed's acceptance without reporting
 * a frame the copy owes, whichever moved the standby there, so time it already watched counts, and
 * setting up a slow route never does. A route whose feed is not accepted within {@link setup} of the
 * standby being sent there, unanswered or refused, counts too, so none holds a sweep up. It examines the routes there when it began, waiting for none that left
 * since and none that arrived, so every sweep ends however the routes churn. Mirrors the Rust
 * `Examined`.
 */
export class Examined<R> {
	readonly generation: number;
	/** Nothing looked at yet, the routes still to examine taken from the first look, or done. */
	#state: { kind: "fresh" } | { kind: "remaining"; routes: Set<R> } | { kind: "done" } = { kind: "fresh" };

	/** Nothing examined yet for the sweep numbered `generation`. */
	constructor(generation: number) {
		this.generation = generation;
	}

	/** Whether it examined every route. */
	get done(): boolean {
		return this.#state.kind === "done";
	}

	/**
	 * At `at`, with the standby on `watching` (its route, when the standby was sent there, and when
	 * its feed was accepted if it was), `owes` whether it reported a frame the copy lacks, `routes` the
	 * routes it takes turns on, and `budget` the readers' budget: "done" once it examined every route,
	 * "move" once it examined the route it watches and another is left, the instant the route it
	 * watches has had its budget, or "wait" for a route to watch or an owed frame to settle.
	 */
	step(
		routes: readonly R[],
		watching: { route: R; sent: Instant; accepted: Instant | undefined } | undefined,
		owes: boolean,
		budget: Duration,
		at: Instant,
	): Examine {
		if (this.#state.kind === "done") return "done";
		if (this.#state.kind === "fresh") this.#state = { kind: "remaining", routes: new Set(routes) };
		const remaining = this.#state.routes;
		for (const route of remaining) if (!routes.includes(route)) remaining.delete(route);
		// Watched a budget from acceptance without an owed frame, or never accepted within the setup after
		// the standby was sent there.
		const until =
			watching &&
			(watching.accepted ? watching.accepted.saturatingAdd(budget) : watching.sent.saturatingAdd(setup(budget)));
		if (watching && until && !owes && until.le(at)) remaining.delete(watching.route);
		if (remaining.size === 0) {
			this.#state = { kind: "done" };
			return "done";
		}
		if (!watching || !until) return "wait";
		// Examined, or arrived since the sweep began: on to the next.
		if (!remaining.has(watching.route)) return "move";
		return owes ? "wait" : until;
	}
}

/** One read payload track of a front serving the judged identity, as the {@link Judge} weighs it. */
export interface Probe {
	/** The track's name. */
	readonly name: string;
	/** Whether a reader still reads the track's payload from the front. */
	active(): boolean;
	/** The serving identity's copy the track reads, if any. */
	copy(): track.Producer | undefined;
	/** Whether the track's own standby reported a frame the copy still owes. */
	owes(): boolean;
	/** The readers' budget. */
	budget(): Duration;
	/** Ask the track's standby to sweep the identity's other routes, by generation; 0 calls it off. */
	sweep(generation: number): void;
	/** The latest sweep the track's standby finished, or 0. */
	swept(): number;
}

/** The route of another identity a {@link Judge} watches as its rival. Mirrors the Rust `Rival`. */
export interface Rival {
	/** The route, as its origin keys it. */
	readonly route: object;
	/** The identity it carries. */
	readonly identity: Identity.Valid;
}

/** What a {@link Judge} asks of its origin. */
export interface Rivals {
	/** Changes whenever a route or verdict at the path does, so the judge looks again. */
	readonly changed: Getter<unknown>;
	/**
	 * Whether the judge may still watch `rival`'s route: the judged identity wins the path through a
	 * route a probe costs no payload through, and `rival` is another identity's such route there,
	 * at that identity's newest epoch. A lookup, so the judge pays nothing for the other routes at
	 * the path changing, its rival's identity's other routes repricing included.
	 */
	holds(rival: Rival): boolean;
	/**
	 * The route of `identity` at the path the judge may watch as its rival, its best one there:
	 * none unless the judged identity wins the path through a route a probe costs no payload
	 * through, and only such routes. A lookup among that identity's own routes, taken when a pass
	 * reaches it.
	 */
	route(identity: Identity.Valid): Rival | undefined;
	/**
	 * The other identities at the path the judge may watch as its rival, best first and those a
	 * verdict demoted there last: the members of a pass. One walk, taken only once a pass ends.
	 */
	identities(): Identity.Valid[];
	/** Ask `rival`'s route for the path's broadcast, holding the request open until `signal` aborts. */
	request(rival: Rival, signal: AbortSignal): Promise<broadcast.Consumer | undefined>;
	/** The judged identity showed no progress while `rival` advanced: demote it for that one. */
	demote(rival: Rival): void;
}

/**
 * The verdict on one identity at one path, shared by every front serving it: see the module docs.
 * Mirrors the Rust front driver's rival steps.
 */
export class Judge {
	readonly #rivals: Rivals;
	readonly #probes = new Set<Probe>();
	/** The rival in turn, watched through the same route while that one still is one. */
	#rival?: Rival;
	/**
	 * The other identities whose turn is still to come this pass, best last, as the path ranked them
	 * when the pass began: one that arrives since waits for the next pass, so every pass ends.
	 */
	#pass: Identity.Valid[] = [];
	/** Whether a rival's turn ended quiet this pass, so the next pass doubles the patience. */
	#turned = false;
	/**
	 * How many passes ended with a quiet turn since either identity last showed progress, which
	 * doubles the patience.
	 */
	#doublings = 0;
	/** The judged identity's progress on each probe as last seen. */
	readonly #heard = new Map<Probe, Seen>();
	/** The sweep asked of the silent probes' standbys, and how many were asked, which numbers each. */
	#sweep?: Sweep<Probe>;
	#sweeps = 0;
	#wake?: () => void;
	#closed = false;
	readonly #closedOnce = Promise.withResolvers<void>();

	constructor(rivals: Rivals) {
		this.#rivals = rivals;
		void this.#run();
	}

	/** Weigh `probe` until the returned dispose. */
	probe(probe: Probe): () => void {
		this.#probes.add(probe);
		this.wake();
		return () => {
			this.#probes.delete(probe);
			this.#unhear(probe);
			this.wake();
		};
	}

	#unhear(probe: Probe): void {
		this.#heard.get(probe)?.close();
		this.#heard.delete(probe);
	}

	/** Look again at the probes, as after a reader came or went. */
	wake(): void {
		this.#wake?.();
	}

	/** Stop judging, letting go of what was asked of the rival. Idempotent. */
	close(): void {
		if (this.#closed) return;
		this.#closed = true;
		this.#closedOnce.resolve();
		this.#endSweep();
		for (const probe of this.#heard.keys()) this.#unhear(probe);
		this.wake();
	}

	/** Whether any probe has a reader of its payload: only then is the rival asked anything. */
	#wanted(): boolean {
		for (const probe of this.#probes) if (probe.active()) return true;
		return false;
	}

	/**
	 * The rival in turn while a reader wants one: watched through the same route while that one
	 * still is one, so a route change elsewhere at the path, its own identity's other routes
	 * repricing included, costs a lookup and keeps the evidence. Once it is not, as when it left or
	 * a newer epoch of its identity superseded it, the turn ends there and the pass's next identity
	 * takes its turn, so no churn of one identity's routes holds a pass up; the identity comes again
	 * next pass. Mirrors the Rust `JudgeTask::select`.
	 */
	#select(): Rival | undefined {
		if (!this.#wanted()) return undefined;
		if (this.#rival && this.#rivals.holds(this.#rival)) return this.#rival;
		this.#rival = this.#next();
		return this.#rival;
	}

	/**
	 * The next identity of the pass that still has a route to watch, or, once none is left, the
	 * first of a new pass, which ranks the path afresh and doubles the patience when a turn of the
	 * last one ended quiet. Mirrors the Rust `JudgeTask::next_rival`.
	 */
	#next(): Rival | undefined {
		for (const fresh of [false, true]) {
			for (let identity = this.#pass.pop(); identity !== undefined; identity = this.#pass.pop()) {
				const rival = this.#rivals.route(identity);
				if (rival) return rival;
			}
			if (fresh) break;
			if (this.#turned) this.#doublings++;
			this.#turned = false;
			this.#pass = this.#rivals.identities().reverse();
		}
		return undefined;
	}

	/** Call off the sweep, telling the probes it asked that are still here to stop. */
	#endSweep(): void {
		const sweep = this.#sweep;
		this.#sweep = undefined;
		if (!sweep) return;
		for (const probe of this.#probes) if (sweep.asks(probe)) probe.sweep(0);
	}

	async #run(): Promise<void> {
		while (!this.#closed) {
			const rival = this.#select();
			if (rival === undefined) {
				this.#endSweep();
				const woken = new Promise<void>((resolve) => {
					this.#wake = resolve;
				});
				// A lazy wait, released once another wins: a native one would leave a listener per wake.
				await race([woken, Signal.race(this.#rivals.changed), this.#closedOnce.promise]);
				continue;
			}
			const verdict = await this.#watch(rival);
			if (verdict === "silent") {
				this.#rival = undefined;
				this.#pass = [];
				this.#turned = false;
				this.#doublings = 0;
			} else if (verdict === "quiet") {
				// Patience doubles once every other identity had its turn: a first pass at one budget
				// each reaches a live one however many quiet ones rank first.
				this.#rival = undefined;
				this.#turned = true;
			}
		}
	}

	/**
	 * Watch `rival`, the one in turn, from its request on: "silent", demoting the judged identity
	 * for it, once no probe of the judged identity showed progress for the widest budget while the
	 * rival reported a frame, the standbys it asked swept the identity's other routes and found
	 * none, and the rival reported afresh;
	 * "quiet" once neither showed progress for the patience; or undefined once it is no rival any
	 * more, no reader wants one, or the judge closed. Whatever it asked of the route ends with
	 * it. Mirrors the Rust `Judge::judge`.
	 */
	async #watch(rival: Rival): Promise<"silent" | "quiet" | undefined> {
		const abort = new AbortController();
		const signal = abort.signal;
		const stop = this.#rivals.changed.subscribe(() => {
			if (!this.#rivals.holds(rival)) abort.abort();
		});
		const aborted = new Promise<void>((resolve) =>
			signal.addEventListener("abort", () => resolve(), { once: true }),
		);
		const silence = new Silence();
		const watches = new Map<Probe, Watch>();
		let from: broadcast.Consumer | undefined;
		void this.#rivals.request(rival, signal).then((answer) => {
			if (signal.aborted) return;
			from = answer;
			this.wake();
		});
		try {
			for (;;) {
				const woken = new Promise<void>((resolve) => {
					this.#wake = resolve;
				});
				if (signal.aborted || this.#closed || !this.#wanted() || !this.#rivals.holds(rival)) return undefined;
				const active = [...this.#probes].filter((probe) => probe.active());
				for (const [probe, watch] of watches) {
					if (active.includes(probe)) continue;
					watch.close();
					watches.delete(probe);
				}
				for (const probe of this.#heard.keys()) if (!active.includes(probe)) this.#unhear(probe);
				const at = now();
				// The judged identity's progress on any probe, before the rival's reports, restarts the window.
				let progress = false;
				for (const probe of active) {
					let seen = this.#heard.get(probe);
					if (!seen) {
						seen = new Seen(probe.copy());
						this.#heard.set(probe, seen);
					}
					if (seen.heard(probe.copy(), probe.owes())) progress = true;
				}
				if (progress) {
					silence.hear(at);
					this.#endSweep();
				}
				// A source that closed reports nothing until the rival moves on.
				const source = from?.closed.peek() === undefined ? from : undefined;
				let widest = Duration.ZERO;
				let ready = false;
				const before = silence.active;
				for (const probe of active) {
					const budget = probe.budget();
					widest = widest.max(budget);
					let watch = watches.get(probe);
					if (!watch && source) {
						let feed: Meta.Subscriber | undefined;
						try {
							feed = source.timestamps(probe.name).subscribe(live(budget));
						} catch {
							// A closing source has no feed: the track's watch reports nothing.
						}
						watch = new Watch(feed, budget, () => this.wake());
						watches.set(probe, watch);
					}
					if (watch?.poll(silence, budget, at)) ready = true;
				}
				if (progress || !silence.active.eq(before)) this.#doublings = 0;
				if (ready && silence.silent(at, widest)) {
					if (!this.#sweep) {
						const generation = ++this.#sweeps;
						this.#sweep = new Sweep(generation, active);
						for (const probe of active) probe.sweep(generation);
					} else {
						// A probe whose readers left is waited for no more, so its standby stops sweeping.
						for (const probe of this.#probes) {
							if (this.#sweep.asks(probe) && !active.includes(probe)) probe.sweep(0);
						}
						if (this.#sweep.done(active.map((probe): [Probe, number] => [probe, probe.swept()]))) {
							this.#endSweep();
							this.#rivals.demote(rival);
							return "silent";
						}
					}
				}
				const wait = patience(widest, this.#doublings);
				if (silence.quiet(at, wait)) return "quiet";
				// Backed off, the judged identity's return wakes the judge, so its patience comes back to
				// one budget at once rather than once the doubled one runs out.
				const copies = this.#doublings > 0 ? active.flatMap((probe) => probe.copy() ?? []) : [];
				const timer = new AbortController();
				await race([
					woken,
					aborted,
					this.#closedOnce.promise,
					sleepUntil(silence.deadline(wait), { signal: timer.signal }).catch(() => {}),
					...(source ? [source.closed] : []),
					...(copies.length > 0 ? [Signal.race(...copies.map((copy) => hooks.producerLargest(copy)))] : []),
				]);
				timer.abort();
			}
		} finally {
			stop();
			abort.abort();
			for (const watch of watches.values()) watch.close();
		}
	}
}
