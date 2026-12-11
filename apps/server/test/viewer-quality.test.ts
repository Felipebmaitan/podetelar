import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { test } from "node:test";
import { UploadQuality } from "../src/upload-quality.js";
import { ViewerQuality, viewerQualitySample } from "../src/viewer-quality.js";

test("viewer history marks overlapping upload evidence and prunes independently of the SFU scrape", () => {
  const db = new DatabaseSync(":memory:");
  try {
    db.exec(`
      CREATE TABLE usage_users (id TEXT PRIMARY KEY, name TEXT, device_id TEXT);
      INSERT INTO usage_users VALUES ('viewer','Viewer',NULL), ('sender','Publisher',NULL);
    `);
    new UploadQuality(db);
    const history = new ViewerQuality(db);
    const day = 86_400_000;
    const started = 100 * day;
    const sample = viewerQualitySample.parse({
      sample_id: "11111111111111111111111111111111",
      window_ms: 15000,
      received_bytes: 100000,
      packets_received: 1000,
      packets_lost: 0,
      decoded_frames: 100,
      dropped_frames: 0,
      freezes: 0,
      freeze_ms: 0,
      jitter_ms: 1,
      buffer_ms: 2,
      rtt_ms: 3,
      viewer_route: "udp",
    });
    history.record("viewer", "sender", "TR_screen", "screen", sample, started);
    const upload = db.prepare(`
      INSERT INTO upload_quality_windows
      VALUES (?, 'sender', ?, ?, 0, 5000, 100, 0, 1000, 3, 1)
    `);
    upload.run(started - 20_000, started - 20_000, "udp");
    assert.equal(history.report(started).rows[0]?.publisherRoute, "unknown");
    upload.run(started + 2000, started + 2000, "turn");
    assert.equal(
      history.report(started + 3000).rows[0]?.publisherRoute,
      "turn",
    );
    upload.run(started - 6000, started - 6000, "udp");
    assert.equal(
      history.report(started + 3000).rows[0]?.publisherRoute,
      "unknown",
    );

    history.record(
      "viewer",
      "sender",
      "TR_screen",
      "screen",
      {
        ...sample,
        sample_id: "22222222222222222222222222222222",
      },
      started + 15 * day,
    );
    assert.equal(
      db.prepare("SELECT COUNT(*) AS total FROM viewer_quality_windows").get()
        ?.total,
      1,
    );
    assert.equal(history.report(started + 15 * day).rows[0]?.windows, 1);
  } finally {
    db.close();
  }
});
