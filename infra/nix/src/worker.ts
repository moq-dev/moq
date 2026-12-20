// Cloudflare Worker for nix.moq.dev, the project's Nix binary cache. Serves two
// private Backblaze B2 buckets as one cache, written by `just infra nix push`
// through `nix copy`:
//
//   nix-moq-dev      released packages, kept forever
//   nix-ci-moq-dev   CI dev shells, expired by a lifecycle rule
//
//   /nix-cache-info             cache metadata, answered here
//   /<hash>.narinfo             signed path metadata, pointing into nar/
//   /nar/<filehash>.nar.zst     compressed archive, named by its own hash
//
// Each read is signed with the bucket's read-only key, so nobody can list the
// buckets or download from B2 directly, where egress is billed. Egress from B2
// to Cloudflare is free.

import { AwsClient } from "aws4fetch";

// B2's console scopes a key to one bucket or to all of them, so each bucket
// has its own read-only key.
interface Env {
	B2_RELEASE_ACCESS_KEY_ID: string;
	B2_RELEASE_SECRET_ACCESS_KEY: string;
	B2_CI_ACCESS_KEY_ID: string;
	B2_CI_SECRET_ACCESS_KEY: string;
}

const ENDPOINT = "https://s3.us-east-005.backblazeb2.com";

// A missing secret throws here: a deploy error, not a read failure. No
// retries: a failed read answers now, not after seconds of backoff while Nix
// waits.
function client(accessKeyId: string, secretAccessKey: string): AwsClient {
	return new AwsClient({ accessKeyId, secretAccessKey, service: "s3", region: "us-east-005", retries: 0 });
}

// Releases first, since they never expire. A NAR is named by its hash, so
// whichever bucket holds it serves the same bytes.
function buckets(env: Env): { name: string; client: AwsClient }[] {
	return [
		{ name: "nix-moq-dev", client: client(env.B2_RELEASE_ACCESS_KEY_ID, env.B2_RELEASE_SECRET_ACCESS_KEY) },
		{ name: "nix-ci-moq-dev", client: client(env.B2_CI_ACCESS_KEY_ID, env.B2_CI_SECRET_ACCESS_KEY) },
	];
}

// Priority 41 puts this right after cache.nixos.org (40), so Nix only asks here
// for paths nixpkgs doesn't serve. Answered here rather than from a bucket so
// the two can't disagree.
const CACHE_INFO = "StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 41\n";

function contentType(key: string): string {
	if (key.endsWith(".narinfo")) return "text/x-nix-narinfo";
	if (key.startsWith("nar/")) return "application/x-nix-nar";
	return "application/octet-stream";
}

// A NAR is named by the hash of its bytes, so it never changes. A narinfo
// stays short so a path the CI lifecycle rule deletes stops being advertised
// soon after.
function cacheControl(key: string): string {
	if (key.startsWith("nar/")) {
		return "public, max-age=31536000, immutable";
	}
	return "public, max-age=300";
}

// B2 answers a throttle or an outage this way. The read is inconclusive: the
// path may well be in that bucket.
function unavailable(status: number): boolean {
	return status === 429 || status >= 500;
}

// S3's documented error codes for a request signed with a wrong or deleted
// key: a deploy error. B2 answers a cap it reached with 403 AccessDenied
// instead, the same code as a key lacking read access, so any other refusal
// is inconclusive. The codes are B2's contract; its message text is not.
const REJECTED_KEY = new Set(["SignatureDoesNotMatch", "InvalidAccessKeyId"]);

function refused(status: number): boolean {
	return status === 401 || status === 403;
}

// The S3 error code B2 refused a read with, if it gave one. A HEAD answer has
// no body to carry it, so a refused HEAD asks again with a GET.
async function refusalCode(client: AwsClient, url: string, response: Response): Promise<string | undefined> {
	if (!response.body) {
		const retried = await client.fetch(url).catch(() => undefined);
		if (!retried) return undefined;
		response = retried;
	}
	// Only an error body is short; a read that now succeeds is no refusal.
	if (!refused(response.status)) {
		await discard(response);
		return undefined;
	}
	const text = await response.text().catch(() => "");
	return /<Code>([^<]+)<\/Code>/.exec(text)?.[1];
}

// How long Nix should wait before asking again after an inconclusive read.
const RETRY_AFTER = "1";

// Drops a body the Worker won't forward. One that already failed has nothing
// left to drop, and its failure must not end the bucket fallback.
async function discard(response: Response): Promise<void> {
	await response.body?.cancel().catch(() => {});
}

// Resumes a body B2 fails to finish. The response already sent its status and
// Content-Length, so the only other outcome is a reset connection, which Nix
// answers by disabling the whole cache for a minute. Resumes are capped per
// response so a persistently failing object can't loop; past the cap the
// stream errors as it would have.
const RESUMES = 5;

function resume(
	client: AwsClient,
	url: string,
	key: string,
	first: { body: ReadableStream<Uint8Array>; size: number; etag: string },
): ReadableStream<Uint8Array> {
	let reader = first.body.getReader();
	let sent = 0;
	let resumes = 0;
	let cancelled = false;

	return new ReadableStream({
		async pull(controller) {
			for (;;) {
				let chunk: ReadableStreamReadResult<Uint8Array> | undefined;
				try {
					chunk = await reader.read();
				} catch (error) {
					// Every byte already arrived; only the end of the stream was lost.
					if (sent === first.size) return controller.close();
					if (resumes++ >= RESUMES) {
						console.error(`Nix cache body failed at byte ${sent}, out of resumes: ${key}`, error);
						return controller.error(error);
					}
					console.error(`Nix cache body read failed at byte ${sent}, resuming: ${key}`, error);
				}
				if (chunk?.done) return controller.close();
				if (chunk) {
					sent += chunk.value.byteLength;
					return controller.enqueue(chunk.value);
				}

				// Only the same object continues the stream. Cloudflare doesn't
				// forward conditional headers on a Worker's subrequests, so a signed
				// If-Match fails B2's signature check; compare the answer instead.
				try {
					const next = await client.fetch(url, { headers: { Range: `bytes=${sent}-` } });
					if (next.status !== 206 || !next.body) {
						await discard(next);
						throw new Error(`ranged read answered ${next.status}`);
					}
					const range = next.headers.get("Content-Range");
					if (
						next.headers.get("ETag") !== first.etag ||
						range !== `bytes ${sent}-${first.size - 1}/${first.size}`
					) {
						await discard(next);
						return controller.error(new Error(`object changed mid-read: ${key}`));
					}
					if (cancelled) return next.body.cancel();
					reader = next.body.getReader();
				} catch (error) {
					console.error(`Nix cache resume failed at byte ${sent}: ${key}`, error);
				}
			}
		},
		cancel(reason) {
			cancelled = true;
			return reader.cancel(reason);
		},
	});
}

export default {
	async fetch(request: Request, env: Env): Promise<Response> {
		if (request.method !== "GET" && request.method !== "HEAD") {
			return new Response("Method Not Allowed", { status: 405 });
		}

		const key = new URL(request.url).pathname.slice(1);

		if (key === "nix-cache-info") {
			return new Response(request.method === "HEAD" ? null : CACHE_INFO, {
				headers: { "Content-Type": "text/x-nix-cache-info", "Cache-Control": "public, max-age=3600" },
			});
		}

		if (!key) {
			return new Response("MoQ Nix binary cache. See https://doc.moq.dev/setup/install for usage.\n", {
				headers: { "Content-Type": "text/plain; charset=utf-8" },
			});
		}

		let failed = false;
		for (const { name: bucket, client } of buckets(env)) {
			// aws4fetch signs a `+` in the path as a space, which S3 doesn't, so
			// encode it.
			const url = `${ENDPOINT}/${bucket}/${key.replaceAll("+", "%2B")}`;
			let response: Response;
			try {
				response = await client.fetch(url, { method: request.method });
			} catch (error) {
				console.error(`Nix cache read unavailable: ${bucket}/${key}`, error);
				failed = true;
				continue;
			}
			if (refused(response.status)) {
				const code = await refusalCode(client, url, response);
				if (code && REJECTED_KEY.has(code)) {
					throw new Error(`${bucket} rejected the read of ${key}: ${response.status} ${code}`);
				}
				console.error(`Nix cache read refused: ${bucket}/${key} answered ${response.status} ${code ?? ""}`);
				failed = true;
				continue;
			}
			if (response.status !== 200) {
				await discard(response);
				// An unavailable read leaves the other bucket to serve the path. Any
				// other answer refuses the request's key, such as one too long, and
				// is a plain miss.
				if (unavailable(response.status)) {
					console.error(`Nix cache read unavailable: ${bucket}/${key} answered ${response.status}`);
					failed = true;
				}
				continue;
			}

			const length = response.headers.get("Content-Length");
			const size = length ? Number(length) : Number.NaN;
			const etag = response.headers.get("ETag");
			if (!Number.isSafeInteger(size) || !etag) {
				await discard(response);
				throw new Error(`${bucket}/${key} answered without a usable length and etag`);
			}

			const headers = {
				"Content-Type": contentType(key),
				"Cache-Control": cacheControl(key),
				"Content-Length": size.toString(),
			};
			if (request.method === "HEAD" || !response.body) return new Response(null, { headers });

			// A plain stream drops Content-Length from the response, and with it
			// Nix's check for a short body. The fixed-length stream keeps it, and
			// errors, rather than ends, if the resumed bytes don't add up.
			const { readable, writable } = new FixedLengthStream(size);
			// A failed pipe already errored `readable`, which resets the client.
			resume(client, url, key, { body: response.body, size, etag })
				.pipeTo(writable)
				.catch(() => {});
			return new Response(readable, { headers });
		}

		// Nix caches a missing narinfo for an hour (narinfo-cache-negative-ttl)
		// whatever Cache-Control says, and a CI-only path misses the release
		// bucket, so one inconclusive read answered 404 would force source builds
		// for that hour. A 503 is retried, and at worst skips the cache for a
		// minute. Only a definite miss in every bucket is a 404.
		if (failed) {
			return new Response("Service Unavailable", {
				status: 503,
				headers: { "Cache-Control": "no-store", "Retry-After": RETRY_AFTER },
			});
		}
		return new Response("Not Found", { status: 404 });
	},
};
