import { execFileSync } from "node:child_process";
import { mkdirSync, writeFileSync } from "node:fs";
import { basename, dirname, join } from "node:path";

export function buildMacosInstaller(
  app,
  pkg,
  { identity, notaryProfile } = {},
) {
  const run = (command, args) =>
    execFileSync(command, args, { stdio: "inherit" });
  const plist = join(app, "Contents/Info.plist");
  const field = (key) =>
    execFileSync("plutil", ["-extract", key, "raw", plist], {
      encoding: "utf8",
    }).trim();
  const bundleId = field("CFBundleIdentifier");
  const version = field("CFBundleVersion");
  if (!/^[\w.-]+$/.test(bundleId) || !/^\d+(\.\d+)*$/.test(version))
    throw new Error("Invalid macOS installer bundle identifier or version.");
  const id = `${bundleId}.installer`;
  const work = join(dirname(pkg), "installer");
  mkdirSync(work);
  const components = join(work, "components.plist");
  // Keep installation at the fixed user-local path even if Finder knows about
  // a copy in /Applications or on a mounted disk image.
  writeFileSync(
    components,
    `<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><array><dict>
  <key>RootRelativeBundlePath</key><string>${basename(app)}</string>
  <key>BundleIsRelocatable</key><false/>
  <key>BundleHasStrictIdentifier</key><true/>
  <key>BundleIsVersionChecked</key><true/>
  <key>BundleOverwriteAction</key><string>upgrade</string>
</dict></array></plist>
`,
  );
  run("pkgbuild", [
    "--root",
    dirname(app),
    "--component-plist",
    components,
    "--identifier",
    id,
    "--version",
    version,
    "--install-location",
    "/Applications",
    join(work, "app.pkg"),
  ]);
  const distribution = join(work, "distribution.xml");
  writeFileSync(
    distribution,
    `<?xml version="1.0" encoding="UTF-8"?>
<installer-gui-script minSpecVersion="2">
  <title>PodeTelar</title>
  <domains enable_anywhere="false" enable_currentUserHome="true" enable_localSystem="false"/>
  <options customize="never" hostArchitectures="arm64"/>
  <volume-check><allowed-os-versions><os-version min="14.0"/></allowed-os-versions></volume-check>
  <choices-outline><line choice="app"/></choices-outline>
  <choice id="app" visible="false"><pkg-ref id="${id}"/></choice>
  <pkg-ref id="${id}" version="${version}">app.pkg</pkg-ref>
  <pkg-ref id="${id}"><must-close><app id="${bundleId}"/><app id="app.podetelar.media"/></must-close></pkg-ref>
</installer-gui-script>
`,
  );
  run("productbuild", [
    "--distribution",
    distribution,
    "--package-path",
    work,
    ...(identity ? ["--sign", identity] : []),
    pkg,
  ]);
  if (notaryProfile) {
    run("xcrun", [
      "notarytool",
      "submit",
      pkg,
      "--keychain-profile",
      notaryProfile,
      "--wait",
    ]);
    run("xcrun", ["stapler", "staple", pkg]);
    run("xcrun", ["stapler", "validate", pkg]);
    run("spctl", ["--assess", "--type", "install", pkg]);
  }
}
