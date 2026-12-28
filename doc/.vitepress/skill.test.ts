import { expect, test } from "bun:test";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { publishSkill } from "./skill";

test("the discovery URL and digest identify the checked-in skill", async () => {
	const dir = mkdtempSync(join(tmpdir(), "moq-skill-"));
	try {
		publishSkill(dir);
		const index = await Bun.file(join(dir, ".well-known/agent-skills/index.json")).json();
		const [skill] = index.skills;
		expect(skill.url).toBe("/.well-known/agent-skills/moq/SKILL.md");
		const bytes = await Bun.file(join(dir, skill.url)).bytes();
		expect(bytes).toEqual(await Bun.file(new URL("../../skills/moq/SKILL.md", import.meta.url)).bytes());
		expect(skill.digest).toBe(`sha256:${Bun.SHA256.hash(bytes, "hex")}`);
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
});

test("the application skill and setup guide send agents to each scoped bundle before the full guides", async () => {
	const skill = await Bun.file(new URL("../../skills/moq/SKILL.md", import.meta.url)).text();
	const setup = await Bun.file(new URL("../setup/agent.md", import.meta.url)).text();
	for (const name of ["rs", "js", "ops", "drafts"]) {
		const path = `/llms-${name}.txt`;
		expect(setup).toContain(`(${path})`);
		expect(skill).toContain(`https://doc.moq.dev${path}`);
		expect(skill.indexOf(path)).toBeLessThan(skill.indexOf("/llms-full.txt"));
	}
	expect(skill).toContain("https://doc.moq.dev/llms.txt");
	expect(skill).toContain("with_publisher(&origin)");
	expect(skill).toContain("publish: origin.consume()");
	expect(skill).toContain("next(track, Time.Timestamp.fromInstant(Clock.now()))");
});
