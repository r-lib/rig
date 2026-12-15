// Renders a video to out/<name>.mp4. Usage: `npm run render -- <name>`.
//
// Uses the installed Google Chrome if there is one, so Remotion does not
// need to download its own headless browser.

import { execFileSync } from "node:child_process";
import { existsSync } from "node:fs";

const name = process.argv[2];
if (!name) {
  console.error("Usage: npm run render -- <video-name>");
  process.exit(1);
}

const chrome = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
const args = ["remotion", "render", "src/index.tsx", name, `out/${name}.mp4`];
if (existsSync(chrome)) args.push(`--browser-executable=${chrome}`);
execFileSync("npx", args, { stdio: "inherit" });
