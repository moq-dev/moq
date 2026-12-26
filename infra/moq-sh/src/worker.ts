// Cloudflare Worker for moq.sh. Serves install.sh at every path, with the
// newest moq-cli and moq-relay releases baked in as its default versions.
import script from "../install.sh";

interface Env {
	MOQ_VERSION: string;
	RELAY_VERSION: string;
}

export default {
	async fetch(request: Request, env: Env): Promise<Response> {
		if (request.method !== "GET" && request.method !== "HEAD") {
			return new Response("Method Not Allowed", { status: 405 });
		}

		const versions = [env.MOQ_VERSION, env.RELAY_VERSION];
		if (!versions.every((version) => /^\d+\.\d+\.\d+$/.test(version ?? ""))) {
			return new Response("moq.sh was deployed without its release versions\n", { status: 500 });
		}

		// Browsers get the script too, so anyone can read what they pipe to sh.
		const body = script.replace("@MOQ_VERSION@", env.MOQ_VERSION).replace("@RELAY_VERSION@", env.RELAY_VERSION);
		return new Response(request.method === "HEAD" ? null : body, {
			headers: {
				"Content-Type": "text/plain; charset=utf-8",
				"Cache-Control": "public, max-age=300",
			},
		});
	},
};
