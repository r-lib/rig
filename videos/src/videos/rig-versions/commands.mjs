// The commands shown in the rig-versions video. `npm run capture --
// rig-versions` runs them and saves their output to
// public/captures/rig-versions.json.
//
// They run in order, in one throwaway home directory, so later commands see
// what earlier ones installed.
//
// `trim` may only drop lines or columns so the output fits the screen; never
// rewrite what rig prints.

// Keep only rig's own summary lines of `rig add`: drop the long download
// line and the output of the pak installation that rig runs in R.
const addTrim = (out) =>
  out
    .split("\n")
    .filter((l) => /^(This is R|Updating R-|Adding R-|Registered)/.test(l))
    .join("\n");

// Drop the release nickname from `R --version`, so the line fits.
const versionTrim = (out) => out.replace(/ -- ".*"$/, "");

export default {
  release: { cmd: "rig add release", trim: addTrim },
  oldrel: { cmd: "rig add oldrel", trim: addTrim },
  patch: { cmd: "rig add 4.6.1", trim: addTrim },
  x86: { cmd: "rig add -a x86_64 release", trim: addTrim },
  list: { cmd: "rig ls" },
  // Not shown, for checking the quick link names.
  links: { cmd: "ls ~/.local/bin" },
  run1: { trim: versionTrim, cmd: "R-4.6.2 --version | head -1" },
  run2: { trim: versionTrim, cmd: "R-4.6.1 --version | head -1" },
  run3: { cmd: "R-4.6.2-x86_64 -s -e 'R.version$platform'" },
  default: { cmd: "rig default 4.6.1" },
  showDefault: { trim: versionTrim, cmd: "R --version | head -1" },
};
