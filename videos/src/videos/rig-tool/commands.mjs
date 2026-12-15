// The commands shown in the rig-tool video. `npm run capture -- rig-tool`
// runs them and saves their output to public/captures/rig-tool.json.
//
// They run in order, in one throwaway home directory, so later commands see
// what earlier ones installed.
//
// `trim` may only drop lines or columns so the output fits the screen; never
// rewrite what rig prints.

export default {
  available: {
    cmd: "rig tool list --available",
    // Drop the homepage column, it does not fit on a phone screen.
    trim: (out) => out.split("\n").map((l) => l.slice(0, 54).trimEnd()).join("\n"),
  },
  install: { cmd: "rig tool install bin:air bin:pandoc" },
  airVersion: { cmd: "air --version" },
  list: { cmd: "rig tool list" },
  run: { cmd: "rig tool run bin:pandoc@3.8 --version | head -1" },
};
