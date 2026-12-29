import type { WebSocketProps, WebTransportProps } from "./connect.ts";

const FIREFOX = /Firefox\/(\d+)/;

/** Whether this browser is Firefox. @internal */
export function isFirefox(): boolean {
	return FIREFOX.test(globalThis.navigator?.userAgent ?? "");
}

/** Returns whether a browser user agent has a usable WebTransport implementation. */
export function isWebTransportUserAgentSupported(userAgent: string): boolean {
	// WebKit stalls long sessions (bugs.webkit.org/show_bug.cgi?id=319818).
	// iOS browsers use WebKit too, including iPadOS Safari's desktop user agent.
	const chromium = /(?:Chrome|Chromium|Edg|OPR)\//.test(userAgent);
	if (/AppleWebKit\//.test(userAgent) && !chromium) return false;
	if (/(?:iPhone|iPad|iPod)/.test(userAgent) || /Macintosh.*Mobile\//.test(userAgent)) return false;
	// Firefox fixed its two concurrent incoming stream limit in version 153.
	const firefox = FIREFOX.exec(userAgent)?.[1];
	return firefox === undefined || Number(firefox) >= 153;
}

function webSocketOnly(url: URL): boolean {
	return url.protocol === "ws:" || url.protocol === "wss:";
}

/** Reject an impossible dial before requesting credentials or starting either transport. @internal */
export function checkWebSocket(url: URL, options?: false | WebSocketProps): void {
	if (options === false && webSocketOnly(url)) {
		throw new TypeError(`WebSocket is disabled but required for ${url.protocol}// URLs`);
	}
}

/** Whether this dial can use WebTransport given the scheme, options and runtime. @internal */
export function webTransportDialedFor(url: URL, options?: false | WebTransportProps): boolean {
	return !webSocketOnly(url) && options !== false && isWebTransportSupported();
}

/** Returns whether this runtime can connect with WebTransport. */
export function isWebTransportSupported(): boolean {
	if (typeof globalThis.WebTransport === "undefined") return false;
	if (typeof navigator === "undefined") return true;
	return isWebTransportUserAgentSupported(navigator.userAgent);
}

/** Whether the page is hidden or the browser reports being offline. @internal */
export function hiddenOrOffline(): boolean {
	return Boolean(globalThis.document?.hidden) || globalThis.navigator?.onLine === false;
}
