// biome-ignore-all lint/suspicious/noTemplateCurlyInString: GitHub Actions expressions are literal strings.
import { expect, test } from "bun:test";
import { YAML } from "bun";

type Job = {
	concurrency?: { group: string; queue?: string };
	name?: string;
	if?: string;
	uses?: string;
	needs?: string[];
	strategy?: Record<string, unknown>;
	permissions?: Record<string, string>;
	with?: Record<string, string | boolean>;
	outputs?: Record<string, string>;
	steps?: { name?: string; if?: string; env?: Record<string, string>; with?: Record<string, string>; run?: string }[];
};
type Workflow = {
	concurrency?: { group: string; queue?: string; "cancel-in-progress"?: boolean | string };
	on: {
		push?: { tags?: string[] };
		workflow_call?: unknown;
		workflow_dispatch?: unknown;
		workflow_run?: { workflows: string[] };
	};
	permissions: Record<string, string>;
	jobs: Record<string, Job>;
};
async function read(name: string): Promise<Workflow> {
	return YAML.parse(await Bun.file(`.github/workflows/${name}.yml`).text()) as Workflow;
}

test("FFI tags queue through completion while Nightly runs wait in line", async () => {
	expect((await read("release-shared-ffi")).concurrency).toEqual({
		group: "release-shared-ffi-${{ github.event_name == 'push' && 'publish' || github.run_id }}",
		queue: "max",
	});
	expect((await read("nightly")).concurrency).toEqual({
		group: "nightly-${{ github.ref }}",
		"cancel-in-progress": false,
		queue: "max",
	});
});

test("wrapper releases queue release pushes and tags", async () => {
	const go = await read("release-go");
	expect(go.concurrency).toEqual({ group: "release-go", queue: "max" });
	expect(go.jobs.publish.concurrency).toEqual({ group: "release-go-publish", queue: "max" });
	const swift = await read("release-swift-lib");
	expect(swift.concurrency).toEqual({
		group: "release-swift-lib-${{ github.event_name == 'push' && 'release' || github.ref }}",
		queue: "max",
	});
	expect(swift.jobs.publish.concurrency).toEqual({ group: "release-swift-lib-publish", queue: "max" });
});

test("FFI coordinator chains wrappers after language publishers", async () => {
	const shared = await read("release-shared-ffi");
	for (const [job, publisher, workflow] of [
		["go-wrapper", "go", "release-go"],
		["swift-wrapper", "swift", "release-swift-lib"],
	] as const) {
		expect(shared.jobs[job].needs).toEqual([publisher]);
		expect(shared.jobs[job].uses).toBe(`./.github/workflows/${workflow}.yml`);
		expect(shared.jobs[job].with?.["ffi-published"]).toBe(true);
		// Explicit `!cancelled()` suppresses GitHub Actions' implicit `success()` over
		// `native`, so an unrelated target failure never skips a succeeded publisher's
		// wrapper; Nightly is never a tag push, so it never publishes a wrapper.
		expect(shared.jobs[job].if).toBe(
			`\${{ !cancelled() && github.event_name == 'push' && needs.${publisher}.result == 'success' }}`,
		);
		expect(shared.jobs[job].permissions).toEqual({ contents: "read" });
	}
});

test("manual Go publish is absent and Nightly Swift dry-run remains enabled", async () => {
	const go = await read("release-go");
	expect(go.on.workflow_dispatch).toBeUndefined();
	expect(go.jobs.publish.if).toBe("needs.build.outputs.publish == 'true'");
	const swift = await read("release-swift-lib");
	expect(swift.jobs["publish-dry-run"].if).toBe("github.event_name != 'push'");
	expect(JSON.stringify(swift.jobs.build)).toContain("inputs.ffi-published");
});

test("bot Environment admits binary release tags", async () => {
	const infra = await Bun.file("infra/README.md").text();
	const bot = infra.split("\n").find((line) => line.startsWith("| `bot` |"));
	// Go and Swift wrappers publish under the `moq-ffi-v*` tag that called them.
	for (const tag of ["moq-ffi-v*", "moq-cli-v*", "moq-relay-v*", "moq-gst-v*"]) expect(bot).toContain(`\`${tag}\``);
});

test("Go mirror writes serialize without dropping pending tags", async () => {
	const go = await read("release-go-ffi");
	expect(go.jobs.publish.concurrency).toEqual({ group: "release-go-ffi-publish", queue: "max" });
	const targets = JSON.parse(go.jobs.ffi.with?.targets as string) as string[];
	expect(targets).toContain("x86_64-pc-windows-gnu");
	expect(targets).not.toContain("x86_64-pc-windows-msvc");
	expect(go.jobs.link.strategy).toBeDefined();
	expect(go.jobs.link.strategy).not.toHaveProperty("allow-failure");
});

test("shared default builds cover each consumer exactly once", async () => {
	const shared = await read("release-shared-ffi");
	const targets = JSON.parse(shared.jobs.native.with?.targets as string) as string[];
	expect(new Set(targets).size).toBe(targets.length);
	const all: string[] = [];
	for (const [job, file] of [
		["go", "go"],
		["kotlin", "kt"],
		["swift", "swift"],
	]) {
		const consumer = await read(`release-${file}-ffi`);
		all.push(...JSON.parse(consumer.jobs.ffi.with?.targets as string));
		expect(consumer.on.push).toBeUndefined();
		expect(consumer.on.workflow_call).toBeDefined();
		expect(shared.jobs[job].with?.["reuse-native"]).toBe(true);
		expect(shared.jobs[job].if).toContain("always()");
		expect(shared.jobs[job].if).toContain("!cancelled()");
		const select = consumer.jobs.package.steps?.find((step) => step.name === "Select native artifacts");
		expect(select?.env?.BUILD_TARGETS).toBe("${{ needs.ffi.outputs.targets }}");
		expect(select?.env?.LIB_PREFIX).toContain("'default'");
	}
	expect([...new Set(all)].sort()).toEqual(targets.toSorted());
	expect(shared.on.push?.tags).toEqual(["moq-ffi-v*"]);
});

test("wrapper releases publish only from the FFI coordinator or a release push", async () => {
	for (const file of ["release-go", "release-swift-lib"]) {
		const wrapper = await read(file);
		expect(wrapper.on.push?.tags).toBeUndefined();
		expect(wrapper.on.workflow_run).toBeUndefined();
		expect(wrapper.on.workflow_call).toEqual({ inputs: { "ffi-published": { type: "boolean", default: false } } });
		expect(wrapper.permissions).toEqual({ contents: "read" });
		expect(wrapper.jobs.build.if).toBe("github.repository_owner == 'moq-dev'");
		expect(wrapper.jobs.build.needs).toBeUndefined();
		expect(wrapper.jobs.build.outputs?.publish).toStartWith(
			"${{ ((inputs.ffi-published && startsWith(github.ref, 'refs/tags/moq-ffi-v')) || (github.event_name == 'push' && github.ref == 'refs/heads/release'))",
		);
		// A bare `!` starts a YAML tag, silently emptying the condition.
		for (const job of Object.values(wrapper.jobs)) {
			for (const holder of [job, ...(job.steps ?? [])]) {
				if ("if" in holder) expect(holder.if).toBeTruthy();
			}
		}
	}
});

const PROTECTED = /^(moq-(relay|cli|gst|ffi)|libmoq|c|cpp)-v$/;
test("privileged workflow_run jobs require a protected release tag before running its code", async () => {
	const gated = (await read("release-py")).jobs.build;
	// Every accepted head_branch prefix must be one the `release tags` ruleset
	// protects, or a pusher could create a matching tag on their own commit.
	const prefixes = [...(gated.if ?? "").matchAll(/head_branch, '([^']+)'\)/g)].map((match) => match[1]);
	expect(prefixes.length).toBeGreaterThan(0);
	for (const prefix of prefixes) expect(prefix).toMatch(PROTECTED);
	const steps = gated.steps ?? [];
	const gate = steps.findIndex((step) => step.name === "Require a release tag at the run's commit");
	expect(gate).not.toBe(-1);
	expect(steps[gate].env).toEqual({
		GH_TOKEN: "${{ github.token }}",
		TAG: "${{ github.event.workflow_run.head_branch }}",
		SHA: "${{ github.event.workflow_run.head_sha }}",
	});
	expect(steps[gate].run).toContain('commits/refs/tags/$TAG"');
	// Nothing from the triggering commit runs before the gate.
	const head = steps.findIndex((step) => step.with?.ref?.includes("workflow_run.head_sha"));
	expect(head === -1 || head > gate).toBe(true);
});

test("Homebrew publisher dispatches on the release tag", async () => {
	const brew = await read("release-brew");
	expect(brew.on.workflow_dispatch).toBeDefined();
	expect(brew.on.push).toBeUndefined();
	expect(brew.jobs.publish.if).toStartWith("github.ref_type == 'tag' && ");
	const script = await Bun.file("sh/gh/trigger-repo-publish.sh").text();
	expect(script).toContain('gh workflow run release-brew.yml --ref "$TAG"');
});

test("Nightly and alert chains retain packaged outputs with one shared producer", async () => {
	const nightly = await read("nightly");
	expect(nightly.jobs["release-shared-ffi"].uses).toBe("./.github/workflows/release-shared-ffi.yml");
	// Sizes reads their uploads from its own run, so it runs only once all of them passed.
	expect(nightly.jobs.sizes.needs).toEqual([
		"batch",
		"release-py-ffi",
		"release-shared-ffi",
		"release-libmoq",
		"release-c",
		"release-moq-relay",
		"release-moq-cli",
	]);
	expect(nightly.jobs.sizes.if).not.toContain("always()");
	expect((await read("alert")).on.workflow_run?.workflows).toContain("Release FFI");
});

test("C and C++ stop when the build they consume failed", async () => {
	const nightly = await read("nightly");
	// Without `always()`, a failed shared build skips them instead of failing every target again.
	for (const job of ["release-cpp", "release-c"]) {
		expect(nightly.jobs[job].needs).toEqual(["batch", "release-shared-ffi"]);
		expect(nightly.jobs[job].if).not.toContain("always()");
	}
	// `native` is skipped outside the prebuilt-test dispatch, which must still build.
	const build = (await read("release-cpp")).jobs.build;
	expect(build.if).toContain("needs.native.result != 'failure'");
});

test("Swift dry-runs build locally while tags verify the published binary", async () => {
	const { jobs } = await read("release-swift-ffi");
	const local = jobs.package.steps?.find((step) => step.run?.includes("just swift verify-ffi"));
	expect(local?.if).toBe("github.ref_type != 'tag'");
	expect(local?.run).toContain("--dry-run");
	expect(jobs.release.if).toBe("github.ref_type == 'tag'");
	expect(jobs.verify.needs).toContain("release");
	const remote = jobs.verify.steps?.find((step) => step.run?.includes("just swift verify-ffi"));
	expect(remote?.run).toContain("--tarball");
	expect(remote?.run).not.toContain("--dry-run");
});
