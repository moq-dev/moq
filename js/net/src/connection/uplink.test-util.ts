import { Duration, type Instant } from "@moq/clock";
import { type Carried, type Delivery, Egress, type Sending } from "../egress.ts";

/** One {@link Uplink.step}. */
export const STEP = Duration.millis(10);

/** The wire bytes a media byte costs. */
const FRAMING = 1.07;

/** The media bytes in one packet. */
const PACKET = 1200;

/** How long a queue of `bytes` takes a link of `bps` to pass. */
export function holding(bytes: number, bps: number): Duration {
	return Duration.secs((bytes * FRAMING * 8) / bps);
}

interface Run {
	from: number;
	to: number;
}

/** A stream queued on an {@link Uplink}, which its peer acknowledges in order. */
export class Upload implements Sending {
	written = 0;
	head?: number;
	acknowledged = 0;
	/** Set once either end is done with it. */
	over?: "finishing" | "finished" | "reset";
	/** Runs the page still has to send, lost ones first. */
	readonly unsent: Run[] = [];
	/** Runs acknowledged past a lost one. */
	readonly #early = new Map<number, number>();
	readonly #egress: Egress;
	/** Which stream sends first: the highest. */
	readonly sendOrder: number;

	constructor(egress: Egress, rank: number, carried?: Carried) {
		this.#egress = egress;
		this.sendOrder = rank;
		egress.add(this, carried);
	}

	async delivered() {
		return this.acknowledged;
	}

	write(bytes: number) {
		// A fraction would leave a remainder too small to pass, which a step could never finish.
		if (!Number.isSafeInteger(bytes)) throw new RangeError(`a stream carries whole bytes, not ${bytes}`);
		this.unsent.push({ from: this.written, to: this.written + bytes });
		this.written += bytes;
	}

	finish() {
		if (!this.over) this.over = "finishing";
		this.#settle();
	}

	/** Drop what the page holds and never repair what the path loses. */
	reset() {
		if (this.over === "finished" || this.over === "reset") return;
		this.over = "reset";
		this.unsent.length = 0;
		this.#egress.drop(this);
	}

	acknowledge({ from, to }: Run) {
		if (this.over === "reset") return;
		this.#early.set(from, to);
		for (let next = this.#early.get(this.acknowledged); next !== undefined; ) {
			this.#early.delete(this.acknowledged);
			this.acknowledged = next;
			next = this.#early.get(next);
		}
		this.#settle();
	}

	#settle() {
		if (this.over !== "finishing" || this.acknowledged < this.written) return;
		this.over = "finished";
		this.#egress.finish(this);
	}
}

/** A run of a stream on the path, or its fate on the way back to the sender. */
interface Packet extends Run {
	stream: Upload;
}

/**
 * One session's uplink, byte by byte: a page that takes every write, a sender that never learns the link
 * shrank, a tail-drop bottleneck, and acknowledgements and losses learned a round trip later.
 */
export class Uplink {
	readonly egress = new Egress();
	readonly #streams = new Set<Upload>();
	readonly #path: Packet[] = [];
	readonly #returning: (Packet & { at: number; lost: boolean })[] = [];
	readonly #trip: Duration;
	readonly #estimate: number;
	/** How long the bottleneck queues at the link's rate before it drops. */
	readonly #buffer: Duration;
	#rtt: number;
	#steps = 0;

	constructor(props: { trip: Duration; estimate: number; buffer: Duration; rtt?: Duration }) {
		this.#trip = props.trip;
		this.#estimate = props.estimate;
		this.#buffer = props.buffer;
		this.#rtt = (props.rtt ?? props.trip).asSecs();
	}

	open(rank: number, carried?: Carried): Upload {
		const stream = new Upload(this.egress, rank, carried);
		this.#streams.add(stream);
		return stream;
	}

	/** Leave `bytes` of a stream nobody wants any more standing in the bottleneck. */
	strand(bytes: number) {
		const stream = this.open(0);
		this.#path.push({ stream, from: 0, to: bytes });
		stream.reset();
	}

	/** Pass one {@link STEP} over a link of `bps`. */
	step(bps: number) {
		const now = this.#steps++;
		const trip = Math.round(this.#trip.asSecs() / STEP.asSecs());
		const link = bps / FRAMING / 8;
		for (const packet of this.#returning.splice(0)) {
			if (packet.at > now) this.#returning.push(packet);
			else if (!packet.lost) packet.stream.acknowledge(packet);
			else if (packet.stream.over !== "reset") packet.stream.unsent.unshift(packet);
		}

		let queued = total(this.#path);
		// Twice what the empty path holds, as BBR's congestion window.
		const window = (2 * this.#trip.asSecs() * this.#estimate) / 8 - queued - total(this.#returning);
		let room = Math.min(window, (1.25 * this.#estimate * STEP.asSecs()) / 8);
		for (const stream of [...this.#streams].sort((a, b) => b.sendOrder - a.sendOrder)) {
			if (stream.over === "reset" || stream.over === "finished") this.#streams.delete(stream);
			for (let run = stream.unsent[0]; run && room >= 1; run = stream.unsent[0]) {
				const to = Math.min(run.to, run.from + PACKET, run.from + Math.floor(room));
				const packet = { stream, from: run.from, to };
				room -= to - run.from;
				if (to === run.to) stream.unsent.shift();
				else stream.unsent[0] = { from: to, to: run.to };
				if (queued + to - packet.from <= link * this.#buffer.asSecs()) {
					this.#path.push(packet);
					queued += to - packet.from;
				} else
					this.#returning.push({
						...packet,
						at: now + trip + Math.round(queued / link / STEP.asSecs()),
						lost: true,
					});
			}
		}

		let through = Math.floor(link * STEP.asSecs());
		for (let packet = this.#path[0]; packet && through > 0; packet = this.#path[0]) {
			const to = Math.min(packet.to, packet.from + through);
			through -= to - packet.from;
			this.#returning.push({ ...packet, to, at: now + trip, lost: false });
			if (to === packet.to) this.#path.shift();
			else packet.from = to;
		}
		this.#rtt += (this.#trip.asSecs() + total(this.#path) / link - this.#rtt) * 0.1;
	}

	/** What the transport reports now, as `Budget` reads it. */
	async reading(at: Instant): Promise<{ at: Instant; estimate: number; rtt: Duration; egress: Delivery }> {
		const egress = await this.egress.read();
		if (!egress) throw new Error("every stream reports what it delivered");
		return { at, estimate: this.#estimate, rtt: Duration.secs(this.#rtt), egress };
	}
}

function total(runs: readonly Run[]): number {
	return runs.reduce((sum, { from, to }) => sum + to - from, 0);
}
