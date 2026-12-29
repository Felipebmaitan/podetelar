import { setTimeout as delay } from "node:timers/promises";
import { expect, test } from "@playwright/test";
import {
  backgroundAudioExclusions,
  nativeRequest,
  toneFixtures,
} from "./fixtures.js";

type AudioMetrics = {
  frames: number;
  tones: number[];
  windows: { second: number; tones: number[] }[];
};

test("desktop mix excludes Discord, VoiceMeeter and owned playback across process restarts", async ({}, testInfo) => {
  // Unrelated desktop sound can contain these frequencies. Enumerate before
  // starting the fixtures; keep the original rejection thresholds unchanged.
  const background = await backgroundAudioExclusions();
  const fixtures = toneFixtures(testInfo.outputPath("audio-applications"));
  let game = fixtures.game();
  let discord = fixtures.discord();
  const timers: ReturnType<typeof setTimeout>[] = [];
  let capture: ReturnType<typeof nativeRequest> | undefined;
  try {
    const mixer = fixtures.voicemeeter();
    await delay(1500);
    capture = nativeRequest("--qualify-audio", {
      choice: { mode: "desktop" },
      exclusions: background,
      seconds: 14,
      playback_tone: true,
    });
    timers.push(
      setTimeout(() => {
        game.kill();
        discord.kill();
        timers.push(
          setTimeout(() => {
            game = fixtures.game();
            discord = fixtures.discord();
          }, 700),
        );
      }, 5500),
    );
    const metrics = (await capture.result) as AudioMetrics;
    expect(mixer.exitCode).toBeNull();
    expect(metrics.frames).toBeGreaterThan(48000 * 12);
    expect(metrics.tones[0]).toBeGreaterThan(0.005);
    // Starting/stopping the game produces broadband transients. Measure tone
    // rejection in steady windows on both sides of the deliberate restart.
    const steady = metrics.windows.filter(
      ({ second }) => (second >= 2 && second <= 3) || second >= 10,
    );
    expect(steady.length).toBeGreaterThanOrEqual(4);
    for (const window of steady) {
      expect(window.tones[0]).toBeGreaterThan(0.005);
      expect(window.tones[1]).toBeLessThan(window.tones[0]! / 100);
      expect(window.tones[2]).toBeLessThan(window.tones[0]! / 100);
    }
    expect(metrics.windows.at(-1)!.tones[0]).toBeGreaterThan(0.005);
    expect(metrics.windows.at(-1)!.tones[1]).toBeLessThan(0.0002);
    capture = nativeRequest("--qualify-audio", {
      choice: { mode: "desktop" },
      exclusions: [...background, fixtures.application],
      seconds: 4,
    });
    const excluded = (await capture.result) as AudioMetrics;
    expect(excluded.frames).toBeGreaterThan(48000 * 3);
    expect(excluded.tones[0]).toBeLessThan(0.0002);
    expect(excluded.tones[1]).toBeLessThan(0.0002);
    console.log(
      "Windows application loopback: game captured, Discord/VoiceMeeter/owned playback fixtures excluded, restarted game recovered, explicit exclusion verified.",
    );
  } finally {
    for (const timer of timers) clearTimeout(timer);
    if (capture?.child.exitCode === null) capture.child.kill();
    fixtures.stop();
  }
});
