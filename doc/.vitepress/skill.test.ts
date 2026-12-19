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
