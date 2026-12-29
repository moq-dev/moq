import { Unsupported } from "../auth.ts";
import { type AuthWire, decodePrefixes, encodePrefixes, type WireGrant, type WireReply } from "../auth_session.ts";
import type { WebTransportLike } from "../connection/transport.ts";
import { ProtocolViolation, peerEnded, SessionCode, SessionError, StreamCode, StreamError } from "../error.ts";
import type * as Path from "../path.ts";
import { type Reader, Stream, type Writer } from "../stream.ts";
import { decodeUtf8 } from "../util/utf8.ts";
import { closeViolation } from "./error.ts";
import * as Message from "./message.ts";
import { StreamId } from "./stream.ts";
import { hasAuth, type Version } from "./version.ts";

function guardAuth(version: Version) {
	if (!hasAuth(version)) throw new Error("auth not supported for this version");
}

/** Longest AUTH_ERROR reason, in bytes. */
const MAX_REASON = 8192;

/** The first message on an Auth Stream: the token the opener presents. Lite07+. */
export class AuthMessage {
	token: Uint8Array;

	constructor(token: Uint8Array) {
		this.token = token;
	}

	async #encode(w: Writer) {
		await w.u53(this.token.byteLength);
		if (this.token.byteLength > 0) await w.write(this.token);
	}

	static async #decode(r: Reader): Promise<AuthMessage> {
		const size = await r.u53();
		return new AuthMessage(await r.read(size));
	}

	async encode(w: Writer, version: Version): Promise<void> {
		guardAuth(version);
		return Message.encode(w, this.#encode.bind(this));
	}

	static async decode(r: Reader, version: Version): Promise<AuthMessage> {
		guardAuth(version);
		return Message.decode(r, AuthMessage.#decode);
	}
}

/** The grant a token earns, as the acceptor writes it. Encodes its own type. */
export class AuthOk {
	static id = 0;

	publish: Path.Prefixes;
	subscribe: Path.Prefixes;
	/** Milliseconds until the grant lapses, or undefined for never. */
	expires?: number;

	constructor(publish: Path.Prefixes, subscribe: Path.Prefixes, expires?: number) {
		this.publish = publish;
		this.subscribe = subscribe;
		this.expires = expires;
	}

	async #encode(w: Writer) {
		await encodePrefixes(w, this.publish);
		await encodePrefixes(w, this.subscribe);
		// 0 means never, so a lapsed grant rounds up to the smallest real expiry.
		const expires =
			this.expires === undefined ? 0 : Math.min(Math.max(Math.ceil(this.expires), 1), Number.MAX_SAFE_INTEGER);
		await w.u53(expires);
	}

	static async #decode(r: Reader): Promise<AuthOk> {
		const publish = await decodePrefixes(r);
		const subscribe = await decodePrefixes(r);
		const expires = await r.u53();
		return new AuthOk(publish, subscribe, expires === 0 ? undefined : expires);
	}

	async encode(w: Writer, version: Version): Promise<void> {
		guardAuth(version);
		return Message.encode(w, this.#encode.bind(this), { id: AuthOk.id });
	}

	static async decode(r: Reader, version: Version): Promise<AuthOk> {
		guardAuth(version);
		return Message.decode(r, async (body) => {
			try {
				return await AuthOk.#decode(body);
			} catch (cause) {
				throw new ProtocolViolation("malformed AUTH_OK", { cause });
			}
		});
	}
}

/** The acceptor refusing a token, or revoking it after an AUTH_OK. Encodes its own type. */
export class AuthError {
	static id = 1;

	/** A code from the session error registry. */
	code: number;
	reason: string;

	constructor(code: number, reason: string) {
		this.code = code;
		this.reason = reason;
	}

	/**
	 * Whether the code says the acceptor failed to decide (INTERNAL_ERROR, TOO_MANY_REQUESTS, or
	 * CONTROL_MESSAGE_TIMEOUT), so the presenter presents the token again after a backoff. Any
	 * other code is the acceptor's verdict.
	 */
	undecided(): boolean {
		return (
			this.code === SessionCode.Internal ||
			this.code === SessionCode.TooManyRequests ||
			this.code === SessionCode.Timeout
		);
	}

	async #encode(w: Writer) {
		if (new TextEncoder().encode(this.reason).byteLength > MAX_REASON) {
			throw new Error("AUTH_ERROR reason exceeds 8,192 bytes");
		}
		await w.u53(this.code);
		await w.string(this.reason);
	}

	static async #decode(r: Reader): Promise<AuthError> {
		const code = await r.u53();
		if (code > 0xffffffff) throw new ProtocolViolation("AUTH_ERROR code exceeds 32 bits");
		const size = await r.u62();
		if (size > BigInt(MAX_REASON)) {
			throw new ProtocolViolation("AUTH_ERROR reason exceeds 8,192 bytes");
		}
		const bytes = await r.read(Number(size));
		try {
			return new AuthError(code, decodeUtf8(bytes));
		} catch (cause) {
			throw new ProtocolViolation("invalid UTF-8 AUTH_ERROR reason", { cause });
		}
	}

	async encode(w: Writer, version: Version): Promise<void> {
		guardAuth(version);
		return Message.encode(w, this.#encode.bind(this), { id: AuthError.id });
	}

	static async decode(r: Reader, version: Version): Promise<AuthError> {
		guardAuth(version);
		return Message.decode(r, AuthError.#decode);
	}
}

/** A message the acceptor writes on the Auth Stream. */
export type AuthReply = AuthOk | AuthError;

/** Decode the next AUTH_OK or AUTH_ERROR, or undefined once the stream ends. */
export async function decodeAuthReplyMaybe(r: Reader, version: Version): Promise<AuthReply | undefined> {
	guardAuth(version);
	if (await r.done()) return undefined;
	const typ = await r.u53();
	switch (typ) {
		case AuthOk.id:
			return AuthOk.decode(r, version);
		case AuthError.id:
			return AuthError.decode(r, version);
		default:
			throw new ProtocolViolation(`unknown auth reply type: ${typ}`);
	}
}

/** The moq-lite binding of the token lifecycle: one Auth Stream per token. @internal */
export class LiteAuthWire implements AuthWire {
	#quic: WebTransportLike;
	#version: Version;

	constructor(quic: WebTransportLike, version: Version) {
		this.#quic = quic;
		this.#version = version;
	}

	async present(token: Uint8Array, signal: AbortSignal): Promise<Stream | undefined> {
		const stream = await Stream.tryOpen(this.#quic, { version: this.#version, signal });
		if (!stream) return undefined;
		// A withdrawal resets the stream: one that raced the admission before a byte went out,
		// one while the token waits for send credit.
		const abort = () => stream.abort(new StreamError(StreamCode.Cancel, { message: "cancel" }));
		if (signal.aborted) {
			abort();
			return undefined;
		}
		signal.addEventListener("abort", abort, { once: true });
		try {
			await stream.writer.u53(StreamId.Auth);
			await new AuthMessage(token).encode(stream.writer, this.#version);
		} catch (err) {
			if (signal.aborted) return undefined;
			throw err;
		} finally {
			signal.removeEventListener("abort", abort);
		}
		return signal.aborted ? undefined : stream;
	}

	gone(err: unknown): boolean {
		return peerEnded(this.#quic, err);
	}

	async read(stream: Stream): Promise<WireReply | undefined> {
		let reply: AuthReply | undefined;
		try {
			reply = await decodeAuthReplyMaybe(stream.reader, this.#version);
		} catch (err) {
			closeViolation(this.#quic, err);
			throw err;
		}
		if (!reply) return undefined;
		if (reply instanceof AuthOk) {
			return { grant: { publish: reply.publish, subscribe: reply.subscribe, expires: reply.expires } };
		}
		return {
			refused:
				reply.code === SessionCode.Unsupported
					? new Unsupported(reply.reason)
					: new SessionError(reply.code as SessionCode, { reason: reply.reason }),
			undecided: reply.undecided(),
		};
	}

	/** The stream type is already consumed by the dispatcher. */
	async accept(stream: Stream): Promise<Uint8Array> {
		const msg = await AuthMessage.decode(stream.reader, this.#version);
		return msg.token;
	}

	async withdrawn(stream: Stream): Promise<void> {
		if (!(await stream.reader.done())) throw new ProtocolViolation("additional message on an AUTH stream");
	}

	async grant(stream: Stream, grant: WireGrant): Promise<void> {
		await new AuthOk(grant.publish, grant.subscribe, grant.expires).encode(stream.writer, this.#version);
	}

	async refuse(stream: Stream, code: SessionCode, reason: string): Promise<void> {
		await new AuthError(code, reason).encode(stream.writer, this.#version);
	}

	/** Tell the presenter explicitly, including after an earlier grant. */
	async unsupported(stream: Stream, reason: string): Promise<void> {
		await new AuthError(SessionCode.Unsupported, reason).encode(stream.writer, this.#version);
		await stream.writer.close();
	}
}

/** @internal Wire values checked against the protocol registry. */
export { MAX_REASON };
