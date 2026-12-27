import { expect, test } from "bun:test";
import { extractJwt, redactUrl } from "./index.ts";

test("redactUrl keeps an IPv6 URL path and strips every credential component", () => {
	expect(redactUrl("https://user:pass@[::1]:8443/room?jwt=secret#fragment")).toBe("https://[::1]:8443/room");
});

test("extractJwt returns the first non-empty parameter", () => {
	expect(extractJwt("https://relay.example/room?jwt=&jwt=first&jwt=second")).toBe("first");
	expect(extractJwt("https://relay.example/room?auth=other")).toBeUndefined();
	expect(extractJwt("unix:///run/moq.sock?path=%2Froom%3Fjwt%3Dinner")).toBe("inner");
});

test("redacting a URL leaves the original usable for dialing", () => {
	const input = new URL("moqt://u:p@[::1]:4443/room%2Fname?auth=secret&%6awt=a%2Bb+c#private");
	const original = input.href;
	expect(redactUrl(input)).toBe("moqt://[::1]:4443/room%2Fname");
	expect(input.href).toBe(original);
	expect(extractJwt(input)).toBe("a+b c");
	expect(extractJwt("https://relay/?jwt=&jwt")).toBeUndefined();
	expect(extractJwt("unix:///run/moq.sock?jwt=outer")).toBeUndefined();
	for (const helper of [redactUrl, extractJwt]) {
		expect(() => helper("invalid?jwt=secret")).toThrow("Invalid URL");
	}
});
