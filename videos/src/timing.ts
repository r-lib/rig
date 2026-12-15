// Frame timing for each scene. All values are in frames at 30fps.

import { FPS } from "./theme";
import type { Scene, Step } from "./types";

export const T = {
  intro: 14, // headline in, then the terminal card
  typePerChar: 1.2, // about 25 characters a second
  afterType: 8, // short pause before the output appears
  perLine: 3, // output lines appear one after the other
  lineFade: 6,
  highlightDelay: 6,
  highlightGrow: 10,
  hold: 45, // pause after each result, so it can be read
  outro: 30,
};

export type StepTiming = {
  start: number; // typing starts
  typeEnd: number;
  outStart: number;
  outEnd: number;
  hlStart: number;
  end: number; // after the hold
};

export const outputLines = (step: Step): string[] =>
  step.capture.output === "" ? [] : step.capture.output.split("\n");

export const stepTimings = (steps: Step[]): StepTiming[] => {
  let t = T.intro + 10;
  return steps.map((step) => {
    const start = t;
    const typeEnd = start + Math.ceil(step.capture.cmd.length * T.typePerChar);
    const outStart = typeEnd + T.afterType;
    const outEnd = outStart + outputLines(step).length * T.perLine + T.lineFade;
    const hlStart = outEnd + T.highlightDelay;
    const end = hlStart + (step.highlights?.length ? T.highlightGrow : 0) + T.hold;
    t = end;
    return { start, typeEnd, outStart, outEnd, hlStart, end };
  });
};

export const sceneDuration = (scene: Scene): number => {
  if (scene.kind === "terminal") {
    const ts = stepTimings(scene.steps);
    return ts[ts.length - 1].end + T.outro;
  }
  return Math.round(scene.seconds * FPS);
};
