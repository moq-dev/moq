// biome-ignore-all lint/suspicious/noTemplateCurlyInString: GitHub Actions expressions are literal strings.
import { expect, test } from "bun:test";
import { readdir } from "node:fs/promises";
import { YAML } from "bun";

// The `publish` Environment admits only `release` and the release tags
// (infra/README.md, "Write credentials"). GitHub runs workflow_run, schedule,
// and a dispatch without --ref as `main`, so a job naming `publish` there
// stops starting once `main` leaves its deployment policy.

type Job = {
	secrets?: string | Record<string, string>;
	if?: string;
	uses?: string;
	needs?: string[];
	environment?: string | { name?: string };
	with?: Record<string, string | boolean>;
	steps?: { id?: string; if?: string }[];
};
type Workflow = { on: Record<string, unknown>; jobs: Record<string, Job> };

async function read(name: string): Promise<Workflow> {
	return YAML.parse(await Bun.file(`.github/workflows/${name}.yml`).text()) as Workflow;
}

function namesPublish(job: Job): boolean {
	const env = typeof job.environment === "object" ? job.environment?.name : job.environment;
	return env === "publish" || (env ?? "").includes("'publish'");
}

test("no workflow that runs as main names the publish Environment", async () => {
	for (const file of await readdir(".github/workflows")) {
		if (!file.endsWith(".yml")) continue;
		const name = file.replace(/\.yml$/, "");
		const workflow = await read(name);
		const triggers = typeof workflow.on === "object" && workflow.on !== null ? Object.keys(workflow.on) : [];
		if (!triggers.some((trigger) => trigger === "workflow_run" || trigger === "schedule")) continue;
		for (const [id, job] of Object.entries(workflow.jobs)) {
			expect([`${name}/${id}`, namesPublish(job)]).toEqual([`${name}/${id}`, false]);
		}
	}
});

test("tag runs reach their publishers without workflow_run", async () => {
	// winget runs as the tag it submits, dispatched rather than nested so a
	// failed submission leaves the release run, which release-brew needs green.
	const winget = await read("release-winget");
	expect(Object.keys(winget.on)).toEqual(["workflow_dispatch"]);
	expect(winget.jobs.publish.environment).toBe("${{ github.ref_type == 'tag' && 'publish' || '' }}");

	// Kotlin publishes from the tag's push run: the coordinator's event, never a
	// Nightly's, sets the call's publish input. A dispatch names a tag and runs
	// on `release`, a ref the `publish` Environment admits.
	const shared = await read("release-shared-ffi");
	expect(shared.jobs.kotlin.with).toEqual({ "reuse-native": true, publish: true });
	expect(shared.jobs.kotlin.secrets).toBe("inherit");
	for (const language of ["go", "swift"]) {
		const manual = await read(`release-${language}-ffi`);
		const keys = ["APP_CLIENT_ID", "APP_PRIVATE_KEY"];
		if (language === "go") keys.push("R2_ACCESS_KEY_ID", "R2_SECRET_ACCESS_KEY");
		const secrets = Object.fromEntries(keys.map((key) => [key, `\${{ secrets.${key} }}`]));
		expect(manual.jobs.publish.secrets).toEqual(secrets);
		expect(shared.jobs[language].secrets).toBe("inherit");
	}
	expect(shared.jobs.build.secrets).toBeUndefined();
	const ffi = await read("release-kt-ffi");
	expect(Object.keys(ffi.on).sort()).toEqual(["workflow_call", "workflow_dispatch"]);
	expect(ffi.jobs.package.environment).toBe("${{ needs.source.outputs.publish == 'true' && 'publish' || '' }}");
	expect(ffi.jobs.publish.environment).toBe("publish");
	expect(ffi.jobs.blockers.if).toBe("needs.source.outputs.publish == 'true'");
	expect(ffi.jobs.blockers.needs).toEqual(["source", "package"]);
	expect(ffi.jobs.publish.needs).toEqual(["package", "blockers"]);
	const kt = await read("release-kt-lib");
	// Only `release`'s push or dispatch runs it: no caller can lend it another
	// event, and its staging job publishes only from `release`.
	expect(Object.keys(kt.on).sort()).toEqual(["push", "workflow_dispatch"]);
	expect(kt.jobs.package.if).toStartWith("github.ref == 'refs/heads/release' &&");
	// Every maven.moq.dev writer shares one queue, so none drops another's version.
	for (const job of [ffi.jobs.publish, kt.jobs.publish]) {
		expect((job as { concurrency?: { group?: string } }).concurrency?.group).toBe("maven-moq-dev");
	}
});

test("release dispatches name a release ref", async () => {
	const script = await Bun.file("sh/gh/trigger-repo-publish.sh").text();
	const dispatches = script
		.split("\n")
		.map((line) => line.trim())
		.filter((line) => line.startsWith("gh workflow run"));
	expect(dispatches).toEqual([
		'gh workflow run apt-repo.yml --ref release -f "tag=$TAG"',
		'gh workflow run rpm-repo.yml --ref release -f "tag=$TAG"',
		"gh workflow run moq-sh.yml --ref release",
		'gh workflow run release-winget.yml --ref "$TAG"',
	]);
});

test("Python release retries share the release ref and FFI gates with pushes", async () => {
	const workflow = await read("release-py");
	expect(Object.keys(workflow.on)).toContain("workflow_dispatch");
	const build = workflow.jobs.build;
	expect(build.if?.replace(/\s+/g, " ")).toContain(
		"(github.event_name == 'push' || github.event_name == 'workflow_dispatch') && github.ref == 'refs/heads/release'",
	);
	for (const id of ["ffi-gate", "ffi-pypi"]) {
		const step = build.steps?.find((step) => step.id === id);
		expect(step?.if).toContain("github.event_name != 'workflow_run'");
	}
});
