// The rig-versions video, scene by scene.

import c from "../../../public/captures/rig-versions.json";
import type { Scene } from "../../types";

export const scenes: Scene[] = [
  {
    kind: "title",
    eyebrow: "rig add",
    headline: "Keep several R versions, and use any of them",
    body: "No admin rights needed in user mode",
    narration:
      "rig installs as many R versions as you need, side by side, and in user mode it never asks for admin rights.",
    seconds: 4,
  },
  {
    kind: "terminal",
    eyebrow: "Install by name",
    headline: "Ask for release or oldrel, get the right version",
    steps: [
      {
        capture: c.release,
        highlights: [
          { line: "cmd", text: "release" },
          { line: 0, text: "4.6.2" },
        ],
      },
      {
        capture: c.oldrel,
        highlights: [
          { line: "cmd", text: "oldrel" },
          { line: 0, text: "4.5.3" },
        ],
      },
    ],
    narration:
      "Use names like release and oldrel, and rig finds the current version for you.",
  },
  {
    kind: "terminal",
    eyebrow: "Install by number",
    headline: "Install an exact version, even next to its newer patch",
    steps: [
      {
        capture: c.patch,
        highlights: [
          { line: "cmd", text: "4.6.1" },
          { line: 0, text: "4.6.1" },
        ],
      },
    ],
    narration:
      "Or give a version number. R 4.6.1 goes next to 4.6.2, so you can test against both.",
  },
  {
    kind: "terminal",
    eyebrow: "Intel builds too",
    headline: "Install the x86_64 build next to the Arm one",
    steps: [
      {
        capture: c.x86,
        highlights: [
          { line: "cmd", text: "-a x86_64" },
          { line: 0, text: "x86_64" },
        ],
      },
      {
        capture: c.list,
        highlights: [
          { line: 4, text: "4.6.2" },
          { line: 5, text: "4.6.2-x86_64" },
        ],
      },
    ],
    narration:
      "On Apple Silicon, add the x86_64 build of the same version. rig ls shows everything you have.",
  },
  {
    kind: "terminal",
    eyebrow: "Run any of them",
    headline: "Every version has its own command",
    steps: [
      {
        capture: c.run1,
        highlights: [
          { line: "cmd", text: "R-4.6.2" },
          { line: 0, text: "4.6.2" },
        ],
      },
      {
        capture: c.run2,
        highlights: [
          { line: "cmd", text: "R-4.6.1" },
          { line: 0, text: "4.6.1" },
        ],
      },
      {
        capture: c.run3,
        highlights: [
          { line: "cmd", text: "R-4.6.2-x86_64" },
          { line: 0, text: "x86_64" },
        ],
      },
    ],
    narration:
      "Each version gets a quick link with its full version number, so you can run several at the same time.",
  },
  {
    kind: "terminal",
    eyebrow: "rig default",
    headline: "Switch the default R with one command",
    steps: [
      { capture: c.default, highlights: [{ line: "cmd", text: "4.6.1" }] },
      { capture: c.showDefault, highlights: [{ line: 0, text: "4.6.1" }] },
    ],
    narration:
      "rig default picks the version that plain R runs, and RStudio uses it too.",
  },
  {
    kind: "end",
    headline: "Try rig",
    command: "rig add release",
    body: "Docs at rig.r-lib.org",
    narration: "Try it, and read more at rig.r-lib.org.",
    seconds: 4,
  },
];
