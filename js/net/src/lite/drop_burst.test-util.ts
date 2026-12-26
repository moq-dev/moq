// A hand-played publisher dropping groups one by one inside a waiting reader's range, for the
// `drop_burst` tests and the `recover-drops` bench.

import { randomHop } from "../hop.ts";
import type { Run } from "../internal.ts";
import { createMockTransportPair } from "../mock.ts";
import * as Path from "../path.ts";
import { Front } from "../resume.ts";
import { Reader, Stream, Writer } from "../stream.ts";
import { withMax } from "../subscription.test-util.ts";
import { Timescale } from "../time.ts";
import type { Subscriber as TrackSubscriber } from "../track.ts";
import { Group as GroupMessage } from "./group.ts";
import { StreamId } from "./stream.ts";
import {
	encodeSubscribeResponse,
	Subscribe,
	SubscribeDrop,
	SubscribeEnd,
	type SubscribeResponse,
	SubscribeSkip,
	SubscribeStart,
	SubscribeUpdate,
	type WireRange,
} from "./subscribe.ts";
import { Subscriber } from "./subscriber.ts";
import { TrackInfo, Track as TrackMessage } from "./track.ts";
import { ALPN_07, Version } from "./version.ts";

const version = Version.DRAFT_07;

/** A recovery subscription the reader opened. */
export interface Recovery {
	id: bigint;
	/** The groups each of its ranges asks for. */
	runs: Run[];
	/** Answer its groups dropped, without ending it. */
	drop(): Promise<void>;
	/** Answer `runs` skipped, in one write, without ending it. */
	skip(runs: readonly Run[]): Promise<void>;
	/** Answer everything it asks of an expired history (see {@link expired}), in one write. */
	expire(): Promise<void>;
	/** Say it is done: nothing more is delivered. */
	finish(): void;
	/** Whether the reader still waits on it. */
	open: boolean;
}

/** The groups `ranges` ask for by key. */
function runsOf(ranges: readonly WireRange[]): Run[] {
	const runs: Run[] = [];
	for (const { start, end } of ranges) {
		const from = start?.absolute ?? start?.joined?.absolute;
		if (from !== undefined && end?.absolute !== undefined) runs.push({ start: from, end: end.absolute });
	}
	return runs;
}

/** Let everything the mock transport carries land. */
export async function settle(turns = 3): Promise<void> {
	for (let i = 0; i < turns; i++) await new Promise((resolve) => setImmediate(resolve));
}

/** Every other group of `[1, 2 * count)`, as a publisher drops them. */
export function alternating(count: number): Run[] {
	return Array.from({ length: count }, (_, i) => ({ start: BigInt(2 * i + 1), end: BigInt(2 * i + 2) }));
}

/** A reader of a finished lite-07 track of `groups` groups, from group 0 to `end` if given. */
export class DropBurst {
	readonly reader: TrackSubscriber;
	/** Every recovery subscription opened, in order. */
	readonly recoveries: Recovery[] = [];
	/** The most recovery subscriptions out at once. */
	peak = 0;
	/** Called as each recovery opens. */
	onRecovery?: (recovery: Recovery) => void;

	readonly #subscriber: Subscriber;
	readonly #front = new Front();
	readonly #groups: bigint;
	readonly #feed = Promise.withResolvers<{ id: bigint; writer: Writer }>();

	constructor(groups: bigint, end?: bigint) {
		this.#groups = groups;
		const pair = createMockTransportPair(ALPN_07);
		this.#subscriber = new Subscriber(pair.client, version, randomHop());
		this.#front.serve(this.#subscriber.consume(Path.from("room")));
		this.reader = this.#front.consumer
			.track("video")
			.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 0n, end }], order: "ascending" }));
		void this.#accept(pair.server);
	}

	/** How many recovery subscriptions are out. */
	get out(): number {
		return this.recoveries.filter((recovery) => recovery.open).length;
	}

	async #accept(quic: WebTransport): Promise<void> {
		let fed = false;
		for (;;) {
			const stream = await Stream.accept(quic, version);
			if (!stream) return;
			if ((await stream.reader.u53()) !== StreamId.Subscribe) {
				await TrackMessage.decode(stream.reader, version);
				await new TrackInfo({ timescale: Timescale.MILLI }).encode(stream.writer, version);
				stream.close();
				continue;
			}
			const ask = await Subscribe.decode(stream.reader, version);
			if (fed) this.#recovery(stream, ask);
			else {
				fed = true;
				void this.#serve(stream, ask);
			}
		}
	}

	async #serve(stream: Stream, ask: Subscribe): Promise<void> {
		const largest = { position: { group: this.#groups - 1n, frame: 0 }, ended: true };
		await respond(stream.writer, [{ start: new SubscribeStart({ id: 0n, start: 0n, largest }) }]);
		this.#feed.resolve({ id: ask.id, writer: stream.writer });
		while (!(await stream.reader.done().catch(() => true))) await SubscribeUpdate.decode(stream.reader, version);
		stream.writer.close();
	}

	#recovery(stream: Stream, ask: Subscribe): void {
		const runs = runsOf(ask.ranges ?? []);
		const starts = runs.map(
			(run, id): SubscribeResponse => ({
				start: new SubscribeStart({
					id: BigInt(id),
					start: run.start,
					largest: { position: { group: this.#groups - 1n, frame: 0 }, ended: true },
				}),
			}),
		);
		void respond(stream.writer, starts);
		const recovery: Recovery = {
			id: ask.id,
			runs,
			drop: () => respond(stream.writer, drops(runs)),
			skip: (runs) => respond(stream.writer, skips(runs)),
			expire: () =>
				respond(
					stream.writer,
					runs.flatMap(({ start, end }) => expired(start, end)),
				),
			finish: () => {
				recovery.open = false;
				stream.writer.close();
			},
			open: true,
		};
		// A cancelled recovery resets the publisher's side.
		void stream.writer.closed.catch(() => {}).then(() => (recovery.open = false));
		this.recoveries.push(recovery);
		this.peak = Math.max(this.peak, this.out);
		this.onRecovery?.(recovery);
	}

	/** Drop `runs` on the reader's subscription, in one write, once it is live. */
	async drop(runs: readonly Run[]): Promise<void> {
		await respond((await this.#feed.promise).writer, drops(runs));
	}

	/** Skip `runs` on the reader's subscription, in one write, once it is live. */
	async skip(runs: readonly Run[]): Promise<void> {
		await respond((await this.#feed.promise).writer, skips(runs));
	}

	/** Answer `[start, end)` as an expired history on the reader's subscription, in one write. */
	async expire(start: bigint, end: bigint): Promise<void> {
		await respond((await this.#feed.promise).writer, expired(start, end));
	}

	/** Declare the track's end on the reader's subscription. */
	async end(): Promise<void> {
		await respond((await this.#feed.promise).writer, [{ end: new SubscribeEnd(this.#groups) }]);
	}

	/** Deliver group `key`, of one frame, on `recovery` or the reader's own subscription. */
	async deliver(key: bigint, recovery?: Recovery): Promise<void> {
		const subscribe = recovery?.id ?? (await this.#feed.promise).id;
		let body!: ReadableStreamDefaultController<Uint8Array>;
		const readable = new ReadableStream<Uint8Array>({ start: (controller) => (body = controller) });
		const handled = this.#subscriber.runGroup(
			new GroupMessage({ subscribe, key }),
			new Reader(readable, undefined, version),
		);
		// One frame: its size plus one, then its payload.
		body.enqueue(new Uint8Array([2, "x".charCodeAt(0)]));
		body.close();
		await handled.catch(() => {});
	}

	close(): void {
		this.reader.close();
		this.#front.consumer.close();
		this.#subscriber.close();
	}
}

/** What a publisher says of `[start, end)` it no longer holds: each odd group dropped, each even one skipped. */
function expired(start: bigint, end: bigint): SubscribeResponse[] {
	return Array.from({ length: Number(end - start) }, (_, i) => {
		const run = [{ start: start + BigInt(i), end: start + BigInt(i) + 1n }];
		return (run[0].start % 2n === 0n ? skips(run) : drops(run))[0];
	});
}

function drops(runs: readonly Run[]): SubscribeResponse[] {
	return runs.map(({ start, end }) => ({ drop: new SubscribeDrop({ start, end }) }));
}

function skips(runs: readonly Run[]): SubscribeResponse[] {
	return runs.map(({ start, end }) => ({ skip: new SubscribeSkip({ start, end }) }));
}

/** Write `responses` whole, so the reader takes no turn per response. */
async function respond(writer: Writer, responses: readonly SubscribeResponse[]): Promise<void> {
	const encoded = await Writer.collect(version, async (w) => {
		for (const response of responses) await encodeSubscribeResponse(w, response, version);
	});
	await writer.write(encoded).catch(() => {});
}
