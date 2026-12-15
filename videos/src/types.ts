// Shared types for all videos.

// One command and its real output, as saved by capture.mjs.
export type Capture = { cmd: string; output: string };

export type Highlight = {
  // "cmd" for the command line, or the index of an output line.
  line: "cmd" | number;
  // The first occurrence of this text in that line gets an orange underline.
  text: string;
};

export type Step = { capture: Capture; highlights?: Highlight[] };

// `narration` is the script for a later voice recording. It is not shown or
// spoken in the current render.
export type Scene =
  | {
      kind: "title";
      eyebrow: string;
      headline: string;
      body: string;
      narration: string;
      seconds: number;
    }
  | {
      kind: "terminal";
      eyebrow: string;
      headline: string;
      steps: Step[];
      narration: string;
    }
  | {
      kind: "end";
      headline: string;
      command: string;
      body: string;
      narration: string;
      seconds: number;
    };
