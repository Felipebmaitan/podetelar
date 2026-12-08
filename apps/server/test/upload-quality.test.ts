import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { test } from "node:test";
import { parseUploadWindows, UploadQuality } from "../src/upload-quality.js";

const room = "x".repeat(22);
const direct = "11111111-1111-4111-8111-111111111111";
const relayed = "22222222-2222-4222-8222-222222222222";
const device = "pc1_" + "a".repeat(64);
const start = 1_780_000_000_000;

function frame(participant: string, route: string, at: number, lost = 10) {
  return Object.entries({
    ended_ms: at,
    duration_ms: 5000,
    packets: 1000,
    lost,
    bytes: 250000,
    rtt_ms: 80,
    jitter_us: 22000,
  })
    .map(
      ([field, value]) =>
        `podetelar_screen_upload_window{field="${field}",participant="${participant}",room="podetelar_${room}",route="${route}"} ${value}`,
    )
    .join("\n");
}

test("keeps one window per route and interval and compares sessions of the same PC", () => {
  const db = new DatabaseSync(":memory:");
  try {
    db.exec(`CREATE TABLE usage_users (
      id TEXT PRIMARY KEY, room TEXT, name TEXT, admitted_at INTEGER, device_id TEXT
    )`);
    const admit = db.prepare("INSERT INTO usage_users VALUES (?, ?, ?, ?, ?)");
    admit.run(direct, room, "Publisher", start, device);
    admit.run(relayed, room, "Publisher renamed", start, device);

    const quality = new UploadQuality(db);
    const at = start + 5000;
    quality.noteCloudflareOffer(relayed, start + 1000);
    const first = parseUploadWindows(frame(direct, "udp", at));
    const second = parseUploadWindows(frame(relayed, "turn", at, 40));
    quality.record([...first, ...second], at);
    quality.record([...first, ...second], at + 1000);
    quality.record(
      parseUploadWindows(frame(direct, "udp", at + 1000)),
      at + 1000,
    );
    const rows = quality.report(7, at + 1000).rows;
    assert.equal(rows.length, 2);
    const udp = rows.find((row) => row.route === "udp");
    const turn = rows.find((row) => row.route === "turn");
    assert.equal(udp?.deviceKey, device);
    assert.equal(turn?.deviceKey, device);
    assert.deepEqual(udp, {
      deviceKey: device,
      displayName: "Publisher",
      route: "udp",
      cloudflareOffered: false,
      windows: 1,
      observedMs: 5000,
      uploadedBytes: 250000,
      lossFraction: 0.01,
      highLossWindows: 0,
      rttMs: 80,
      jitterMs: 22,
    });
    assert.equal(turn?.windows, 1);
    assert.equal(turn?.lossFraction, 0.04);
    assert.equal(turn?.cloudflareOffered, true);
    assert.equal(turn?.highLossWindows, 1);
    quality.record(parseUploadWindows(frame(direct, "udp", at)), at + 60000);
    assert.equal(
      quality.report(7, at + 60000).rows.find((row) => row.route === "udp")
        ?.windows,
      1,
    );
    quality.prune(at + 15 * 86400000);
    assert.equal(
      db.prepare("SELECT COUNT(*) AS n FROM upload_quality_windows").get()?.n,
      0,
    );
    assert.equal(
      db
        .prepare("SELECT COUNT(*) AS n FROM upload_quality_cloudflare_offers")
        .get()?.n,
      0,
    );
  } finally {
    db.close();
  }
});

test("ignores partial samples, unknown labels and impossible measurements", () => {
  const valid = frame(direct, "tcp", start + 5000);
  assert.equal(parseUploadWindows(valid).length, 1);
  for (const invalid of [
    valid.split("\n").slice(0, 2).join("\n"),
    frame(direct, "unrecognized", start + 5000),
    frame(direct, "udp", start + 5000, 1001),
    valid.replace(`participant="${direct}"`, 'participant="address"'),
    valid.replace('field="duration_ms"', 'field="address"'),
  ])
    assert.deepEqual(parseUploadWindows(invalid), []);
});
