// Actual macOS Installer and Velopack packages, including in-place upgrades.
// A process fixture stands in for media. This does not claim installed media shutdown.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { root, macosEnvironment, sha256 } from "./macos-runtime.mjs";
import { buildMacosInstaller } from "./macos-setup.mjs";
if (process.platform !== "darwin") throw new Error("Run on macOS.");
// Finder relaunch must not require Documents/Desktop privacy access merely to
// write fixture state. Production state lives in Application Support.
const output = realpathSync(
  mkdtempSync(join(tmpdir(), "podetelar-update-qualification-")),
);
const feed = join(output, "feed"),
  app = join(output, "stage/PodeTelar.app");
mkdirSync(join(app, "Contents/MacOS"), { recursive: true });
mkdirSync(join(app, "Contents/Resources"));
mkdirSync(feed);
const env = {
  ...macosEnvironment(),
  PODETELAR_UPDATE_FEED: feed,
  PODETELAR_MACOS_STATE_TEST: join(output, "state"),
};
const run = (file, args) =>
  execFileSync(file, args, { cwd: root, env, stdio: "inherit" });
run("cargo", [
  "build",
  "--locked",
  "--release",
  "--manifest-path",
  "apps/installed-launcher/Cargo.toml",
  "--features",
  "update-qualification",
]);
const binaries = join(root, "apps/installed-launcher/target/release");
copyFileSync(
  join(binaries, "podetelar-installed"),
  join(app, "Contents/MacOS/PodeTelarInstalled"),
);
copyFileSync(
  join(binaries, "update-fixture"),
  join(app, "Contents/MacOS/PodeTelar"),
);
const stamp = Date.now();
const title = `PodeTelar Update Fixture ${stamp}`;
const id = `PodeTelarMacUpdate${stamp}`;
const bundleId = `app.podetelar.update-fixture-${stamp}`;
const plist = readFileSync(join(root, "deploy/macos/Info.plist"), "utf8")
  .replace(
    "<string>PodeTelar</string>\n<key>CFBundlePackageType",
    "<string>PodeTelarInstalled</string>\n<key>CFBundlePackageType",
  )
  .replace("app.podetelar.desktop", bundleId)
  .replace(/<key>CFBundleURLTypes<\/key>.*\n/, "");
run("dotnet", ["tool", "restore"]);
const old = join(output, "old");
const manual = join(output, "manual");
for (const [build, directory] of [
  [1, old],
  [2, feed],
  [3, manual],
]) {
  writeFileSync(
    join(app, "Contents/Info.plist"),
    plist.replace(
      /<key>CFBundleVersion<\/key><string>[^<]+/,
      `<key>CFBundleVersion</key><string>${build}`,
    ),
  );
  run("dotnet", [
    "tool",
    "run",
    "vpk",
    "--",
    "pack",
    "--runtime",
    "osx-arm64",
    "--packId",
    id,
    "--packTitle",
    title,
    "--packVersion",
    `0.1.0-preview.${build}`,
    "--packDir",
    app,
    "--mainExe",
    "PodeTelarInstalled",
    "--channel",
    "osx-arm64",
    "--delta",
    "None",
    "--noInst",
    "--outputDir",
    directory,
  ]);
}
const installedApp = join(homedir(), "Applications", `${title}.app`);
const installed = join(installedApp, "Contents/MacOS");
const manifest = join(installedApp, "Contents/Resources/sq.version");
const events = join(output, "events.txt");
function makeInstaller(directory) {
  const unpacked = join(directory, "payload");
  mkdirSync(unpacked);
  const portable = readdirSync(directory).find((name) =>
    name.endsWith("-Portable.zip"),
  );
  assert.ok(portable, "Missing macOS portable bundle.");
  run("ditto", ["-xk", join(directory, portable), unpacked]);
  const pkg = join(directory, "Setup.pkg");
  buildMacosInstaller(join(unpacked, `${title}.app`), pkg);
  return pkg;
}
function install(pkg) {
  run("installer", [
    "-allowUntrusted",
    "-pkg",
    pkg,
    "-target",
    "CurrentUserHomeDirectory",
  ]);
}
async function launch(mode) {
  const child = spawn(join(installed, "PodeTelarInstalled"), [], {
    env: { ...env, UPDATE_FIXTURE_EVENTS: events, UPDATE_FIXTURE_MODE: mode },
    stdio: "ignore",
  });
  await new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      child.kill();
      reject(new Error("macOS update fixture timed out."));
    }, 45_000);
    child.on("error", reject);
    child.on("exit", (code) => {
      clearTimeout(timer);
      code === 0
        ? resolve()
        : reject(new Error(`macOS update fixture failed (${code}).`));
    });
  });
}
const cacheRoot = join(homedir(), "Library/Caches/velopack", id);
assert.ok(!existsSync(installedApp), "Fixture app path already exists.");
try {
  const oldSetup = makeInstaller(old);
  install(oldSetup);
  assert.match(readFileSync(manifest, "utf8"), /0\.1\.0-preview\.1/);
  await launch("later");
  assert.match(readFileSync(manifest, "utf8"), /0\.1\.0-preview\.1/);
  assert.match(readFileSync(events, "utf8"), /available\nready\nlater/);
  const metadata = JSON.parse(
    readFileSync(join(feed, "releases.osx-arm64.json")),
  );
  const full = metadata.Assets.find((asset) => asset.Type === "Full");
  const cache = join(cacheRoot, "packages", full.FileName);
  assert.equal(sha256(cache), full.SHA256.toLowerCase());
  writeFileSync(cache, "corrupted cached package");
  await launch("later");
  assert.equal(
    sha256(cache),
    full.SHA256.toLowerCase(),
    "Corrupted cache was not replaced with verified bytes.",
  );
  assert.match(readFileSync(manifest, "utf8"), /0\.1\.0-preview\.1/);
  await launch("restart");
  const deadline = Date.now() + 45_000;
  while (Date.now() < deadline) {
    if (
      existsSync(manifest) &&
      readFileSync(manifest, "utf8").includes("0.1.0-preview.2") &&
      readFileSync(events, "utf8").includes("updated")
    )
      break;
    await delay(250);
  }
  assert.match(readFileSync(manifest, "utf8"), /0\.1\.0-preview\.2/);
  assert.match(readFileSync(events, "utf8"), /restart\nupdated/);
  const obsolete = join(installedApp, "Contents/Resources/obsolete");
  writeFileSync(obsolete, "This file should be removed by a full upgrade.");
  install(makeInstaller(manual));
  assert.match(readFileSync(manifest, "utf8"), /0\.1\.0-preview\.3/);
  assert.ok(!existsSync(obsolete), "Setup left an obsolete file in the app.");
  install(oldSetup);
  assert.match(readFileSync(manifest, "utf8"), /0\.1\.0-preview\.3/);
} finally {
  rmSync(installedApp, { recursive: true, force: true });
  rmSync(cacheRoot, { recursive: true, force: true });
}
console.log(
  "PASS: native per-user installation, update download, Later, corrupted-cache recovery, explicit restart and relaunch, and a manual Setup upgrade. Media teardown is a separate check.",
);
