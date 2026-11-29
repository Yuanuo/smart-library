// Runs the Tauri CLI for `npm run tauri <command>`.
//
// The version is stamped with today's date only for a local `build`:
// installers and release artifacts carry the day they were made, while `dev`
// and the other commands leave the version files alone so they don't churn the
// working tree.
//
// CI must NOT stamp: tauri-action reads the version before the build and names
// the artifacts after it, and the release is driven by the pushed tag. The
// committed (already stamped) version is the one to build. GitHub Actions sets
// CI=true, so this also restores the documented "Actions runs tauri build
// directly" behaviour.
const { spawnSync } = require("node:child_process");
const path = require("node:path");

const appDir = path.resolve(__dirname, "..", "app");
const args = process.argv.slice(2);
// GitHub Actions sets both; check the exact value so a local `CI=false` still stamps.
const onCI = process.env.CI === "true" || process.env.GITHUB_ACTIONS === "true";

if (args[0] === "build" && onCI) {
  console.log("CI build: keeping the committed version (no stamping).");
} else if (args[0] === "build") {
  const stamp = spawnSync(process.execPath, [path.join(__dirname, "stamp-version.cjs")], {
    stdio: "inherit",
  });
  if (stamp.status !== 0) process.exit(stamp.status ?? 1);
}

const cli = require.resolve("@tauri-apps/cli/tauri.js", { paths: [appDir] });
const run = spawnSync(process.execPath, [cli, ...args], { stdio: "inherit", cwd: appDir });
process.exit(run.status ?? 1);
