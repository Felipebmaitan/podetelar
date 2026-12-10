import type { DatabaseSync } from "node:sqlite";
import type { ViewerQualityReport } from "@podetelar/contracts";
import { z } from "zod";

const DAY = 86_400_000;
const RETENTION_DAYS = 14;
const REPORT_DAYS = 7;
const MIN_SAMPLE_GAP = 8_000;

const count = z.number().int().min(0).max(100_000);
const packetCount = z.number().int().min(0).max(2_000_000);
const optionalMs = z.number().min(0).max(60_000).nullable();
export const viewerQualitySample = z
  .object({
    sample_id: z.string().regex(/^[a-f0-9]{32}$/),
    window_ms: z.number().int().min(10_000).max(30_000),
    received_bytes: z.number().int().min(0).max(1_000_000_000),
    packets_received: packetCount,
    packets_lost: packetCount,
    decoded_frames: count,
    dropped_frames: count,
    freezes: count,
    freeze_ms: z.number().min(0).max(3_600_000),
    jitter_ms: optionalMs,
    buffer_ms: optionalMs,
    rtt_ms: optionalMs,
    viewer_route: z.enum(["udp", "tcp", "turn", "unknown"]),
  })
  .strict();

export class ViewerQuality {
  private prunedAt = -Infinity;

  constructor(private db: DatabaseSync) {
    this.db.exec(`
      CREATE TABLE IF NOT EXISTS viewer_quality_windows (
        viewer TEXT NOT NULL, publisher TEXT NOT NULL, sid TEXT NOT NULL,
        sample_id TEXT NOT NULL,
        observed INTEGER NOT NULL, kind TEXT NOT NULL, window_ms INTEGER NOT NULL,
        received_bytes INTEGER NOT NULL, packets_received INTEGER NOT NULL, packets_lost INTEGER NOT NULL,
        decoded_frames INTEGER NOT NULL, dropped_frames INTEGER NOT NULL,
        freezes INTEGER NOT NULL, freeze_ms REAL NOT NULL,
        jitter_ms REAL, buffer_ms REAL, rtt_ms REAL, viewer_route TEXT NOT NULL,
        PRIMARY KEY(viewer,publisher,sid,sample_id)
      );
      CREATE INDEX IF NOT EXISTS viewer_quality_cadence ON viewer_quality_windows(viewer,publisher,sid,observed);
      CREATE INDEX IF NOT EXISTS viewer_quality_observed ON viewer_quality_windows(observed);
      CREATE INDEX IF NOT EXISTS viewer_quality_publisher ON viewer_quality_windows(publisher);
    `);
  }

  record(
    viewer: string,
    publisher: string,
    sid: string,
    kind: "screen" | "camera",
    sample: z.infer<typeof viewerQualitySample>,
    now: number,
  ) {
    this.prune(now);
    this.db
      .prepare(
        `INSERT OR IGNORE INTO viewer_quality_windows
         SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?
         WHERE NOT EXISTS (
           SELECT 1 FROM viewer_quality_windows
           WHERE viewer=? AND publisher=? AND sid=? AND observed>?
         )`,
      )
      .run(
        viewer,
        publisher,
        sid,
        sample.sample_id,
        now,
        kind,
        sample.window_ms,
        sample.received_bytes,
        sample.packets_received,
        sample.packets_lost,
        sample.decoded_frames,
        sample.dropped_frames,
        sample.freezes,
        sample.freeze_ms,
        sample.jitter_ms,
        sample.buffer_ms,
        sample.rtt_ms,
        sample.viewer_route,
        viewer,
        publisher,
        sid,
        now - MIN_SAMPLE_GAP,
      );
  }

  prune(now: number) {
    if (now - this.prunedAt < 3_600_000) return;
    this.db
      .prepare("DELETE FROM viewer_quality_windows WHERE observed < ?")
      .run(now - RETENTION_DAYS * DAY);
    this.prunedAt = now;
  }

  report(now: number): ViewerQualityReport {
    const rows = this.db
      .prepare(
        `
      WITH sampled AS (
        SELECT q.*, COALESCE(v.device_id,v.id) AS viewerKey, v.name AS viewerName,
          COALESCE(p.device_id,p.id) AS publisherKey, p.name AS publisherName,
          COALESCE((
            SELECT CASE WHEN COUNT(DISTINCT route)=1 THEN MAX(route) END
            FROM upload_quality_windows u
            WHERE q.kind='screen' AND u.participant=q.publisher
              AND u.observed > q.observed-q.window_ms
              AND u.observed <= q.observed+15_000
              AND u.observed-u.duration < q.observed
          ), 'unknown') AS publisherRoute
        FROM viewer_quality_windows q JOIN usage_users v ON v.id=q.viewer
        JOIN usage_users p ON p.id=q.publisher
        WHERE q.observed>=? AND q.observed<=?
      ),
      ranked AS (
        SELECT *, ROW_NUMBER() OVER (
          PARTITION BY viewerKey, publisherKey, kind, viewer_route, publisherRoute
          ORDER BY observed DESC, viewer DESC, publisher DESC
        ) AS newest
        FROM sampled
      )
      SELECT viewerKey, MAX(CASE WHEN newest=1 THEN viewerName END) AS viewerName,
        publisherKey, MAX(CASE WHEN newest=1 THEN publisherName END) AS publisherName,
        kind, viewer_route AS viewerRoute, publisherRoute, COUNT(*) AS windows,
        SUM(window_ms) AS observedMs, SUM(received_bytes) AS receivedBytes,
        SUM(decoded_frames) AS decodedFrames, SUM(dropped_frames) AS droppedFrames,
        SUM(freezes) AS freezes, SUM(freeze_ms) AS freezeMs,
        SUM(packets_lost)*1.0/NULLIF(SUM(packets_received+packets_lost),0) AS lossFraction,
        AVG(jitter_ms) AS jitterMs, AVG(buffer_ms) AS bufferMs, AVG(rtt_ms) AS rttMs
      FROM ranked GROUP BY viewerKey, publisherKey, kind, viewer_route, publisherRoute
      ORDER BY MAX(observed) DESC, viewerKey, publisherKey, kind, viewer_route, publisherRoute
      LIMIT 201
    `,
      )
      .all(now - REPORT_DAYS * DAY, now) as ViewerQualityReport["rows"];
    return {
      days: REPORT_DAYS,
      rows: rows.slice(0, 200),
      truncated: rows.length > 200,
    };
  }
}
