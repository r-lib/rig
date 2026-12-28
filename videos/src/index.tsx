import React from "react";
import { Composition, registerRoot } from "remotion";
import { FPS, H, W } from "./theme";
import type { Scene } from "./types";
import { totalDuration, Video } from "./Video";
import { scenes as rigTool } from "./videos/rig-tool/scenes";
import { scenes as rigVersions } from "./videos/rig-versions/scenes";

// Every video, by name. The name is the composition id, the folder under
// src/videos/ and the capture file under public/captures/.
const videos: Record<string, Scene[]> = {
  "rig-tool": rigTool,
  "rig-versions": rigVersions,
};

const Root: React.FC = () => (
  <>
    {Object.entries(videos).map(([id, scenes]) => (
      <Composition
        key={id}
        id={id}
        component={Video}
        defaultProps={{ scenes }}
        durationInFrames={totalDuration(scenes)}
        fps={FPS}
        width={W}
        height={H}
      />
    ))}
  </>
);

registerRoot(Root);
