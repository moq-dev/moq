import { base64url } from "jose";
import * as Json from "./json.ts";

/** Decode a compact JWT protected header with the same duplicate-key rules as claims JSON. */
export function protectedHeader(token: string): Record<string, unknown> {
	const parts = token.split(".");
	if (parts.length !== 3 || parts[0] === "") throw new Error("malformed JWT");
	let text: string;
	try {
		text = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(base64url.decode(parts[0]));
	} catch {
		throw new Error("malformed JWT header");
	}
	const value = Json.parse(text);
	if (typeof value !== "object" || value === null || Array.isArray(value))
		throw new Error("JWT header is not an object");
	if (Object.values(value).some((member) => typeof member === "symbol"))
		throw new Error("duplicate JWT header member");
	return value as Record<string, unknown>;
}
