// Runs the rig commands shown in a video and saves their real output to
// public/captures/<name>.json. Usage: `npm run capture -- <name>`, where the
// commands are in src/videos/<name>/commands.mjs. Run it again after rig
// changes.
//
// The commands run in a throwaway home directory in user mode, so they do
// not show or change your own setup. Downloads are cached in
// videos/.work/cache.

import { execFileSync } from "node:child_process";
import { mkdirSync, rmSync, writeFileSync, symlinkSync, existsSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const repo = resolve(here, "..");
const work = join(repo, "videos/.work");
const home = join(work, "capture-home");
const bin = join(work, "bin");

mkdirSync(bin, { recursive: true });
if (!existsSync(join(bin, "rig"))) {
  symlinkSync(join(repo, "target/release/rig"), join(bin, "rig"));
}
rmSync(home, { recursive: true, force: true });
mkdirSync(home, { recursive: true });

// Keep proxy and certificate settings, drop everything else.
const passThrough = Object.fromEntries(
  Object.entries(process.env).filter(([k]) => /proxy|^SSL_|^NODE_EXTRA_CA|^TMPDIR$/i.test(k)),
);

const env = {
  ...passThrough,
  HOME: home,
  RIG_MODE: "user",
  RIG_CACHE_DIR: join(work, "cache"),
  PATH: [join(home, ".local/bin"), bin, "/usr/bin", "/bin", "/usr/sbin", "/sbin"].join(":"),
  TERM: "dumb",
  NO_COLOR: "1",
};

const name = process.argv[2];
if (!name) {
  console.error("Usage: npm run capture -- <video-name>");
  process.exit(1);
}
const { default: commands } = await import(`./src/videos/${name}/commands.mjs`);

const out = {};
for (const [key, { cmd, trim }] of Object.entries(commands)) {
  let text = execFileSync("bash", ["-c", `${cmd} 2>&1`], { env, cwd: home, encoding: "utf8" });
  text = text.replace(/\s+$/, "");
  if (trim) text = trim(text);
  out[key] = { cmd, output: text };
  console.log(`$ ${cmd}\n${text}\n`);
}

mkdirSync(join(here, "public/captures"), { recursive: true });
writeFileSync(join(here, `public/captures/${name}.json`), JSON.stringify(out, null, 2) + "\n");
rmSync(home, { recursive: true, force: true });
