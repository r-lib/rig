import React, { useEffect, useState } from "react";
import { AbsoluteFill, continueRender, delayRender, Sequence, staticFile } from "remotion";
import {
  Body,
  CommandCard,
  Eyebrow,
  Headline,
  PositLogo,
  Header,
  TerminalCard,
  terminalFontSize,
} from "./components";
import type { Scene } from "./types";
import { color, MARGIN } from "./theme";
import { sceneDuration, stepTimings, T } from "./timing";

export const totalDuration = (scenes: Scene[]) =>
  scenes.reduce((s, sc) => s + sceneDuration(sc), 0);

const fontCss = `
@font-face {
  font-family: "Open Sans";
  src: url(${staticFile("fonts/OpenSans.ttf")}) format("truetype");
  font-weight: 300 800;
}
@font-face {
  font-family: "Source Code Pro";
  src: url(${staticFile("fonts/SourceCodePro.ttf")}) format("truetype");
  font-weight: 200 900;
}`;

const useFonts = () => {
  const [handle] = useState(() => delayRender("Loading fonts"));
  useEffect(() => {
    Promise.all([
      document.fonts.load('300 84px "Open Sans"'),
      document.fonts.load('400 44px "Open Sans"'),
      document.fonts.load('600 50px "Open Sans"'),
      document.fonts.load('400 28px "Source Code Pro"'),
    ]).then(() => continueRender(handle));
  }, [handle]);
};

// Content sits above the vertical center: the free space is split 1:2
// between the gaps above and below it.
const Page: React.FC<{ children: React.ReactNode }> = ({ children }) => (
  <div
    style={{
      position: "absolute",
      top: 160,
      bottom: 260,
      left: MARGIN,
      right: MARGIN,
      display: "flex",
      flexDirection: "column",
    }}
  >
    <div style={{ flex: 1 }} />
    {children}
    <div style={{ flex: 2 }} />
  </div>
);

const SceneView: React.FC<{ scene: Scene; termFont: number }> = ({ scene, termFont }) => {
  if (scene.kind === "title") {
    return (
      <>
        <Page>
          <Eyebrow text={scene.eyebrow} />
          <Headline text={scene.headline} size={96} />
          <Body text={scene.body} start={12} />
        </Page>
      </>
    );
  }
  if (scene.kind === "terminal") {
    return (
      <>
        <Page>
          <Eyebrow text={scene.eyebrow} />
          <Headline text={scene.headline} />
          <TerminalCard
            steps={scene.steps}
            timings={stepTimings(scene.steps)}
            start={T.intro}
            fontSize={termFont}
          />
        </Page>
      </>
    );
  }
  return (
    <>
      <Page>
        <Headline text={scene.headline} start={0} size={96} />
        <CommandCard command={scene.command} start={8} />
        <Body text={scene.body} start={30} />
      </Page>
    </>
  );
};

export const Video: React.FC<{ scenes: Scene[] }> = ({ scenes }) => {
  useFonts();
  // One terminal font size for the whole video, so it does not jump
  // between scenes.
  const termFont = terminalFontSize(
    scenes.flatMap((sc) => (sc.kind === "terminal" ? sc.steps : [])),
  );
  let from = 0;
  return (
    <AbsoluteFill style={{ background: color.white }}>
      <style>{fontCss}</style>
      {scenes.map((scene, i) => {
        const d = sceneDuration(scene);
        const seq = (
          <Sequence key={i} from={from} durationInFrames={d}>
            <SceneView scene={scene} termFont={termFont} />
          </Sequence>
        );
        from += d;
        return seq;
      })}
      {/* Outside the scenes, so they stay in place across the cuts. */}
      <Header start={0} />
      <PositLogo start={0} />
    </AbsoluteFill>
  );
};
