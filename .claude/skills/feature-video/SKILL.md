---
name: feature-video
description: >-
  Make a short (under one minute) Posit-branded video about a rig feature:
  a vertical 1080x1920 video with title, terminal and end scenes, showing
  real rig output, rendered with Remotion from videos/. Use when the
  user asks for a video, short, clip, or reel about a rig command or
  feature, e.g. "make a video about rig proj", "add a short for rig audit",
  or wants to change, re-capture or re-render an existing feature video.
---

# Feature videos for rig

Each video is a short sequence of scenes, rendered from code with Remotion.
The terminal text is real rig output, captured by running the commands, so
a video can be re-captured and re-rendered when rig changes. There is no
screen recording.

Everything lives in `videos/`:

| Path | What it is |
|---|---|
| `src/videos/<name>/commands.mjs` | The commands a video shows. |
| `src/videos/<name>/scenes.ts` | The story: the list of scenes. |
| `public/captures/<name>.json` | Captured output. Generated, do not edit. |
| `src/index.tsx` | Registers every video as a composition. |
| `src/types.ts` | Scene, Step and Highlight types. |
| `src/components.tsx`, `src/Video.tsx` | Layout and animation, shared by all videos. |
| `src/timing.ts` | Typing speed, pauses and holds, in frames at 30fps. |
| `src/theme.ts` | Posit brand colors and fonts. |
| `capture.mjs`, `render.mjs` | `npm run capture -- <name>`, `npm run render -- <name>`. |

Output goes to `videos/out/<name>.mp4` (ignored by git). `make videos`
re-captures and re-renders every video.

## Making a new video

1. **Pick one feature and three or four points.** About 30 seconds:
   a title scene, two or three terminal scenes, an end scene. Read the
   command's help (`src/help/<command>.md`) and its `NEWS.md` entry for what
   to show.

2. **Make sure the release build is current.** The capture uses
   `target/release/rig`. Run `cargo build --release` if the feature changed.

3. **Write `src/videos/<name>/commands.mjs`.** Copy
   `src/videos/rig-versions/commands.mjs`. Each key is one command. The
   commands run in order in one throwaway home directory in user mode
   (`RIG_MODE=user`), so later commands see what earlier ones installed.
   They never touch the user's own setup.
   - Keep every output line at most about 54 characters, or the font gets
     small. Use `trim` for that, but `trim` may only drop lines or columns.
     Never rewrite or invent output.
   - Prefer commands with short output. `| head -n` is fine, it shows on
     screen.

4. **Capture:** `cd videos && npm run capture -- <name>`. Read the
   printed output and check it is what the video should show. The
   commands need network access to GitHub and other download hosts; in a
   sandbox, list them in the command's allowed domains. Downloads are
   cached in `videos/.work/cache`.

5. **Write `src/videos/<name>/scenes.ts`.** Copy
   `src/videos/rig-versions/scenes.ts`, import the new capture file and refer
   to captures as `c.<key>`. Scene kinds:
   - `title`: eyebrow (the command name), headline (the reader's outcome,
     one sentence), body (one short line), `seconds` (4 is good).
   - `terminal`: eyebrow, headline, and `steps`. Each step is one capture
     plus optional `highlights`: `{ line: "cmd" | <output line index>,
     text }`. The first occurrence of `text` gets an orange underline.
     Underline the one or two things the scene is about. The scene length
     follows from the command and output lengths.
   - `end`: headline ("Try rig <cmd>"), a command to try, a body line
     with where to read more (`rig.r-lib.org`).
   - Every scene has a `narration` field: the script for a later voice
     recording, one or two sentences that match the scene. It is not shown.

6. **Register it** in `src/index.tsx`: import the scenes and add them to
   `videos` under `<name>`.

7. **Check:** `npx tsc -p .` must pass.

8. **Look at stills before rendering everything.** Render a few frames,
   for example the end of each scene:

   ```sh
   npx remotion still src/index.tsx <name> /path/f.png --frame=<n> \
     --scale=0.5 \
     --browser-executable="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
   ```

   `npx remotion compositions src/index.tsx` prints the total length in
   frames. The first frame of each scene is blank (everything fades in),
   so do not pick that one. Join stills side by side with ffmpeg `hstack`
   and look at them. Check that underlines sit under the right text, that
   nothing is cut off, and that the text is large enough.

9. **Render:** `npm run render -- <name>`. Then make a contact sheet of the
   finished file and look at it:

   ```sh
   ffmpeg -v error -y -i out/<name>.mp4 \
     -vf "fps=1/2.5,scale=270:-1,tile=6x2" -frames:v 1 /path/sheet.png
   ```

Chrome does not start inside the Claude Code sandbox ("Operation not
permitted"), so `remotion still` and `npm run render` must run outside it.
Say so to the user when you do that. `render.mjs` uses the installed Google
Chrome, so Remotion does not need to download its own browser.

First-time setup, if `videos/node_modules` is missing:
`npm install` in `videos`. If npm complains about its cache folder
under a sandbox, pass `--cache <scratch dir>`.

## Design rules

The videos follow the Posit brand. Load the `posit-brand` skill when
changing the look, and keep these:

- White background. In the top left corner of every scene sits the rig
  mark (`public/rig-mark.svg`, from `logo/posit/rig-mark-6.svg`), as tall
  as the Posit logo, with "https://rig.r-lib.org" next to it in gray Open
  Sans (`Header` in `src/components.tsx`). To their right, centered on
  the mark, a thin Posit Blue wave band runs to the right edge: a row of
  small half ellipses, like the waves in the rig mark, filled below
  (`WaveBand`). The approved
  Posit full-color logo sits small in the bottom right corner, with clear
  space of at least half its symbol height. All of these fade in once and
  do not move. Never redraw, animate or recolor them, never
  put them into a lockup together, and put no text near the Posit logo.
- Eyebrow: Source Code Pro, uppercase, Posit Blue. Headline: Open Sans
  Light, sentence case, flush left. Body: Open Sans Regular, gray
  `#717171`.
- Terminal card: navy `#111C26`, 12px radius, Source Code Pro. The font
  size adapts to the longest line in any terminal scene of the video
  (`terminalFontSize()` in `src/components.tsx`), so all scenes use the
  same size.
- Orange is only for the underlines. Never orange text.
- Quiet motion: short fades and eases (150-400ms). No bounce.
- No mascots, characters or faces. No AI-generated photos.
- No voice-over and no music unless creative has approved the voice and
  the music is licensed. The videos are silent; the on-screen text carries
  the message.
- Leave time to read: there is a 1.5 second hold after each result
  (`T.hold`). Viewers said Hadley's S7 video moved too fast, so do not
  shorten it to fit a time limit; cut a scene instead.

Copy: plain, short sentences, no emoji, no hype words. Describe what the
reader gets ("Install several tools with one command"). No full stop at
the end of headlines and body lines; captured terminal output stays as
rig prints it.

## When handing back a video

Give the output path, the scene list, and anything that could not follow
the rules. End with the brand review note: the video needs review by
creative/marketing in #AI-creative-review before it is published, and
list the voice (none), music (none), logos (Posit full-color and the rig
mark) and customer content (none).
