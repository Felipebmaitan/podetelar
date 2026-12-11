import type { DatabaseSync } from "node:sqlite";
import type { UploadQualityReport, UploadRoute } from "@podetelar/contracts";

export const UPLOAD_QUALITY_RETENTION_DAYS = 14;
export const UPLOAD_QUALITY_DEFAULT_DAYS = 7;
const DAY = 24 * 60 * 60 * 1000;
const SAMPLE_PERIOD_MS = 30_000;
const ROUTES: readonly string[] = ["udp", "tcp", "turn", "unknown"];
const fields = [
  "ended_ms",
  "duration_ms",
  "packets",
  "lost",
  "bytes",
  "rtt_ms",
  "jitter_us",
] as const;
type Field = (typeof fields)[number];
type UploadWindow = {
  room: string;
  participant: string;
  route: UploadRoute;
} & Record<Field, number>;

export function parseUploadWindows(body: string): UploadWindow[] {
  const groups = new Map<string, Partial<UploadWindow>>();
  for (const line of body.split("\n")) {
    if (!line.startsWith("podetelar_screen_upload_window{")) continue;
    const match =
      /^podetelar_screen_upload_window\{([^}]+)\} ([0-9.e+]+)\s*$/.exec(line);
    if (!match) continue;
    const labels = Object.fromEntries(
      [...match[1]!.matchAll(/(\w+)="([^"\\]*)"/g)].map((m) => [m[1], m[2]]),
    );
    const { room, participant, route, field } = labels;
    const value = Number(match[2]);
    if (
      !room ||
      !/^podetelar_[A-Za-z0-9_-]{22}$/.test(room) ||
      !participant ||
      !/^[0-9a-f-]{36}$/.test(participant) ||
      !ROUTES.includes(route ?? "") ||
      !fields.includes(field as Field) ||
      !Number.isSafeInteger(value) ||
      value < 0
    )
      continue;
    const key = `${room}/${participant}/${route}`;
    let window = groups.get(key);
    if (!window) {
      if (groups.size >= 512) continue;
      window = {
        room: room.slice("podetelar_".length),
        participant,
        route: route as UploadRoute,
      };
      groups.set(key, window);
    }
    window[field as Field] = value;
  }
  return [...groups.values()].filter(
    (window): window is UploadWindow =>
      fields.every((field) => window[field] !== undefined) &&
      window.duration_ms! >= 1000 &&
      window.duration_ms! <= 15000 &&
      window.packets! > 0 &&
      window.packets! <= 100_000_000 &&
      window.lost! <= window.packets! &&
      window.bytes! <= 1_000_000_000 &&
      window.rtt_ms! <= 60_000 &&
      window.jitter_us! <= 60_000_000,
  );
}

export class UploadQuality {
  constructor(private db: DatabaseSync) {
    this.db.exec(`
      CREATE TABLE IF NOT EXISTS upload_quality_windows (
        slot INTEGER NOT NULL, participant TEXT NOT NULL,
        observed INTEGER NOT NULL, route TEXT NOT NULL, cloudflare_offered INTEGER NOT NULL,
        duration INTEGER NOT NULL, packets INTEGER NOT NULL, lost INTEGER NOT NULL,
        bytes INTEGER NOT NULL, rtt INTEGER, jitter INTEGER,
        PRIMARY KEY (slot, participant, route)
      );
      CREATE TABLE IF NOT EXISTS upload_quality_cloudflare_offers (
        participant TEXT PRIMARY KEY, offered INTEGER NOT NULL
      );
      CREATE INDEX IF NOT EXISTS upload_quality_participant ON upload_quality_windows(participant);
      CREATE INDEX IF NOT EXISTS upload_quality_participant_observed ON upload_quality_windows(participant, observed);
    `);
  }

  noteCloudflareOffer(participant: string, at: number) {
    this.db
      .prepare(
        "INSERT OR IGNORE INTO upload_quality_cloudflare_offers VALUES (?, ?)",
      )
      .run(participant, at);
  }

  record(windows: UploadWindow[], at: number) {
    if (!windows.length) return;
    const insert = this.db.prepare(`
      INSERT OR IGNORE INTO upload_quality_windows
      SELECT ?, u.id, ?, ?, EXISTS (
        SELECT 1 FROM upload_quality_cloudflare_offers o WHERE o.participant=u.id AND o.offered<=?
      ), ?, ?, ?, ?, NULLIF(?, 0), NULLIF(?, 0)
      FROM usage_users u WHERE u.id=? AND u.room=? AND u.admitted_at<=?
    `);
    for (const window of windows) {
      if (
        window.ended_ms < at - SAMPLE_PERIOD_MS ||
        window.ended_ms > at + 2000
      )
        continue;
      insert.run(
        Math.floor(window.ended_ms / SAMPLE_PERIOD_MS) * SAMPLE_PERIOD_MS,
        window.ended_ms,
        window.route,
        window.ended_ms,
        window.duration_ms,
        window.packets,
        window.lost,
        window.bytes,
        window.rtt_ms,
        window.jitter_us,
        window.participant,
        window.room,
        window.ended_ms,
      );
    }
  }

  prune(at: number) {
    const cutoff = at - UPLOAD_QUALITY_RETENTION_DAYS * DAY;
    this.db
      .prepare("DELETE FROM upload_quality_windows WHERE slot < ?")
      .run(cutoff);
    this.db
      .prepare("DELETE FROM upload_quality_cloudflare_offers WHERE offered < ?")
      .run(cutoff);
  }

  report(days: number, at: number): UploadQualityReport {
    const data = this.db
      .prepare(
        `
      WITH recent AS (
        SELECT q.*, COALESCE(u.device_id,u.id) AS deviceKey, u.name,
          ROW_NUMBER() OVER (
            PARTITION BY COALESCE(u.device_id,u.id), q.route, q.cloudflare_offered
            ORDER BY q.observed DESC
          ) AS newest
        FROM upload_quality_windows q JOIN usage_users u ON u.id=q.participant
        WHERE q.slot>=? AND q.observed<=?
      )
      SELECT deviceKey, MAX(CASE WHEN newest=1 THEN name END) AS displayName,
        route, cloudflare_offered AS cloudflareOffered, COUNT(*) AS windows,
        SUM(bytes) AS uploadedBytes,
        SUM(duration) AS observedMs, SUM(lost)*1.0/SUM(packets) AS lossFraction,
        SUM(lost*50 >= packets) AS highLossWindows,
        AVG(rtt) AS rttMs, AVG(jitter)/1000.0 AS jitterMs
      FROM recent GROUP BY deviceKey, route, cloudflare_offered
      ORDER BY MAX(observed) DESC, deviceKey, route, cloudflare_offered LIMIT 201
    `,
      )
      .all(at - days * DAY, at) as (Omit<
      UploadQualityReport["rows"][number],
      "cloudflareOffered"
    > & { cloudflareOffered: number })[];
    return {
      days,
      truncated: data.length > 200,
      rows: data.slice(0, 200).map((row) => ({
        ...row,
        cloudflareOffered: Boolean(row.cloudflareOffered),
      })),
    };
  }
}
