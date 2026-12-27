/** Parse absolute URLs without putting their credentials in a runtime's error message. */
function parse(input: string): URL {
	try {
		return new URL(input);
	} catch {
		throw new TypeError("Invalid URL");
	}
}

/** Strip userinfo, query and fragment. Only log the result if the path is safe to disclose. */
export function redactUrl(input: URL | string): string {
	const url = parse(typeof input === "string" ? input : input.href);
	url.username = "";
	url.password = "";
	url.search = "";
	url.hash = "";
	return url.href;
}

/** The first non-empty, form-decoded jwt on the request target, inside path for Unix sockets. */
export function extractJwt(input: URL | string): string | undefined {
	const url = typeof input === "string" ? parse(input) : input;
	let params = url.searchParams;
	if (url.protocol === "unix:") {
		const path = params.get("path") ?? "";
		const at = path.indexOf("?");
		if (at === -1) return;
		params = new URLSearchParams(path.slice(at));
	}
	return params.getAll("jwt").find((jwt) => jwt !== "");
}
