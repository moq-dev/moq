import { expect, test } from "bun:test";
import type { Session as Qmux } from "@moq/qmux";
import type { AcceptProps } from "./accept.ts";
import { type CertificateHash, type ConnectProps, certificateHash, type WebTransportProps } from "./connect.ts";
import type { WebTransportLike } from "./transport.ts";

test("a browser WebTransport and a qmux Session fit WebTransportLike without a cast", () => {
	// Compile-time checks; the interop clients pass a `@moq/web-transport` session.
	const dom = (quic: WebTransport): WebTransportLike => quic;
	const qmux = (quic: Qmux): WebTransportLike => quic;
	const connect = (transport: WebTransport): Pick<ConnectProps, "transport"> => ({ transport });
	const accept = (transport: Qmux): Pick<AcceptProps, "transport"> => ({ transport });
	// @ts-expect-error A WebSocket carries no streams of its own.
	const socket = (ws: WebSocket): WebTransportLike => ws;
	for (const check of [dom, qmux, connect, accept, socket]) expect(check).toBeFunction();
});

test("the inlined WebTransport options stay the DOM's own", () => {
	type Dom = Omit<WebTransportOptions, "protocols" | "serverCertificateHashes">;
	type Ours = Pick<WebTransportProps, keyof Dom>;
	const dial = (ours: Ours): Dom => ours;
	const take = (dom: Dom): Ours => dom;
	expect(dial).toBeFunction();
	expect(take).toBeFunction();
});

test("certificate bytes are the DOM's BufferSource, refusing shared memory", () => {
	const source = (bytes: BufferSource): CertificateHash => ({ value: bytes });
	// @ts-expect-error Certificate hashes always use SHA-256.
	const legacy = (value: string): CertificateHash => ({ value, algorithm: "sha-256" });
	const native = (bytes: Exclude<CertificateHash["value"], string>): BufferSource => bytes;
	// @ts-expect-error WebCrypto refuses a view over shared memory.
	const hash = (bytes: Uint8Array<SharedArrayBuffer>) => certificateHash(bytes);
	// @ts-expect-error Nor can one pin a certificate.
	const pin = (bytes: Uint8Array<SharedArrayBuffer>): WebTransportProps => ({ serverCertificate: bytes });
	for (const check of [source, legacy, native, hash, pin]) expect(check).toBeFunction();
});
