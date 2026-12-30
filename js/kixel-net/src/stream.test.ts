import { beforeEach, describe, expect, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import { CloseCode, LinkError, ResetCode, ResetError } from "./error.ts";
import { concat } from "./io.ts";
import type { LinkOptions } from "./link.ts";
import { linked, NOTHING, type Relay, reset, settle, varints } from "./relay.test-util.ts";
import { type Incoming, RefuseCode, Refused, Switch, type Tunnel } from "./stream.ts";
import { Decoder, decodeAnswer, decodeDial, Encoder, encodeAnswer, encodeDial, StreamType } from "./wire.ts";

beforeEach(() => {
	new Manual().install();
});

const text = (text: string) => new TextEncoder().encode(text);

/** Everything a tunnel says until it finishes. */
async function drain(readable: ReadableStream<Uint8Array>): Promise<string> {
	const chunks: Uint8Array[] = [];
	for await (const chunk of readable) chunks.push(chunk);
	return new TextDecoder().decode(concat(chunks));
}

async function say({ writable }: Tunnel, words: string): Promise<void> {
	const writer = writable.getWriter();
	await writer.write(text(words));
	await writer.close();
}

async function up(options: LinkOptions = {}, qmux?: string) {
	const stream = new Switch();
	const { link, relay } = await linked({ services: [stream], ...options }, undefined, qmux);
	return { stream, link, relay };
}

/** A tunnel the relay forwards, with the metadata of nobody in particular. */
function dialed(relay: Relay, path: string, { metadata = [1], rest = "", identity = "" } = {}) {
	const body = new Encoder().string(path).string(identity).bool(false).varint(0).string("echo");
	const dial = new Encoder().blob(body.bytes(Uint8Array.from(metadata)).finish()).finish();
	return relay.bi(concat([varints(0x10), dial, text(rest)]));
}

async function answer({ reader }: Awaited<ReturnType<typeof dialed>>): Promise<number | undefined | "accepted"> {
	const message = await reader.typed();
	if (!message) return undefined;
	return decodeAnswer(message.type, message.body).refused ?? "accepted";
}

describe("dialing", () => {
	test("sends the first flight before the relay is even heard of", async () => {
		const stream = new Switch();
		const { link, relay } = await linked({ services: [stream] }, false);
		const tunnel = stream.dial("a/b", { protocol: "echo", identity: "i" });
		await say(tunnel, "hello");
		const { reader, writer } = await relay.stream(0x10);
		const body = await reader.message();
		expect(body && decodeDial(body)).toEqual({
			path: "a/b",
			identity: "i",
			minted: false,
			node: false,
			protocol: "echo",
			metadata: "absent",
		});
		expect(await reader.chunk()).toEqual(text("hello"));
		expect(await reader.chunk()).toBeUndefined();
		await writer?.write(concat([encodeAnswer(), text("world")]));
		await writer?.close();
		await tunnel.accepted;
		expect(await drain(tunnel.readable)).toBe("world");
		expect(link.signal.aborted).toBe(false);
	});

	test("tells a refusal from a reset", async () => {
		const { stream, relay } = await up();
		for (const [sent, code] of [
			[RefuseCode.NoCapacity, RefuseCode.NoCapacity],
			[0x40, 0x40],
			[0x3f, RefuseCode.Refused],
		]) {
			const refused = stream.dial("a");
			const far = await relay.stream(0x10);
			await far.reader.message();
			await far.writer?.write(encodeAnswer(sent));
			await far.writer?.close();
			await expect(refused.accepted).rejects.toEqual(new Refused(code));
			await expect(drain(refused.readable)).rejects.toEqual(new Refused(code));
			await expect(say(refused, "x")).rejects.toEqual(new Refused(code));
			expect(await reset(far.reader.chunk())).toBe(ResetCode.Cancelled);
		}
		const cut = stream.dial("a");
		await (await relay.stream(0x10)).writer?.abort(Object.assign(new Error(), { streamErrorCode: 0x55 }));
		await expect(cut.accepted).rejects.toMatchObject({ name: "ResetError", code: 0x55 });
	});

	test("hangs up both ways when it stops reading before the answer", async () => {
		const { stream, relay, link } = await up();
		const tunnel = stream.dial("a");
		const far = await relay.stream(0x10);
		await far.reader.message();
		await tunnel.readable.cancel(new ResetError(0x44));
		expect(await reset(far.reader.chunk())).toBe(0x44);
		expect(await reset(far.writer?.closed as Promise<void>)).toBe(0x44);
		await expect(tunnel.accepted).rejects.toMatchObject({ code: 0x44 });
		// A narrowed grant cuts one the same way.
		const cut = stream.dial("a");
		await relay.stream(0x10);
		link.grant({ dial: [""] });
		await expect(cut.accepted).rejects.toMatchObject({ code: ResetCode.Unauthorized });
		await settle();
		expect(link.signal.aborted).toBe(false);
	});

	test("aborts a write the far end never reads", async () => {
		const { stream, relay } = await up();
		const tunnel = stream.dial("a");
		const far = await relay.stream(0x10);
		await far.reader.message();
		const writer = tunnel.writable.getWriter();
		const written = reset(writer.write(new Uint8Array(4 << 20)));
		await settle();
		await writer.abort(new ResetError(0x45)).catch(() => {});
		await written;
		const drained = (async () => {
			while (await far.reader.chunk());
		})();
		expect(await reset(drained)).toBe(0x45);
	});

	test("ends each direction on its own once accepted", async () => {
		const { stream, relay } = await up();
		const tunnel = stream.dial("a");
		const far = await relay.stream(0x10);
		await far.reader.message();
		await far.writer?.write(encodeAnswer());
		await tunnel.accepted;
		await tunnel.readable.cancel(new ResetError(0x44));
		expect(await reset(far.writer?.closed as Promise<void>)).toBe(0x44);
		await say(tunnel, "still here");
		expect(await far.reader.chunk()).toEqual(text("still here"));
	});

	test("keeps the DIAL readable through a reset, where the transport can", async () => {
		const { stream, relay } = await up();
		const tunnel = stream.dial("a");
		await settle();
		await tunnel.writable.abort(new ResetError(0x45));
		const far = await relay.stream(0x10);
		const body = await far.reader.message();
		expect(body && decodeDial(body).path).toBe("a");
		expect(await reset(far.reader.chunk())).toBe(0x45);
		// It gets its answer still.
		await far.writer?.write(encodeAnswer());
		await tunnel.accepted;
	});

	test("goes nowhere without a relay that may accept it", async () => {
		const { stream, link } = await up({ grant: { dial: [""], accept: ["a"] } });
		await expect(stream.dial("b").accepted).rejects.toEqual(new Refused(RefuseCode.Unroutable));
		link.close();
		await expect(stream.dial("a").accepted).rejects.toEqual(new Refused(RefuseCode.Unroutable));
		await expect(new Switch().dial("a").accepted).rejects.toEqual(new Refused(RefuseCode.Unroutable));
		expect(() => stream.dial("/a")).toThrow(TypeError);
		expect(() => stream.dial("a", { protocol: "x".repeat(257) })).toThrow(TypeError);
		expect(() => stream.dial("a", { identity: "x".repeat(257) })).toThrow(TypeError);
	});

	test("an answer cut short or unheard of closes the link", async () => {
		for (const nonsense of [varints(), varints(2, 0), varints(0)]) {
			const { stream, relay, link } = await up();
			const tunnel = stream.dial("a");
			const { writer } = await relay.stream(0x10);
			await writer?.write(nonsense);
			await writer?.close();
			await expect(tunnel.accepted).rejects.toBeInstanceOf(ResetError);
			expect(await link.closed).toMatchObject({ code: CloseCode.ProtocolViolation });
		}
	});
});

describe("accepting", () => {
	test("gives the tunnel, who dials, and the bytes behind the DIAL", async () => {
		const { stream, relay } = await up();
		const acceptor = stream.accept("a");
		const metadata = [2, 4, ...text("user"), 2, ...text("al")];
		const far = await dialed(relay, "a/b", { metadata, rest: "hello" });
		const incoming = (await acceptor.next()) as Incoming;
		expect(incoming).toMatchObject({ path: "a/b", prefix: "a", protocol: "echo" });
		expect(incoming.metadata).toEqual(new Map([["user", "al"]]));
		// The first flight may be read ahead of the answer, by the same stream.
		const reader = incoming.readable.getReader();
		expect((await reader.read()).value).toEqual(text("hello"));
		reader.releaseLock();
		const tunnel = incoming.accept();
		expect(() => incoming.refuse()).toThrow("answered already");
		expect(await answer(far)).toBe("accepted");
		await far.writer.write(text("more"));
		await far.writer.close();
		expect(await drain(tunnel.readable)).toBe("more");
		await say(tunnel, "bye");
		expect(await far.reader.chunk()).toEqual(text("bye"));
		expect(await far.reader.chunk()).toBeUndefined();
		expect(incoming.signal.aborted).toBe(false);
	});

	test("refuses with a code, and reads no more", async () => {
		const { stream, relay } = await up();
		const acceptor = stream.accept("a");
		const far = await dialed(relay, "a", { rest: "hello" });
		const incoming = await acceptor.next();
		incoming?.refuse(0x40);
		expect(await answer(far)).toBe(0x40);
		expect(await far.reader.chunk()).toBeUndefined();
		expect(await reset(far.writer.closed)).toBe(ResetCode.Cancelled);
		await expect(drain(incoming?.readable as Incoming["readable"])).rejects.toEqual(new Refused(0x40));
	});

	test("reaches whoever matches best", async () => {
		const { stream, relay } = await up();
		const heard: string[] = [];
		const take = (name: string, ...args: Parameters<Switch["accept"]>) => {
			void (async () => {
				for await (const incoming of stream.accept(...args)) {
					heard.push(name);
					incoming.accept();
				}
			})();
		};
		take("root", "", { identity: "root" });
		take("plain", "a");
		take("ranked", "a", { priority: 1, cost: 9n });
		take("cheap", "a/b", { cost: 1n });
		take("dear", "a/b", { cost: 2n });
		for (const [path, identity] of [["a/b/c"], ["a/c"], ["ab"], ["a/b/c", "root"]])
			expect(await answer(await dialed(relay, path, { identity }))).toBe("accepted");
		expect(heard).toEqual(["cheap", "ranked", "root", "root"]);
	});

	test("refuses what it may not or cannot take", async () => {
		const { stream, link, relay } = await up({ grant: { dial: ["a"] } });
		const acceptor = stream.accept("a/b", { identity: "i" });
		stream.accept("c");
		expect(await answer(await dialed(relay, "c"))).toBe(RefuseCode.Unauthorized);
		expect(await answer(await dialed(relay, "a"))).toBe(RefuseCode.Unroutable);
		expect(await answer(await dialed(relay, "a/b", { identity: "j" }))).toBe(RefuseCode.Unroutable);
		// Metadata cut short, and an entry without a key.
		for (const metadata of [[2], [2, 0, 0]])
			expect(await answer(await dialed(relay, "a/b", { metadata }))).toBe(RefuseCode.InvalidMetadata);
		const waiting = await dialed(relay, "a/b");
		await settle();
		acceptor.close();
		acceptor.close();
		expect(await answer(waiting)).toBe(RefuseCode.Unroutable);
		expect(await acceptor.next()).toBeUndefined();
		expect(await answer(await dialed(relay, "a/b"))).toBe(RefuseCode.Unroutable);
		expect(link.signal.aborted).toBe(false);
	});

	test("hears a dialer hang up before the answer", async () => {
		const { stream, relay } = await up();
		const acceptor = stream.accept("a");
		const taken = await dialed(relay, "a/1");
		const incoming = (await acceptor.next()) as Incoming;
		const waiting = await dialed(relay, "a/2");
		await settle();
		for (const { reader } of [taken, waiting]) reader.cancel(new Error("hang up"));
		await settle();
		expect(incoming.signal.aborted).toBe(true);
		await expect(drain(incoming.accept().readable)).rejects.toBeInstanceOf(ResetError);
		// The one nobody took is gone.
		await dialed(relay, "a/3");
		expect((await acceptor.next())?.path).toBe("a/3");
	});

	test("a DIAL cut short or malformed closes the link, and one reset does not", async () => {
		const { link, relay } = await up();
		const half = await relay.bi(varints(0x10, 9, 3));
		await half.writer.abort();
		expect(await reset(half.reader.chunk())).toBe(ResetCode.Cancelled);
		expect(link.signal.aborted).toBe(false);
		await (await relay.bi(varints(0x10, 9, 3))).writer.close();
		expect(await link.closed).toMatchObject({ code: CloseCode.ProtocolViolation });
	});
});

describe("grants and links that end", () => {
	for (const qmux of ["qmux-02", "qmux-01"]) {
		test(`cut both directions over ${qmux}`, async () => {
			const { stream, link, relay } = await up({}, qmux);
			const acceptor = stream.accept("a");
			const far = await dialed(relay, "a");
			const near = (await acceptor.next())?.accept() as Tunnel;
			expect(await answer(far)).toBe("accepted");
			// The application holds both locks, which does not keep the tunnel open.
			const [reading, writer] = [near.readable.getReader().read(), near.writable.getWriter()];
			const out = stream.dial("b");
			const other = await relay.stream(0x10);
			await other.reader.message();
			link.grant({ accept: ["b"], dial: ["b"] });
			for (const failed of [reading, writer.closed])
				await expect(failed).rejects.toMatchObject({ name: "ResetError", code: ResetCode.Unauthorized });
			expect(await reset(far.reader.chunk())).toBe(ResetCode.Unauthorized);
			expect(await reset(far.writer.closed)).toBe(ResetCode.Unauthorized);

			await other.writer?.write(encodeAnswer());
			await out.accepted;
			const pending = stream.dial("b/c");
			link.close();
			await expect(drain(out.readable)).rejects.toMatchObject({ code: ResetCode.SessionClosed });
			const ended = await pending.accepted.catch((err) => err);
			expect(ended).toMatchObject({ name: "ResetError", code: ResetCode.SessionClosed });
			expect(ended.cause).toBeInstanceOf(LinkError);
		});
	}

	test("cut what was dialed under a grant undone at once", async () => {
		const { stream, link } = await up({ grant: { accept: ["a"] } });
		link.grant({ accept: ["b"] });
		const tunnel = stream.dial("b");
		link.grant({ accept: ["a"] });
		await expect(tunnel.accepted).rejects.toMatchObject({ code: ResetCode.Unauthorized });
	});

	test("a switch carries what it accepts over to the next link", async () => {
		const first = await up();
		const acceptor = first.stream.accept("a");
		first.link.close();
		const { relay } = await linked({ services: [first.stream] });
		await relay.grant({ ...NOTHING, accept: [""] });
		const routes = await relay.stream(StreamType.Route);
		await routes.reader.bytes(2);
		await relay.routes(0x10, { type: "request", remove: [], add: [{ path: "", hidden: false }] });
		await settle();
		const told = await routes.reader.typed();
		expect(told?.type).toBe(6n);
		const claim = await routes.reader.typed();
		expect(claim?.type).toBe(0n);
		expect(claim?.body.path()).toBe("a");
		expect(claim?.body.string(256)).toBe(acceptor.identity);
		const far = await dialed(relay, "a");
		(await acceptor.next())?.accept();
		expect(await answer(far)).toBe("accepted");
	});
});

test("a dial is at most what the draft allows", () => {
	const path = `${"x".repeat(4095)}`;
	const encoded = encodeDial({ path, identity: "i".repeat(256), protocol: "p".repeat(256) });
	const body = new Decoder(encoded);
	body.varint();
	expect(decodeDial(body).path).toBe(path);
});
