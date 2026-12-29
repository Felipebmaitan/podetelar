# Windows application audio

The app derives audio from the selected video source. A window selects only that
window's process tree, including descendants using another executable. Independent
instances using the same executable are not included. Windows cannot separate
windows or browser tabs that share an audio process. Reopening an application can
replace its window/process identity; select the new window before sharing again.

A monitor selects the approved desktop application mix, with a maximum of 16
captured process trees. Discord, Discord PTB/Canary and their descendants are
always excluded, as are PodeTelar's process tree, other official publisher
instances (including different portable versions), and processes using this
instance's exact executable path. Native watched-stream audio stays out of the mix. No microphone device is acquired. Audio routed
into another application's output, such as monitored microphone audio, is still
that application's output. System sounds without an attributable process and
inaccessible/protected processes are omitted; this is not an unfiltered system mix.

PodeTelar excludes NVIDIA Broadcast and VoiceMeeter (Standard, Banana and
Potato) by executable name, along with their child processes. Even when Discord
is muted on the mixer's virtual output, the headphone mix can contain both
Discord and the game. Adding that mix to the game's own audio would send the
game twice and return viewers' voices. The game's own audio session remains
eligible even on a virtual device. Audio available only through an excluded
mixer is omitted.

If you hear your voice returning during a monitor share, have the publisher
share the game window instead. If that stops the echo, check for other apps
monitoring the call. A renamed mixer or another app replaying the call can
still enter the desktop mix.

There is no audio-source selector in the UI. The lower-level executable-path and
exclusion modes remain available to diagnostic fixtures. Application loopback
requires Windows build 20348 or newer (normally Windows 11 on desktop). Discovery
and capture failures never fall back to capturing an unfiltered endpoint.

## Capture and lifecycle

Each approved process tree gets its own WASAPI process loopback through GStreamer. The pipeline converts to 48 kHz, two-channel PCM and mixes in a common live clock. LiveKit encodes Opus with a 192 kbps target and DTX disabled; the SFU forwards it without decoding. Echo cancellation, voice noise suppression and automatic gain control remain off so they do not alter game/music audio.

Windows process loopback uses a virtual capture client with PCM conversion. The
publisher does not use the Windows microphone format or require the physical
render endpoint to run at the stream's 48 kHz rate.

The application discovers sessions across active render endpoints and deduplicates ancestor/descendant captures. A PID plus creation time identifies a capture, and an owned process handle prevents that PID from being recycled while its loopback is alive. Unknown identities are never eligible. A protected descendant makes the whole ancestor tree ineligible, since Windows' process-tree capture cannot subtract that descendant.

Discovery refreshes every 500 ms. A render endpoint that disappears during a
session query is skipped until the next refresh. A changed set is rebuilt after
closing the old captures and clearing queued PCM; a short audio gap can occur on application or routing changes. Discord restarts do not become eligible, including when its version directory changes. Newly appearing applications can enter Desktop mix; an application selection remains restricted to its executable path. An application moving to a different executable path needs a new selection. Capture/discovery failure stops the sharing group with an error instead of publishing an unfiltered mix.

Audio and video share a cancellation lease. Stop, Leave, closing the publisher, a terminal disconnect, or failure to recover either publication ends both pumps. Stop waits for native capture release before network cleanup. Queues and the SDK audio buffer are bounded. No raw PCM or desktop recording is written to disk or sent to the app server.

The lease disables retained RTC tracks on cancellation, and late publication/republication of a disabled track is removed. Stop resolves the current IDs from the stable track handles, because full reconnects replace publication IDs. Stopping during recovery, or finding an owned publication left after cleanup, closes the media identity to prevent a delayed republish; joining again is then required.

## Windows playback

PodeTelar first tries WebRTC's direct output. If that renderer cannot open the
selected endpoint or stops requesting audio, the app sends the same WebRTC mix
through a bounded GStreamer connection to that endpoint. This path negotiates a
shared-mode format and converts the 48 kHz stereo mix as needed. Stream volume
and mute still apply in the WebRTC mixer before either output receives PCM.

## Verification

`npm run native:test` exercises selection, exclusions, restarts, PID reuse and
protected descendant rules. With the native runtime and a working audio endpoint,
`npm run native:e2e -- audio.spec.ts` checks actual process loopbacks using quiet
generated tones. A `voicemeeterpro_x64.exe` fixture plays a second copy of the
Discord tone (880 Hz) alongside the game (440 Hz) and native playback (1320 Hz).
The game and Discord fixtures restart during capture. Rejection is measured in
steady windows to avoid restart clicks. A second capture excludes the game
explicitly. Only bounded spectral summaries are returned. No recording is
retained or uploaded.

`native-room.spec.ts` sends the generated game fixture through the actual SFU and
native receiver. Its left/right tones differ (440/660 Hz), allowing channel
separation to be measured. Separate Discord (880 Hz) and VoiceMeeter (1320 Hz)
tones check for leakage. In both tests the mixer fixture measures its own
process loopback to confirm it rendered its tone during the test. The room
suite also checks explicit RTP subscription traffic stopping and rewatch.
These tests use named processes. To verify a real
VoiceMeeter setup, route Discord and a game to the publisher's headphones on
separate strips, then share the monitor. A viewer speaking in Discord should
hear the game once and no return of their own voice through the share. Repeat
after restarting the mixer.

`output-recovery.spec.ts` exercises the normal output and the conversion path
through the actual SFU and a Windows render endpoint. The conversion case uses
a 192 kHz tone source and checks audible output through process loopback across
output loss, mute and recovery. Qualifying a physical 192 kHz endpoint also
requires setting the Windows output mix format to 192 kHz on suitable hardware.

The explicit diagnostic commands `native:run -- --audio-apps` and `native:run -- --qualify-audio` can reveal application names/paths or capture local audio into a transient analysis buffer. Do not paste application inventories into public logs. The audio qualification command accepts bounded JSON on stdin, runs at most 20 seconds and emits aggregate counters/spectral measurements only. It never uploads PCM.

Primary references: [Microsoft process loopback](https://learn.microsoft.com/en-us/samples/microsoft/windows-classic-samples/applicationloopbackaudio-sample/), [GStreamer WASAPI process modes](https://gstreamer.freedesktop.org/documentation/wasapi2/wasapi2src.html), [GStreamer live audio mixing](https://gstreamer.freedesktop.org/documentation/audiomixer/audiomixer.html).
