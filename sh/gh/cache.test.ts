// Cache publishes the Smoke pins on every push; Cache warm publishes the dev shells only when their inputs change.
import { expect, test } from "bun:test";
import { existsSync } from "node:fs";

type Job = { needs?: unknown; strategy?: { matrix: { runner: string[] } } };

const read = async (name: string) => Bun.YAML.parse(await Bun.file(`.github/workflows/${name}.yml`).text());
const cache = await read("cache");
const warm = await read("cache-warm");

test("every push to main builds the runtime closures Smoke pins", () => {
	// `just gh cache-rev` takes the newest successful Cache run as one whose runtime closures are published.
	expect(Object.keys(cache.jobs)).toEqual(["runtime"]);
	expect(cache.on.push.paths).toBeUndefined();
	expect(cache.on.workflow_dispatch).toBeDefined();
});

test("the dev shells warm only for their inputs, one pending run per runner", () => {
	expect(Object.keys(warm.jobs)).toEqual(["warm"]);
	const job = warm.jobs.warm as Job & { concurrency: unknown };
	// Active runs finish (a cold macOS upload is 60 minutes); only the pending one is replaced.
	expect(job.concurrency).toEqual({
		// biome-ignore lint/suspicious/noTemplateCurlyInString: a GitHub Actions expression.
		group: "cache-warm-${{ matrix.runner }}-${{ github.ref }}",
		"cancel-in-progress": false,
	});
	expect(warm.on.workflow_dispatch).toBeDefined();
	// A changed input outside this list leaves the dev shell stale, so each must exist.
	for (const path of warm.on.push.paths as string[]) {
		expect(existsSync(path.replace(/\/\*\*$/, "")), path).toBe(true);
	}
	expect(warm.on.push.paths).toContain("flake.lock");
	expect(warm.on.push.paths).toContain(".github/workflows/cache-warm.yml");
});
