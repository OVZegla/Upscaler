// The interface runs in the system's own web view: Safari's engine on macOS,
// Edge's on Windows. This used to target Electron's bundled Chromium, so syntax
// that older Macs cannot parse was left as is.
const targets = { safari: "13.1", chrome: "100" };

module.exports = {
  presets: [["next/babel", { "preset-env": { targets } }]],
};
