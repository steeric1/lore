#!/usr/bin/env bun
import { $, Glob } from "bun";
import { copyFile, mkdir, mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

const root = (await $`git rev-parse --show-toplevel`.text()).trim();
const skillSrc = join(root, "tools", "gemini-skill");
const docsDir = join(root, "docs");
const targetDir = join(root, "target");
const outZip = join(targetDir, "lore.zip");

const rootDocs = [
  "AGENTS.md",
  "SPEC.md",
  "CHANGELOG.md",
  "README.md",
  "DESIGN.md",
];

const stage = await mkdtemp(join(tmpdir(), "lore-skill-"));

try {
  const refsDir = join(stage, "references");
  const stagedDocsDir = join(refsDir, "docs");
  await mkdir(stagedDocsDir, { recursive: true });
  await mkdir(targetDir, { recursive: true });

  let count = 0;

  // Required at archive root
  await copyFile(join(skillSrc, "SKILL.md"), join(stage, "SKILL.md"));
  count++;

  // Example prompt + root-level project docs
  await copyFile(
    join(skillSrc, "example-plan-prompt.md"),
    join(refsDir, "example-plan-prompt.md"),
  );
  count++;

  for (const name of rootDocs) {
    await copyFile(join(root, name), join(refsDir, name));
    count++;
  }

  // Everything under docs/ (recursively, skipping hidden dotfiles)
  const glob = new Glob("**/*");
  for await (const relPath of glob.scan({
    cwd: docsDir,
    onlyFiles: true,
    dot: false,
  })) {
    const dest = join(stagedDocsDir, relPath);
    await mkdir(dirname(dest), { recursive: true });
    await copyFile(join(docsDir, relPath), dest);
    count++;
  }

  await rm(outZip, { force: true });

  if (process.platform === "win32") {
    const escapedOut = outZip.replace(/'/g, "''");
    const cmd = `Compress-Archive -Path 'SKILL.md','references' -DestinationPath '${escapedOut}' -Force`;
    await $`powershell -NoProfile -Command ${cmd}`.cwd(stage);
  } else {
    await $`zip -qr ${outZip} SKILL.md references`.cwd(stage);
  }

  console.log(`Packaged ${count} files -> ${outZip}`);
} finally {
  await rm(stage, { recursive: true, force: true });
}
