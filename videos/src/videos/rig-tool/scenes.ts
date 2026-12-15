// The rig-tool video, scene by scene.

import c from "../../../public/captures/rig-tool.json";
import type { Scene } from "../../types";

export const scenes: Scene[] = [
  {
    kind: "title",
    eyebrow: "rig tool",
    headline: "Install the command line tools you use with R.",
    body: "Formatters, linters and document converters, managed by rig.",
    narration:
      "R work needs more than R. rig can now install the command line tools you use with it.",
    seconds: 4,
  },
  {
    kind: "terminal",
    eyebrow: "See what is available",
    headline: "Pick from a list of tools.",
    steps: [
      {
        capture: c.available,
        highlights: [
          { line: 2, text: "bin:air" },
          { line: 4, text: "bin:pandoc" },
        ],
      },
    ],
    narration: "rig tool list shows the tools rig knows about.",
  },
  {
    kind: "terminal",
    eyebrow: "Install",
    headline: "Install several tools with one command.",
    steps: [
      { capture: c.install, highlights: [{ line: "cmd", text: "bin:air bin:pandoc" }] },
      { capture: c.airVersion, highlights: [{ line: 0, text: "0.13.0" }] },
    ],
    narration:
      "Install air and pandoc with one command. They are on your path right away.",
  },
  {
    kind: "terminal",
    eyebrow: "Run any version",
    headline: "Run another version without installing it.",
    steps: [
      {
        capture: c.run,
        highlights: [
          { line: "cmd", text: "@3.8" },
          { line: 0, text: "3.8" },
        ],
      },
    ],
    narration:
      "Need an older pandoc for one job? rig tool run downloads it and runs it, without changing the installed one.",
  },
  {
    kind: "end",
    headline: "Try rig tool.",
    command: "rig tool list --available",
    body: "Docs at rig.r-lib.org",
    narration: "Try it, and read more at rig.r-lib.org.",
    seconds: 4,
  },
];
