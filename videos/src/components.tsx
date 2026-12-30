import React from "react";
import { Easing, Img, interpolate, staticFile, useCurrentFrame } from "remotion";
import { color, EASE, font, MARGIN, W } from "./theme";
import type { Highlight, Step } from "./types";
import { outputLines, StepTiming, T } from "./timing";

const ease = Easing.bezier(...EASE);

// 0 -> 1 between two frames, with the brand ease.
export const ramp = (frame: number, from: number, len: number) =>
  interpolate(frame, [from, from + len], [0, 1], {
    easing: ease,
    extrapolateLeft: "clamp",
    extrapolateRight: "clamp",
  });

export const Eyebrow: React.FC<{ text: string; start?: number }> = ({ text, start = 0 }) => {
  const frame = useCurrentFrame();
  const o = ramp(frame, start, 8);
  return (
    <div
      style={{
        fontFamily: font.mono,
        fontWeight: 400,
        fontSize: 32,
        letterSpacing: "0.08em",
        textTransform: "uppercase",
        color: color.blue,
        opacity: o,
        transform: `translateY(${(1 - o) * 12}px)`,
      }}
    >
      {text}
    </div>
  );
};

export const Headline: React.FC<{ text: string; start?: number; size?: number }> = ({
  text,
  start = 3,
  size = 84,
}) => {
  const frame = useCurrentFrame();
  const o = ramp(frame, start, 10);
  return (
    <div
      style={{
        fontFamily: font.sans,
        fontWeight: 300,
        fontSize: size,
        lineHeight: 1.15,
        color: color.gray,
        marginTop: 24,
        opacity: o,
        transform: `translateY(${(1 - o) * 16}px)`,
      }}
    >
      {text}
    </div>
  );
};

export const Body: React.FC<{ text: string; start?: number }> = ({ text, start = 8 }) => {
  const frame = useCurrentFrame();
  const o = ramp(frame, start, 10);
  return (
    <div
      style={{
        fontFamily: font.sans,
        fontWeight: 400,
        fontSize: 44,
        lineHeight: 1.35,
        color: color.grayBody,
        marginTop: 40,
        opacity: o,
      }}
    >
      {text}
    </div>
  );
};

export const PositLogo: React.FC<{ start?: number }> = ({ start = 0 }) => {
  const frame = useCurrentFrame();
  // Approved logo file, simple fade only.
  return (
    <Img
      src={staticFile("posit-horiz-full-color.png")}
      style={{
        position: "absolute",
        right: MARGIN,
        bottom: 140,
        height: 56,
        opacity: ramp(frame, start, 10),
      }}
    />
  );
};

// A wave band, drawn like the waves of the rig mark: a row of half
// ellipses (height 0.7 of the half width) along the top edge, filled below.
// It starts with a full wave on the left and is cut off on the right.
const WaveBand: React.FC = () => {
  const rx = 18;
  const ry = 12.6;
  const band = 10;
  const n = Math.ceil(W / (2 * rx));
  const h = ry + band;
  const d =
    `M0,${h} L0,${ry} ` + `a${rx},${ry} 0 0 1 ${2 * rx},0 `.repeat(n) + `L${n * 2 * rx},${h} Z`;
  return (
    <div style={{ flex: 1, height: h, overflow: "hidden" }}>
      <svg width={n * 2 * rx} height={h} style={{ display: "block" }}>
        <path d={d} fill={color.blue} />
      </svg>
    </div>
  );
};

// Top header: the rig mark (used as supplied), as tall as the Posit logo,
// the website address, and a wave band from there to the right margin,
// centered on the mark. Simple fade only.
export const Header: React.FC<{ start?: number }> = ({ start = 0 }) => {
  const frame = useCurrentFrame();
  return (
    <div
      style={{
        position: "absolute",
        left: MARGIN,
        right: MARGIN,
        top: 48,
        height: 56,
        display: "flex",
        alignItems: "center",
        gap: 20,
        opacity: ramp(frame, start, 10),
      }}
    >
      <Img src={staticFile("rig-mark.svg")} style={{ height: 56, width: 56 }} />
      <span
        style={{
          fontFamily: font.sans,
          fontWeight: 400,
          fontSize: 32,
          color: color.grayBody,
          whiteSpace: "nowrap",
          marginRight: 12,
        }}
      >
        https://rig.r-lib.org
      </span>
      <WaveBand />
    </div>
  );
};

// One line of mono text with orange underlines under the highlighted parts.
// Positions use `ch` units, so they line up with the monospace text.
const Line: React.FC<{
  text: string;
  highlights: Highlight[];
  hl: number;
  children?: React.ReactNode;
}> = ({ text, highlights, hl, children }) => (
  <div style={{ position: "relative", whiteSpace: "pre", minHeight: "1.5em" }}>
    {children ?? text}
    {highlights.map((h, i) => {
      const col = text.indexOf(h.text);
      if (col < 0) return null;
      return (
        <div
          key={i}
          style={{
            position: "absolute",
            left: `${col}ch`,
            top: "1.3em",
            height: 5,
            width: `${h.text.length * hl}ch`,
            background: color.orange,
          }}
        />
      );
    })}
  </div>
);

const Prompt: React.FC = () => <span style={{ color: color.blueLight }}>$ </span>;

// The terminal font size for a whole video: the largest size at which the
// longest line of any step fits the card, so every terminal scene uses the
// same size. The card is 1000px wide with 32px padding, and a Source Code
// Pro character is 0.6em wide. It follows the captures, so a new capture or
// trim updates it.
export const terminalFontSize = (steps: Step[]) => {
  const longest = Math.max(
    1,
    ...steps.flatMap((s) => [s.capture.cmd.length + 2, ...outputLines(s).map((l) => l.length)]),
  );
  return Math.min(40, Math.floor((W - 80 - 64) / (0.6 * longest)));
};

export const TerminalCard: React.FC<{
  steps: Step[];
  timings: StepTiming[];
  start: number;
  fontSize: number;
}> = ({ steps, timings, start, fontSize }) => {
  const frame = useCurrentFrame();
  const o = ramp(frame, start, 10);
  return (
    <div
      style={{
        marginTop: 64,
        marginLeft: 40 - MARGIN,
        marginRight: 40 - MARGIN,
        background: color.navy,
        borderRadius: 12,
        padding: "40px 32px",
        fontFamily: font.mono,
        fontSize,
        lineHeight: 1.5,
        color: color.grayLight,
        opacity: o,
        transform: `translateY(${(1 - o) * 20}px)`,
      }}
    >
      {steps.map((step, i) => {
        const t = timings[i];
        // Lines that have not appeared yet are laid out but invisible, so the
        // card has its final size from the start and nothing moves.
        const shown = frame >= t.start;
        const cmd = step.capture.cmd;
        const typed = Math.max(0, Math.floor((frame - t.start) / T.typePerChar));
        const cursor = frame < t.outStart && Math.floor(frame / 15) % 2 === 0;
        const hl = ramp(frame, t.hlStart, T.highlightGrow);
        const hls = step.highlights ?? [];
        return (
          <div
            key={i}
            style={{ marginBottom: i < steps.length - 1 ? 24 : 0, opacity: shown ? 1 : 0 }}
          >
            <Line text={"  " + cmd} hl={hl} highlights={hls.filter((h) => h.line === "cmd")}>
              <Prompt />
              <span style={{ color: color.white }}>{cmd.slice(0, typed)}</span>
              {cursor ? <span style={{ background: color.blueLight }}> </span> : null}
              <span style={{ opacity: 0 }}>{cmd.slice(typed + (cursor ? 1 : 0))}</span>
            </Line>
            {outputLines(step).map((line, j) => {
              const lo = ramp(frame, t.outStart + j * T.perLine, T.lineFade);
              return (
                <div key={j} style={{ opacity: lo }}>
                  <Line text={line} hl={hl} highlights={hls.filter((h) => h.line === j)} />
                </div>
              );
            })}
          </div>
        );
      })}
    </div>
  );
};

// A small terminal card with a single command, typed in.
export const CommandCard: React.FC<{ command: string; start: number }> = ({ command, start }) => {
  const frame = useCurrentFrame();
  const o = ramp(frame, start, 10);
  const typed = Math.max(0, Math.floor((frame - start - 8) / T.typePerChar));
  return (
    <div
      style={{
        marginTop: 56,
        background: color.navy,
        borderRadius: 12,
        padding: "32px 32px",
        fontFamily: font.mono,
        fontSize: 32,
        color: color.white,
        whiteSpace: "pre",
        opacity: o,
      }}
    >
      <Prompt />
      {command.slice(0, typed)}
    </div>
  );
};
