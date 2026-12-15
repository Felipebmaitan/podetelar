# macOS Apple Silicon

Download the macOS **Setup.pkg** from [GitHub Releases](https://github.com/Felipebmaitan/podetelar/releases/latest).
Open it in Finder and follow macOS Installer. Launch **PodeTelar** from your
home folder's Applications directory (`~/Applications`). Setup installs for
your user without administrator credentials. To migrate from a previous disk
image, quit PodeTelar, eject the image, and run Setup. For older releases that
only provide a DMG, drag PodeTelar to Applications before ejecting the image.
If you already have PodeTelar in the shared `/Applications` folder, you can keep
using its in-app updater. To switch to the per-user installation, quit PodeTelar
and move the old app bundle to Trash before running Setup.
macOS may show a Gatekeeper prompt for unsigned previews. See
[Apple's Gatekeeper guidance](https://support.apple.com/en-us/102445).

The macOS port targets Apple Silicon (`arm64`) and macOS 14 or newer. It uses
ScreenCaptureKit for display and window capture, private CoreAudio process taps
for application audio on macOS 14.2 and newer,
GStreamer's hardware-only VideoToolbox H.264/HEVC encoders, a pinned WebRTC decoder
adapter requiring hardware VideoToolbox sessions, and output-only WebRTC/CoreAudio
playback. AV1 receive (8-bit Main profile) is advertised only when VideoToolbox
reports hardware support; AV1 encoding is unavailable. Older chips without an
AV1 hardware decoder advertise H.264/HEVC instead. There is no
software encoder fallback. Actual supported modes are checked when capture starts;
this does not establish 4K120 or every M-series chip's performance.

The Finder application launches a native GUI without a terminal. Its media UI
has a nested application bundle so macOS can identify its window and permissions
independently of the outer update/link host. Remembered Discord logins are
stored in owner-only (`0600`) per-server files under
`~/Library/Application Support/PodeTelar/credentials/` instead of the legacy
login Keychain, avoiding repeated password prompts on ad-hoc signed updates.
Users upgrading from a previous Keychain-backed build sign in once; the earlier
server login expires after 30 days or can be revoked from the Discord dashboard.
Launch Services
routes `podetelar://` invitations through the app host and the authenticated
local activation bridge. Screen sharing and screen subscriptions use explicit
controls. Use **Share camera** in the room dock to share your default camera, or
open **Camera settings** to pick a device and see a mirrored local preview.
Allow camera access when macOS asks. If you previously denied it, enable
PodeTelar under **System Settings → Privacy & Security → Camera**, then try
again. Camera sharing sends video only. Live cameras are subscribed
automatically when the hardware and watching allowance permit. Watching or
using a camera does not require screen access.

Choose **Share screen → Allow screen sharing** to request access. **Open System
Settings** goes to Privacy & Security → Screen & System Audio Recording. Enable
PodeTelar in the screen section, then return to the app or click **Check again**.
Choose the source before starting the stream. If macOS requests a restart,
quit and reopen PodeTelar.

An enabled switch can refer to an older build. If access still fails, quit
PodeTelar, remove its stale entry with **−**, use **+** to select the installed
PodeTelar.app in your Applications folder, then reopen it. A first grant after
switching from an ad hoc build may be necessary. macOS can also request
periodic reconfirmation.

Resizing a
shared window, minimizing it, switching Spaces, or entering fullscreen
transitions that preserve the window ID keeps the share alive while fitting
resized frames into the negotiated stream (apps that replace the window with a
separate fullscreen presentation window, such as Keynote or PowerPoint, are not
followed automatically). Capture never opens a
microphone. Audio capture taps the selected CoreAudio clients, including
registered clients that are temporarily idle. The filter is designed to exclude
PodeTelar, Discord, and their child processes. On macOS 14.0 and 14.1, or without a readable
CoreAudio process list, sharing continues without audio. Window audio includes
eligible descendants of the shared window. When a process has launchd as its
parent, PodeTelar checks the user’s launchd job list to distinguish a managed
job from a helper left behind by an exited application. Unverifiable processes
are omitted. Audio pauses while a narrower filter takes effect.
When macOS asks to capture system audio, video continues while you decide.
If access is denied, check System Settings → Privacy & Security → Screen &
System Audio Recording. The app retries audio without restarting video.
Changing the output format can briefly mute audio while the app rebuilds
its private 48 kHz stereo device.
Exclusion, actual output and physical A/V timing
require separate measurements.

Local media qualification used an Apple M5 Pro on macOS 27.0.1: actual display/window
capture, H.264/HEVC hardware transport, stereo receive and AV1 hardware receive
passed, including Stop/rewatch traffic checks. GUI launch, invitation join and AV1
rendering were observed. These results do not establish macOS 14, other M-series
chips, physical A/V timing or 4K120 behavior. Actual Discord exclusion and alternate
output-device recovery remain unqualified. GUI capture after granting its separate
recording permission and installation/update on a fresh Mac also remain unverified.

## Development and checks

Use Node 24, the pinned Rust 1.95 toolchain, Apple's command-line developer tools,
`pkgconf` and .NET 8 for packaging. All commands run noninteractively.

```sh
npm ci
npm run native:setup
npm run check
npm run native:check
npm run native:test
cargo clippy --locked --manifest-path apps/installed-launcher/Cargo.toml -- -D warnings
cargo test --locked --manifest-path apps/installed-launcher/Cargo.toml
npm run native:qualify
INSTALLER_BUILD_NUMBER=1 npm run native:package:macos
node scripts/qualify-macos-updates.mjs
```

`native:setup` verifies and extracts the official pinned GStreamer 1.28.8 runtime
and development installers into `.local`, without installing a shared framework or
requiring administrator privileges. The macOS commands select that SDK and a
curated plugin directory. Release builds disable Rust's stripping path because
Rust 1.95 can produce dylibs rejected by macOS 27's loader; see
[upstream issue](https://github.com/rust-lang/rust/issues/157750).

A clean committed checkout is required for a release. `--qualification` permits
an explicitly marked local test artifact. Packages include the allowlisted
runtime's complete dependency closure, license texts, original source archives,
Cerbero recipes, Rust/WebRTC notices and source provenance. Packaging rejects
unqualified libraries, missing notices, wrong architectures and libraries whose
minimum OS exceeds macOS 14. The app has no Homebrew or shared GStreamer runtime
requirement. LGPL dynamic libraries remain replaceable; re-sign a locally modified
bundle ad hoc after replacement.

`qualify-macos-media.mjs` requires an isolated, reachable local API/SFU and screen
recording permission. It uses the newest locally packaged app by default. Set
`MACOS_TEST_APP` for an explicit bundle, `MACOS_TEST_ORIGIN` for the API, and
`MACOS_TEST_SOURCE_KIND=window` to exercise a window. Pass the local `.env` using
Node's `--env-file=.env`; invitations remain in memory and child stdin. It verifies
native H.264/HEVC hardware decode, publication, Stop watching traffic and rewatch.
Window checks use the actual source resolution instead of assuming a display
scale. `MACOS_TEST_SOURCE_KIND=pattern` explicitly tests hardware codecs without
screen capture, for example when the display is asleep; it does not qualify
ScreenCaptureKit behavior.
`node --env-file=.env scripts/qualify-macos-capture.mjs` additionally creates an
owned changing window and stereo source and requires real CoreAudio output.
`node scripts/qualify-macos-exclusions.mjs` checks a short sound from an idle
selected window, an initially quiet desktop,
late application capture, excluded application launch/restart and a helper
orphaned before discovery using distinct real tones. Set `MACOS_TEST_APP` for a
packaged app or run a release build with a current development helper.

For actual hardware AV1 receive qualification, create a local test fixture using
an external FFmpeg build with SVT-AV1, then build the explicit qualification
sender. Neither that encoder nor the qualification sender is bundled in releases:

```sh
ffmpeg -y -f lavfi -i testsrc2=size=1280x720:rate=30 -frames:v 600 \
  -c:v libsvtav1 -preset 12 -crf 38 -g 30 -svtav1-params pred-struct=1 \
  -pix_fmt yuv420p -f ivf .local/macos/av1-fixture.ivf
node scripts/native.mjs build-fixtures
node --env-file=.env scripts/qualify-macos-av1.mjs
```

This sends the pre-encoded AV1 stream through the real SFU to the latest packaged
receiver, requiring hardware decode, frames delivered to the native consumer, Stop watching
and rewatch.
It does not qualify AV1 encoding on the Mac. Packaging also compares the built
app's decoder set with a separate VideoToolbox query and rejects software AV1
advertisement or any AV1 encoder. Hosted runners exercise their actual reported
capability set, including absence of hardware AV1.
The updater qualifier installs a process fixture with macOS Installer in the
current user's Applications directory. It checks Later, corrupted cache
replacement, in-app restart and relaunch, and a manual Setup upgrade.
Neither fixture substitutes for physical speaker/display timing or a fresh Mac.

## GitHub releases and updates

The `macOS Apple Silicon` workflow runs on `macos-15` ARM64 for relevant PRs and
workflow dispatch. Every published GitHub release builds the tagged source and
attaches Setup (`.pkg`), full `.nupkg`, `releases.osx-arm64.json`, macOS manifest and
`SHA256SUMS-macos`. The tag must match `package.json` (`vX.Y.Z`). Run numbers create
increasing internal preview versions. Existing Windows assets and the `preview`
feed are preserved; macOS uses package ID `PodeTelarMac` and channel `osx-arm64`.

Updates check the public GitHub repository. Download and restart are explicit;
Later leaves the current version installed. The launcher verifies the full
package's size and SHA-256, waits for the media process to exit, then invokes
Velopack's macOS replacement helper. No invitation is passed to the updater.

Published previews use a persistent, self-signed code signing certificate for
both the host and the media app. This keeps their code requirements stable
across builds. It does not confer Gatekeeper trust or notarization. The Setup
installer remains unsigned. PR and manual test builds use ad hoc signatures.
Release CI requires the encrypted Actions secret `MACOS_PREVIEW_P12` (base64
PKCS#12, import passphrase `preview`, with confidentiality provided by Actions
secrets). Keep the private key out of source and artifacts. Rotation requires
updating the pinned certificate fingerprint and can invalidate existing grants.
For Developer ID distribution, set `MACOS_SIGN_IDENTITY` to the Developer ID
Application identity, `MACOS_INSTALLER_SIGN_IDENTITY` to the Developer ID
Installer identity, and `MACOS_NOTARY_PROFILE` to an existing notarytool
Keychain profile. The packager notarizes and staples the app used by the update
feed, then signs, notarizes and staples Setup. GitHub Actions has no Apple Developer ID credentials. GitHub-hosted builds do not qualify GPU capture,
permissions, audible output or a fresh-machine Gatekeeper/update experience.
