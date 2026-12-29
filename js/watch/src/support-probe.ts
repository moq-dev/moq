import { Duration, type Instant, now, sleepUntil } from "@moq/clock";
import { type Effect, type Getter, Signal } from "@moq/signals";
import type { BroadcastReader } from "./broadcast.ts";
import type { Origin } from "./sync.ts";

/** The catalog snapshot a probe result came from: its broadcast, the origin it was read at, and its sequence. */
export type Tag = { broadcast?: BroadcastReader; origin?: Origin; snapshot?: number };

/** How a decoder answers whether it can play a rendition, and which config fields change that answer. */
export interface Probe<Config> {
	/** The codec spelling the decoder accepts, or undefined when unsupported. */
	accepted(config: Config): Promise<string | undefined>;
	/** A key equal for every config with the same decoder inputs. */
	key(config: Config): string;
}

// Keep probing alternatives even if one hangs, without handing a whole catalog to WebCodecs at once.
const CONCURRENCY = 4;

const WORKER_TIMEOUT = Duration.millis(200);
const RANKING_GRACE = Duration.millis(200);
// Coalesce WebCodecs replies across tasks without waiting for a hung worker.
const MENU_BATCH = Duration.millis(16);

type Startup = { kind: "waiting" } | { kind: "ranking"; deadline: Instant } | { kind: "published" };

type Entry =
	| { kind: "pending"; promise: Promise<string | undefined>; deadline: Instant }
	| { kind: "slow"; promise: Promise<string | undefined> }
	| { kind: "done"; codec: string | undefined };

/** Share one support check across all renditions with the same decoder inputs. */
export class SupportProbe<Config extends { codec: string; enabled?: boolean }> {
	readonly #kind: string;
	readonly #probe: Probe<Config>;

	readonly #pending = new Signal(false);
	/** Whether startup still needs a playable rendition. */
	readonly pending: Getter<boolean> = this.#pending;

	/** Supported renditions in catalog order, so ties never depend on probe completion order. */
	readonly available = new Signal<Record<string, Config>>({});

	/** The catalog snapshot `available` was published from, set with it. */
	readonly tag = new Signal<Tag>({});

	/** A `NotSupportedError` once no rendition of a non-empty catalog is supported. */
	readonly error = new Signal<Error | undefined>(undefined);

	readonly #cache = new Map<string, Entry>();
	#codecs = new Map<string, string>();
	#grace: Instant | undefined;

	constructor(kind: "audio" | "video", probe: Probe<Config>) {
		this.#kind = kind;
		this.#probe = probe;
	}

	/** The accepted spelling for a published rendition, leaving its catalog config untouched. */
	codec(name: string): string {
		const codec = this.#codecs.get(name);
		if (codec === undefined) throw new Error("missing codec for available rendition");
		return codec;
	}

	/** Rank enabled candidates with the same policy the source uses to select playback. */
	run(
		effect: Effect,
		renditions: Record<string, Config>,
		choose: (candidates: Record<string, Config>) => string | undefined,
		order: readonly string[] = Object.keys(renditions),
		tag: Tag = {},
	): void {
		this.error.set(undefined);
		const entries = Object.entries(renditions);
		const keys = Object.fromEntries(entries.map(([name, config]) => [name, this.#probe.key(config)]));
		const enabled = entries.filter(([, config]) => config.enabled !== false);
		const enabledKeys = new Set(enabled.map(([name]) => keys[name]));
		const unresolved = new Set(Object.values(keys));
		for (const [key, entry] of this.#cache) {
			if (!unresolved.has(key)) this.#cache.delete(key);
			else if (entry.kind === "done") unresolved.delete(key);
		}

		// Dispatch each key once. A fixed order is only a hint: conflicting video
		// limits can change the exact winner as unsupported candidates disappear.
		const supported = (key: string) => {
			const entry = this.#cache.get(key);
			return entry?.kind === "done" && entry.codec !== undefined;
		};
		const viable = () => enabled.filter(([name]) => unresolved.has(keys[name]) || supported(keys[name]));
		const first = choose(Object.fromEntries(viable()));
		const queue = new Map<string, Config>();
		const enqueue = (name: string) => {
			const key = keys[name];
			if (!this.#cache.has(key) && !queue.has(key)) queue.set(key, renditions[name]);
		};
		if (first !== undefined) enqueue(first);
		for (const name of order) if (renditions[name].enabled !== false) enqueue(name);
		for (const [name] of entries) enqueue(name);

		let waiting = 0;
		let playable = false;
		for (const key of enabledKeys) {
			if (unresolved.has(key)) waiting++;
			else if (supported(key)) playable = true;
		}
		let startup: Startup = { kind: "waiting" };
		effect.set(this.#pending, true, false);
		const publish = () => {
			if (waiting && startup.kind === "waiting") return;
			if (waiting && startup.kind === "ranking" && now().lt(startup.deadline)) {
				const candidates = viable();
				const winner = choose(Object.fromEntries(candidates));
				if (
					winner === undefined ||
					!supported(keys[winner]) ||
					choose(Object.fromEntries(candidates.filter(([name]) => supported(keys[name])))) !== winner
				)
					return;
			}
			startup = { kind: "published" };
			const codecs = new Map<string, string>();
			for (const [name] of entries) {
				const entry = this.#cache.get(keys[name]);
				if (entry?.kind === "done" && entry.codec !== undefined) codecs.set(name, entry.codec);
			}
			this.#codecs = codecs;
			this.available.set(Object.fromEntries(entries.filter(([name]) => codecs.has(name))));
			this.tag.set(tag);
			this.#pending.set(false);
			if (entries.length && !unresolved.size && !codecs.size) {
				console.warn(`[Source] no supported ${this.#kind} renditions found (${entries.length} checked)`);
				this.error.set(new DOMException(`no supported ${this.#kind} renditions`, "NotSupportedError"));
			}
		};
		const rank = (deadline: Instant) => {
			startup = { kind: "ranking", deadline };
			this.#grace = deadline;
			publish();
			if (this.#pending.peek())
				effect.timer(() => {
					if (startup.kind === "ranking") publish();
				}, deadline.since(now()));
		};
		// A changed decoder config needs a fresh chance even if a fallback is cached.
		// Metadata-only reruns keep the deadline of the same outstanding probes.
		const resume = first !== undefined && this.#cache.has(keys[first]) ? this.#grace : undefined;
		this.#grace = undefined;
		if (waiting && playable) rank(resume ?? now().saturatingAdd(RANKING_GRACE));
		else publish();
		let scheduled = false;

		// Capture this run's signal: a detached late verdict can arrive after the Effect reruns.
		const abort = effect.abort;
		const check = async (key: string, entry: Exclude<Entry, { kind: "done" }>) => {
			const timer = new AbortController();
			try {
				const codec =
					entry.kind === "slow"
						? await effect.race([entry.promise])
						: await effect.race([
								entry.promise,
								sleepUntil(entry.deadline, { signal: timer.signal }).then(() => false as const),
							]);
				if (abort.aborted) return;
				if (codec === false) {
					// Give the worker back immediately. A late verdict can still upgrade playback.
					const slow = { kind: "slow" as const, promise: entry.promise };
					this.#cache.set(key, slow);
					void check(key, slow);
					return;
				}
				this.#cache.set(key, { kind: "done", codec });
			} catch (err) {
				if (abort.aborted) return;
				this.#cache.delete(key);
				console.warn(`[Source] ${this.#kind} support probe failed; treating as unsupported`, err);
			} finally {
				timer.abort();
			}
			unresolved.delete(key);
			if (enabledKeys.has(key)) waiting--;
			if (!waiting) this.#grace = undefined;
			if (!unresolved.size || (!waiting && startup.kind !== "published")) publish();
			else if (startup.kind === "waiting") {
				if (enabledKeys.has(key) && supported(key)) rank(now().saturatingAdd(RANKING_GRACE));
			} else if (!scheduled) {
				scheduled = true;
				effect.timer(() => {
					scheduled = false;
					if (unresolved.size) publish();
				}, MENU_BATCH);
			}
		};

		// Resume in-flight checks first, keeping the original deadlines across catalog churn.
		const pending: { key: string; entry: Extract<Entry, { kind: "pending" }> }[] = [];
		for (const [key, entry] of this.#cache) {
			if (entry.kind === "slow") void check(key, entry);
			if (entry.kind === "pending") pending.push({ key, entry });
		}
		const jobs = queue.entries();
		const worker = async () => {
			const current = pending.pop();
			if (current) await check(current.key, current.entry);
			for (const [key, config] of jobs) {
				if (abort.aborted) return;
				const entry = {
					kind: "pending" as const,
					promise: this.#probe.accepted(config),
					deadline: now().saturatingAdd(WORKER_TIMEOUT),
				};
				this.#cache.set(key, entry);
				await check(key, entry);
			}
		};
		const workers = Math.min(CONCURRENCY, pending.length + queue.size);
		for (let i = 0; i < workers; i++) effect.spawn(worker);
	}
}
