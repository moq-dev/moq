import { stylesheet } from "@moq/browser";
import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import type * as Moq from "@moq/net";
import { Derived, Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import type { VTTCue, VTTRegion } from "media-captions";
import { mediaOrder, nextMedia, resolving, subscribeDvr, subscribeMedia } from "../media.ts";
import type { Sync, Track } from "../sync.ts";
import type * as Cea608 from "./cea608/index.ts";
import { rendition } from "./cea608/model.ts";
import { DEFAULT_DELAY_MS, renderable, type Source } from "./source.ts";
import type { TranscriptOverlay } from "./transcript.ts";
import type * as Ttml from "./ttml.ts";

// Drop cues whose end is more than this far behind the playhead, to bound memory on a long stream.
const PRUNE_BEHIND = Duration.millis(30_000);

// The longest a cue shows. A `utf8` roll-up cue lingers this long when no later cue supersedes it,
// and a longer declared end is clamped to it, so every cue eventually falls behind the prune horizon.
const MAX_CUE = Duration.millis(30_000);

// A peer can leave groups unfinished. Keep enough readers for normal caption reordering while
// making the number of held Group.Consumer instances independent of the publisher's rate.
// Eight groups can be ordinary during a delayed seek. Keep a generous bound while never
// discarding the group currently being admitted before its first frame is read.
const MAX_OPEN_GROUPS = 64;

/**
 * The most cues, and separately clear marks, one track retains, evicting the earliest start first.
 *
 * The prune horizon keeps an honest stream far below this. It bounds a publisher whose timestamps
 * run ahead of the playhead, because the renderer rescans every retained cue on each animation frame
 * and rebuilds them all on each object. Exported for tests.
 *
 * @internal
 */
export const MAX_RETAINED = 1024;

// A playhead before every cue, which shows none.
const NEVER = -1;

// A CEA-608 screen showing nothing.
const BLANK: Cea608.Caption = { rows: [] };

// How far a VTT payload's own timing may sit from its frame timestamp before we call it a bug.
// Generous: this is catching a wrong clock, not measuring drift.
const SKEW_TOLERANCE = Duration.millis(1_000);

/**
 * The cue state for one selected track, accumulated as groups arrive.
 *
 * `clears` holds the timestamps of `utf8` clear frames. They outlive the cue they terminate because
 * groups are read concurrently and can complete out of order: a clear may land before the cue it is
 * meant to end, and has to still apply when that cue shows up.
 *
 * @internal
 */
export type CueStore = {
	cues: VTTCue[];
	clears: number[];
};

/**
 * Neutralize a plain-text `utf8` cue before the renderer splices it into `innerHTML`.
 *
 * [media-captions](https://github.com/vidstack/captions) decodes a fixed set of HTML entities in
 * cue text *after* tokenizing it, then concatenates the result into an HTML string and assigns that
 * to `innerHTML`. So `&amp;lt;img src=x onerror=…&amp;gt;` never presents a literal `<` for the
 * tokenizer to intercept, gets decoded once it is too late, and becomes a live element whose
 * `onerror` runs script in the page's origin.
 *
 * Escaping one level deeper than usual means that single decode pass lands on the ordinary escape,
 * so the text renders exactly as the publisher wrote it and no markup survives. `&amp;` becomes
 * `&amp;amp;amp;`, decodes to `&amp;amp;`, and displays as `&amp;`. Since no raw `<` is left, no tags
 * are built. `utf8` has no markup, so a literal `<b>` is text; WebVTT cues go through `parseVtt`.
 *
 * @internal
 */
export function sanitizeCue(text: string): string {
	return text
		.replaceAll("&", "&amp;amp;")
		.replaceAll("<", "&amp;lt;")
		.replaceAll(">", "&amp;gt;")
		.replaceAll('"', "&amp;quot;");
}

// Merge `incoming` into `stored`, both sorted by `key`, keeping the latest MAX_RETAINED. Sorting the
// payload once and merging in one pass keeps a payload of n entries O(n log n); a splice per entry
// would be quadratic.
function merge<T>(stored: T[], incoming: T[], key: (value: T) => number): T[] {
	const merged: T[] = [];
	let i = 0;
	// Not `toSorted`: Chrome and Edge 97-109 lack it, and `sort` is stable, so ties keep arrival order.
	for (const value of [...incoming].sort((a, b) => key(a) - key(b))) {
		while (i < stored.length && key(stored[i]) <= key(value)) merged.push(stored[i++]);
		merged.push(value);
	}
	while (i < stored.length) merged.push(stored[i++]);
	return merged.length > MAX_RETAINED ? merged.slice(-MAX_RETAINED) : merged;
}

/**
 * Add one payload's cues to the store, keeping it sorted by start time.
 *
 * Groups arrive in delivery order rather than start order, so a cue can legitimately land
 * before one that is already stored. Each end is clamped to `MAX_CUE` past its start, so a
 * declared end cannot hold a cue past the prune horizon. Exported for tests.
 *
 * @internal
 */
export function insertCues(store: CueStore, cues: VTTCue[]): void {
	for (const cue of cues) cue.endTime = Math.min(cue.endTime, cue.startTime + MAX_CUE.asSecs());
	store.cues = merge(store.cues, cues, (cue) => cue.startTime);
}

/**
 * The regions the retained cues draw into, so a region lives exactly as long as a cue using it.
 *
 * The parser only links a cue to a region declared in the same payload, so a region no retained cue
 * references can never be used again. Exported for tests.
 *
 * @internal
 */
export function cueRegions(cues: VTTCue[]): VTTRegion[] {
	const regions = new Map<string, VTTRegion>();
	for (const cue of cues) {
		if (cue.region) regions.set(cue.region.id, cue.region);
	}
	return [...regions.values()];
}

/**
 * Drop every cue that ended before `cutoff`, returning whether anything was removed.
 *
 * Scans the whole array rather than shifting off the front: cues are ordered by start time, not
 * end time, so one long-running early cue would otherwise stop the sweep and let every expired cue
 * behind it accumulate for the life of the stream. Exported for tests.
 *
 * @internal
 */
export function pruneCues(store: CueStore, cutoff: number): boolean {
	const { cues, clears } = store;

	// Clear marks age out on the same horizon; nothing arriving now can precede them.
	let keptClears = 0;
	for (const t of clears) {
		if (t >= cutoff) clears[keptClears++] = t;
	}
	clears.length = keptClears;

	let kept = 0;
	for (const cue of cues) {
		if (cue.endTime >= cutoff) cues[kept++] = cue;
	}
	if (kept === cues.length) return false;
	cues.length = kept;
	return true;
}

/**
 * Clamp a `utf8` roll-up cue against its neighbours, so exactly one caption shows at a time.
 *
 * A roll-up cue has no real end: it runs until the next one starts. Both neighbours are checked
 * because the following cue may already have arrived out of order. Exported for tests.
 *
 * @internal
 */
export function rollUp(store: CueStore, cue: VTTCue): void {
	const { cues, clears } = store;
	const i = cues.indexOf(cue);
	// Evicted on arrival: it starts before everything a full store retains.
	if (i < 0) return;
	const prev = i > 0 ? cues[i - 1] : undefined;
	if (prev && prev.endTime > cue.startTime) prev.endTime = cue.startTime;

	const next = cues[i + 1];
	if (next && cue.endTime > next.startTime) cue.endTime = next.startTime;

	// A clear that already arrived ends this cue, even though the cue is the later delivery.
	const clear = clears.find((t) => t > cue.startTime);
	if (clear !== undefined && cue.endTime > clear) cue.endTime = clear;
}

/**
 * End whichever roll-up cue is showing at `time`, adding nothing. Returns whether a retained cue
 * changed.
 *
 * An empty `utf8` payload clears the caption rather than displaying an empty one, so the clear is
 * a scheduled event in its own right. Exported for tests.
 *
 * @internal
 */
export function clearCue(store: CueStore, time: number): boolean {
	// Remember it first: the cue this clear terminates may not have arrived yet.
	if (!store.clears.includes(time)) store.clears = merge(store.clears, [time], (t) => t);

	const { cues } = store;
	for (let i = cues.length - 1; i >= 0; i--) {
		const cue = cues[i];
		if (cue.startTime > time) continue;
		if (cue.endTime > time) {
			cue.endTime = time;
			return true;
		}
		return false;
	}
	return false;
}

/** What one track has already warned about, so each warning shows once per track. @internal */
export type TtmlWarned = { skew: boolean; refused: boolean };

/**
 * Decode one `ttml` frame into the store: refuse a document outside the subset, warning once per
 * track; warn once when its body sits far from its frame timestamp; and add its cues. Returns
 * whether any cues were added. The caller passes the decoder, which loads only once a `ttml` track
 * is selected. Exported for tests.
 *
 * @internal
 */
export function ingestTtml(
	store: CueStore,
	text: string,
	frame: Duration,
	warned: TtmlWarned,
	decode: typeof Ttml.document,
): boolean {
	let doc: Ttml.Document;
	try {
		doc = decode(text);
	} catch (err) {
		if (!warned.refused) console.warn("captions: refused a TTML document", err);
		warned.refused = true;
		return false;
	}
	// As for vtt: a body away from its frame means the publisher's times are on another clock.
	if (!warned.skew && doc.start && doc.start.absDiff(frame).gt(SKEW_TOLERANCE)) {
		warned.skew = true;
		console.warn(
			`captions: TTML body begins ${(doc.start.asSecs() - frame.asSecs()).toFixed(3)}s off its frame timestamp; ` +
				"the document must carry absolute times on the media clock",
		);
	}
	if (doc.cues.length === 0) return false;
	// The renderer finds DOM nodes by id but deduplicates positioned regions by identity.
	// Reuse the same object while any retained cue draws into this geometry.
	const regions = new Map(cueRegions(store.cues).map((region) => [region.id, region]));
	for (const cue of doc.cues) {
		if (!cue.region) continue;
		cue.region = regions.get(cue.region.id) ?? cue.region;
		regions.set(cue.region.id, cue.region);
	}
	insertCues(store, doc.cues);
	return true;
}

/** Signals the renderer reads. */
export type RendererInput = {
	/**
	 * The overlay element captions are drawn into. Owned by the caller (e.g. the <moq-watch> element),
	 * which positions it over the video canvas.
	 */
	container: Getter<HTMLElement | undefined>;

	/** Whether to subscribe and render. Defaults to true; the parent may gate this (e.g. on connection). */
	enabled: Getter<boolean>;
};

/** Constructor properties for {@link Renderer}. */
export type RendererProps = Inputs<RendererInput> & {
	/** Caption rendition selector. */
	source: Source;
	/** Shared playback clock. */
	sync: Sync;
};

/**
 * Subscribes to the selected caption track, parses each cue, and renders it into an overlay element.
 * WebVTT, TTML and UTF-8 cues render via [media-captions](https://github.com/vidstack/captions); transcript
 * revisions render as plain DOM text via `TranscriptOverlay`.
 *
 * There is no WebCodecs decoder for text, so this parses cue payloads directly. Cues are scheduled
 * against the shared {@link Sync} clock (not wall time) so they line up with the audio/video frames.
 * A caption-only broadcast (no audio/video to anchor the clock) follows the shared timeline
 * when linked, and otherwise shows nothing until media arrives.
 *
 * A `cea608` track is decoded byte pair by byte pair instead, and drawn on its own 15 x 32 grid of DOM
 * text nodes.
 */
export class Renderer {
	/** The source picking the caption track. */
	readonly source: Source;
	/** The clock that schedules each cue. */
	readonly sync: Sync;
	/** The wired inputs, read-only. */
	readonly in: Readonlys<RendererInput>;

	#signals = new Effect();

	// The captions' hold on the clock: the selected rendition's catalog jitter and delay, so cues
	// from a rendition batched in fragments or trailing the others still arrive in time.
	readonly #clock: Track;
	readonly #selection: Getter<
		| (Pick<Catalog.TextConfig, "broadcast" | "track" | "format" | "container"> & { channel?: Cea608.Channel })
		| undefined
	>;

	// Whether the clock-skew warning has already fired for the current track, so a misconfigured
	// publisher costs one line instead of one per cue.
	#skewWarned = false;
	#ttmlWarned: TtmlWarned = { skew: false, refused: false };

	constructor(props: RendererProps) {
		this.source = props.source;
		this.sync = props.sync;
		this.in = {
			container: getter(props?.container),
			enabled: getter(props?.enabled ?? true),
		};

		const target = this.#signals.computed((effect) => {
			// Captions with nowhere to render hold nothing.
			if (!effect.get(this.in.enabled) || !effect.get(this.in.container)) return undefined;
			const config = effect.get(this.source.out.config);
			if (!config || !renderable(config)) return undefined;
			const { delay, jitter } = config;
			if (delay === undefined && jitter === undefined) return undefined;
			return { network: Duration.millis(jitter ?? 0), extra: Duration.millis(delay ?? 0) };
		});
		this.#clock = this.sync.track({ target, fixed: true });
		this.#signals.cleanup(() => this.#clock.close());

		// Catalog updates to language, jitter or delay keep the subscription and its original arrival times.
		this.#selection = this.#signals.computed((effect) => {
			const config = effect.get(this.source.out.config);
			if (!config || !renderable(config)) return undefined;
			const { broadcast, track, format, container } = config;
			// A `cea608` track decodes the channel it names, which a catalog update may change.
			const channel = format === "cea608" ? rendition(config) : undefined;
			return { broadcast, track, format, container, channel };
		});
		this.#signals.run(this.#run.bind(this));
	}

	#run(effect: Effect): void {
		const values = effect.getAll([
			this.in.enabled,
			this.in.container,
			this.source.out.track,
			this.#selection,
			this.source.in.broadcast,
		]);
		if (!values) return;
		const [_enabled, container, track, config, broadcast] = values;
		if (resolving(effect, this.sync, broadcast, this.source.from, this.source.origin)) return;

		// Honor a per-rendition `broadcast` override: subscribe on the resolved source broadcast.
		const active = broadcast.relativeBroadcast(effect, config.broadcast);
		if (!active) return;

		// A new track gets its own chance to complain about its clock.
		this.#skewWarned = false;
		this.#ttmlWarned = { skew: false, refused: false };

		// Pick the frame container.
		let format: Container.Format;
		if (config.container.kind === "legacy") {
			format = new Container.Legacy.Format("data");
		} else if (config.container.kind === "loc") {
			format = new Container.Loc.Format();
		} else if (config.container.kind === "raw") {
			format = new Container.Raw.Format("data");
		} else if (config.container.kind === "cts") {
			format = new Container.Cts.Format("data");
		} else {
			// `renderable` refused it: reading another container as one of these renders garbage.
			return;
		}

		const dvr = effect.get(this.sync.mode) === "dvr";
		// A seek reads the captions again from its origin.
		if (dvr) effect.get(this.sync.origin);
		const props = { broadcast: active, track: Catalog.track(config, track), priority: Catalog.PRIORITY.text };
		// Recognition can trail live audio. Widen only how late a cue may be, keeping where the
		// captions start and the shared playout clock at the media delay.
		const delay = new Derived([this.sync.out.maxDelay, this.source.out.config], (min, current) => {
			if (dvr || current?.format !== "transcript") return { min, max: min };
			return { min, max: min.max(Duration.millis(current.delay ?? DEFAULT_DELAY_MS)) };
		});
		const order = new Derived([this.sync.out.buffered], mediaOrder);
		// A late transcript is within its tolerance as the captions join too.
		const reach = new Derived([delay, this.sync.out.budget], ({ max }, budget) => ({
			min: max,
			max: max.max(budget),
		}));
		const place = new Signal<Container.Place | undefined>(undefined);
		const consume = (sub: Moq.Track.Subscriber, refill: Container.ConsumerProps["refill"]) => {
			const consumer = new Container.Consumer(sub, { format, delay, refill });
			effect.cleanup(() => consumer.close());
			effect.run((inner) => place.set(inner.get(consumer.place)));
			return consumer;
		};
		const subscribe = async () => {
			if (dvr) return subscribeDvr(effect, this.sync, props);
			return { sub: subscribeMedia(effect, { ...props, place, delay: reach, order }), refill: undefined };
		};

		if (config.format === "cea608") {
			effect.spawn(async () => {
				// Each format's decoder and renderer load only once a track selects it.
				const { Feed, Grid } = await import("./cea608/index.ts");
				if (effect.abort.aborted) return;
				const { sub, refill } = await subscribe();
				if (!sub || effect.abort.aborted) return;
				const consumer = consume(sub, refill);
				this.#runCea608(effect, container, new Feed(config.channel), Grid, consumer);
			});
			return;
		}

		// Each track warns of a decode failure once, not once per group.
		let decodeWarned = false;
		let revisionWarned = false;

		const abort = effect.abort;
		effect.spawn(async () => {
			// A fresh overlay per selection, so cleanup is just removing it.
			const ownerDocument = container.ownerDocument ?? globalThis.document;
			if (!ownerDocument) return;
			const host = ownerDocument.createElement("div");
			host.style.position = "absolute";
			host.style.inset = "0";
			host.style.pointerEvents = "none";
			container.appendChild(host);
			effect.cleanup(() => host.remove());

			let transcript: TranscriptOverlay | undefined;
			let renderer: import("media-captions").CaptionsRenderer | undefined;
			let adoptCaptionStyles: (() => void) | undefined;
			if (config.format === "transcript") {
				host.style.cssText += ";display:flex;flex-direction:column;justify-content:flex-end;padding-bottom:5%";
				const { TranscriptOverlay } = await import("./transcript.ts");
				if (abort.aborted) return;
				transcript = new TranscriptOverlay(host, MAX_RETAINED);
			} else {
				const { CaptionsRenderer, OVERLAY_CSS } = await import("./captions.ts");
				if (abort.aborted) return;
				// Keep the sheet with the captions even when the container starts detached or moves.
				let styledDocument: Document | undefined;
				const captionRoot = host.attachShadow({ mode: "open" });
				adoptCaptionStyles = () => {
					const currentDocument = host.ownerDocument ?? ownerDocument;
					if (styledDocument === currentDocument) return;
					const sheet = stylesheet(currentDocument, OVERLAY_CSS);
					if (sheet) captionRoot.adoptedStyleSheets = [sheet];
					styledDocument = currentDocument;
				};
				adoptCaptionStyles();
				const overlay = captionRoot.appendChild(ownerDocument.createElement("div"));
				if (config.format === "ttml") overlay.className = "moq-ttml";
				renderer = new CaptionsRenderer(overlay);
				effect.cleanup(() => renderer?.destroy());
			}

			const { sub, refill } = await subscribe();
			if (!sub || abort.aborted) return;
			const store: CueStore = { cues: [], clears: [] };
			// A group task can finish after teardown destroyed the renderer, so it must not touch it then.
			const commit = () => {
				if (abort.aborted) return;
				renderer?.changeTrack({ cues: store.cues, regions: cueRegions(store.cues) });
			};

			// Drive the caption clock off the shared media clock so cues line up with audio/video, and
			// prune cues that have scrolled well past the playhead. Reschedules itself each frame.
			const tick = () => {
				adoptCaptionStyles?.();
				const now = this.sync.now();
				if (now !== undefined) {
					// Cues keep their own times, so one crossing the window's bound shows only inside it.
					if (renderer) renderer.currentTime = this.#shows(now) ? now.asSecs() : NEVER;
					if (this.#ended(now)) transcript?.clear();
					else transcript?.render(now.asSecs());

					if (pruneCues(store, now.asSecs() - PRUNE_BEHIND.asSecs())) commit();
				}
				effect.animate(tick);
			};
			effect.animate(tick);

			// Accept groups and read each in its own task, like `Container.Consumer` does for media. A
			// group whose stream stalls then delays only its own cue instead of every later one.
			effect.spawn(async () => {
				let opened = false;
				type OpenGroup = {
					start: bigint;
					close: () => void;
				};
				const groups = new Set<OpenGroup>();
				effect.cleanup(() => {
					for (const group of groups) group.close();
					groups.clear();
				});
				for (;;) {
					const group = await sub.recvGroup().catch((error) => {
						console.debug(`captions: group read ended for ${track}`, error);
						return undefined;
					});
					if (!group) {
						if (!refill || sub.closed.peek() instanceof Error || !(await refill.next(opened))) break;
						continue;
					}
					while (groups.size >= MAX_OPEN_GROUPS && !abort.aborted) {
						// A stalled group must not block every later cue. Close the oldest reader and
						// keep accepting groups so a peer-controlled stream cannot create HOL blocking.
						// Keep the incoming group: it has not had a chance to read its first frame yet.
						let oldest: OpenGroup | undefined;
						for (const candidate of groups) {
							if (!oldest || candidate.start < oldest.start) oldest = candidate;
						}
						if (!oldest) break;
						oldest.close();
						groups.delete(oldest);
					}
					if (abort.aborted) {
						group.close();
						break;
					}
					if (groups.size >= MAX_OPEN_GROUPS) continue;
					if (!opened) refill?.open(group.start);
					opened = true;

					const entry: OpenGroup = { start: group.start, close: () => group.close() };
					groups.add(entry);
					effect.spawn(async () => {
						try {
							for (;;) {
								// A stream error is the group ending, as routine as a clean end.
								const frame = await group.readFrame().catch(() => undefined);
								if (!frame) break;
								// A decode failure is the track's framing, such as a raw or cts track without a
								// timescale, so it drops the group and says so once rather than passing for an end.
								let samples: Container.Frame[];
								try {
									samples = format.decode(frame.payload, frame.timestamp);
								} catch (err) {
									if (!decodeWarned) console.warn(`captions: failed to decode track ${track}`, err);
									decodeWarned = true;
									break;
								}
								let changed = false;
								for (const sample of samples) {
									if (this.#ended(sample.timestamp)) continue;
									if (!transcript) {
										if (await this.#ingest(config.format, sample, store)) changed = true;
										continue;
									}
									// Words spoken before the window opens are not its own.
									if (!this.#shows(sample.timestamp)) continue;
									try {
										transcript.ingest(
											group.start,
											sample.payload,
											sample.timestamp.asSecs(),
											this.sync.now()?.asSecs(),
											this.source.out.config.peek()?.delay,
										);
									} catch (err) {
										if (!revisionWarned)
											console.warn(`captions: invalid transcript on ${track}`, err);
										revisionWarned = true;
									}
								}
								// Draw each object's cues as it arrives: a group may hold many objects, and
								// waiting for its end would show them up to a group late. Skip no-op updates
								// so empty or refused payloads never trigger redundant track rebuilds.
								if (changed) commit();
							}
						} finally {
							group.close();
							groups.delete(entry);
						}
					});
				}
			});
		});
	}

	// Decode a `cea608` track. Its pairs are stateful across frames and groups, so groups are read one
	// at a time in sequence order, and the decoder starts over wherever the stream may have lost some:
	// a gap, which includes a group that ended in error, or a declared end.
	#runCea608(
		effect: Effect,
		container: HTMLElement,
		feed: Cea608.Feed,
		Grid: typeof Cea608.Grid,
		consumer: Container.Consumer,
	): void {
		const grid = Grid.create();
		container.appendChild(grid);
		effect.cleanup(() => grid.remove());

		let shown: Cea608.Caption | undefined;
		const tick = () => {
			const at = this.sync.now();
			if (at !== undefined) {
				const caption = this.#shows(at) ? feed.timeline.at(at.asSecs()) : BLANK;
				if (caption !== shown) Grid.fill(grid, caption);
				shown = caption;
			}
			effect.animate(tick);
		};
		effect.animate(tick);

		// The container consumer reads the groups in sequence order and reports what it gave up as a gap.
		effect.spawn(async () => {
			let finished = false;
			try {
				for (;;) {
					const next = await nextMedia(consumer, effect.abort);
					if (!next) break;
					if (next.kind === "finish") {
						finished = true;
						break;
					}
					// A gap, or the publisher declaring its media stopped: what follows starts from no state.
					// The screen clears where the next frame lands, so what was decoded before still shows
					// until then.
					if (next.kind === "gap" || next.kind === "end") feed.break();
					else feed.frame(next.frame.timestamp.asSecs(), next.frame.payload);
				}
			} finally {
				if (!effect.abort.aborted) {
					// The catalog says where the finished track ends, but may say so after the finish arrives.
					// Until then it ends where the other media had reached, which can be behind the captions
					// queued ahead of it (the text track has the highest priority), so those still show. A
					// subscription that ended or failed takes the caption down at once.
					if (finished) {
						const reached = this.sync.out.timestamp.peek()?.asSecs() ?? 0;
						effect.run((inner) => {
							const config = inner.get(this.source.out.config);
							const end = Catalog.micros(config?.end, config?.timescale);
							if (end === undefined) feed.finish(reached, true);
							else feed.finish(Duration.micros(end).asSecs());
						});
					} else {
						feed.end(this.sync.now()?.asSecs() ?? 0);
						// Even while the clock is unanchored (paused or reset), when `tick` paints nothing.
						shown = BLANK;
						Grid.fill(grid, shown);
					}
				}
			}
		});
	}

	// Whether the selected rendition's presentation window covers `at`. Its end can tighten at any time.
	#shows(at: Duration): boolean {
		const config = this.source.out.config.peek();
		return !config || Catalog.contains(config, { value: at.asMicros(), timescale: 1_000_000 });
	}

	// Whether the selected rendition's presentation window closed by `at`.
	#ended(at: Duration): boolean {
		const config = this.source.out.config.peek();
		const end = Catalog.micros(config?.end, config?.timescale);
		return end !== undefined && at.asMicros() >= end;
	}

	// Parse one cue payload into the cue/region store, returning whether the store changed. The
	// frame timestamp is the authoritative cue start on the media clock; a VTT or TTML payload also
	// carries its own absolute timing.
	async #ingest(format: string, sample: Container.Frame, store: CueStore): Promise<boolean> {
		if (format === "ttml") {
			if (sample.payload.byteLength === 0) return false;
			const { document, MAX_LENGTH } = await import("./ttml.ts");
			if (sample.payload.byteLength > MAX_LENGTH) {
				if (!this.#ttmlWarned.refused) {
					console.warn(
						"captions: refused a TTML document",
						new Error(`TTML document exceeds ${MAX_LENGTH} bytes`),
					);
				}
				this.#ttmlWarned.refused = true;
				return false;
			}
			const text = new TextDecoder().decode(sample.payload);
			return ingestTtml(store, text, sample.timestamp, this.#ttmlWarned, document);
		}

		const { VTTCue, parseVtt } = await import("./captions.ts");
		const text = new TextDecoder().decode(sample.payload);
		const start = sample.timestamp.asSecs();

		if (format === "utf8") {
			// An empty payload clears the caption (per the hang draft) rather than showing nothing,
			// so it still has to be scheduled: it just ends the current cue instead of adding one.
			if (text.length === 0) return clearCue(store, start);

			const cue = new VTTCue(start, start + MAX_CUE.asSecs(), sanitizeCue(text));
			insertCues(store, [cue]);
			rollUp(store, cue);
			return true;
		}

		if (text.length === 0) return false;

		// vtt: a self-contained WEBVTT segment. `strict: false` (the default) tolerates a missing header.
		let cues: VTTCue[];
		try {
			cues = await parseVtt(text);
		} catch (err) {
			console.warn("captions: failed to parse VTT cue", err);
			return false;
		}
		if (cues.length === 0) return false;

		// The spec requires the payload's timing to be absolute on the same clock as the frame
		// timestamp. A publisher emitting segment-relative times (the usual WebVTT-in-fMP4 habit)
		// would otherwise place every cue silently wrong, so say so once rather than never.
		const first = cues.at(0);
		if (!this.#skewWarned && first && Math.abs(first.startTime - start) > SKEW_TOLERANCE.asSecs()) {
			this.#skewWarned = true;
			console.warn(
				`captions: cue timing is ${(first.startTime - start).toFixed(3)}s off its frame timestamp; ` +
					"the payload must carry absolute times on the media clock",
			);
		}

		insertCues(store, cues);
		return true;
	}

	/** Stop and release everything this holds. */
	close(): void {
		this.#signals.close();
	}
}
