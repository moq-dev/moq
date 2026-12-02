import { expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { watch } from "./liveness.ts";

/** A qmux session's probing surface, flipped by hand. */
class FakeProbing {
	stale = false;
	probes: boolean;
	#ready = Promise.withResolvers<void>();
	readonly ready = this.#ready.promise;
	#changed = Promise.withResolvers<void>();
	#closed = Promise.withResolvers<void>();
	readonly closed = this.#closed.promise;

	constructor(props: { ready?: boolean; probes?: boolean } = {}) {
		this.probes = props.probes ?? true;
		if (props.ready ?? true) this.params();
	}

	/** The peer's transport parameters arrive, settling `ready`. */
	params() {
		this.#ready.resolve();
	}

	staleChanged(): Promise<void> {
		return this.#changed.promise;
	}

	flip(stale: boolean) {
		this.stale = stale;
		this.#notify();
	}

	close() {
		this.#closed.resolve();
		this.#notify();
	}

	#notify() {
		const changed = this.#changed;
		this.#changed = Promise.withResolvers();
		changed.resolve();
	}
}

const turn = yieldNow;

async function watching(probing: FakeProbing) {
	const liveness = await watch(probing as unknown as WebTransport);
	if (!liveness) throw new Error("expected a liveness");
	return liveness;
}

test("liveness follows the transport's stale signal until it closes", async () => {
	const probing = new FakeProbing();
	const liveness = await watching(probing);
	expect(liveness.peek()).toBe("live");

	probing.flip(true);
	await turn();
	expect(liveness.peek()).toBe("stale");
	probing.flip(false);
	await turn();
	expect(liveness.peek()).toBe("live");

	probing.close();
	await turn();
	probing.flip(true);
	await turn();
	expect(liveness.peek()).toBe("live");
});

test("a session already stale starts stale", async () => {
	const probing = new FakeProbing();
	probing.stale = true;
	expect((await watching(probing)).peek()).toBe("stale");
});

test("liveness waits for the peer's parameters, which settle whether the session probes", async () => {
	const probing = new FakeProbing({ ready: false });
	let settled = false;
	const watched = watch(probing as unknown as WebTransport).then((liveness) => {
		settled = true;
		return liveness;
	});
	await turn();
	expect(settled).toBe(false);
	probing.params();
	expect((await watched)?.peek()).toBe("live");
});

test("a transport that cannot probe its peer has no liveness", async () => {
	const webtransport = { closed: new Promise(() => {}) } as unknown as WebTransport;
	expect(await watch(webtransport)).toBeUndefined();
	// qmux-00 has no QX_PING.
	expect(await watch(new FakeProbing({ probes: false }) as unknown as WebTransport)).toBeUndefined();
});
