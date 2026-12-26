/** Decode a canonical, padded base64 string into bytes. Throws on anything else, as moq-mux does. */
export function base64ToBytes(b64: string): Uint8Array {
	const raw = atob(b64);
	// `atob` also takes whitespace, missing padding, and stray trailing bits.
	if (btoa(raw) !== b64) throw new Error("base64 is not canonical");
	const bytes = new Uint8Array(raw.length);
	for (let i = 0; i < raw.length; i++) bytes[i] = raw.charCodeAt(i);
	return bytes;
}
