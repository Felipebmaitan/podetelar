import { useEffect, useState } from "react";
import type { UploadRoute, ViewerQualityReport } from "@podetelar/contracts";
import { ApiError, request } from "./api";
import { dataSize } from "./usage";

const routeLabels: Record<UploadRoute, string> = {
  udp: "UDP",
  tcp: "TCP",
  turn: "TURN",
  unknown: "Unknown",
};
const milliseconds = (value: number | null) =>
  value === null ? "—" : `${value.toFixed(1)} ms`;

export function AdminViewerQuality({ onExpired }: { onExpired: () => void }) {
  const [open, setOpen] = useState(false);
  const [report, setReport] = useState<ViewerQualityReport | null>(null);
  const [error, setError] = useState(false);

  useEffect(() => {
    if (!open) return;
    const controller = new AbortController();
    void request<ViewerQualityReport>("/api/admin/viewer-quality", {
      signal: controller.signal,
    })
      .then((data) => {
        setReport(data);
        setError(false);
      })
      .catch((err: unknown) => {
        if (controller.signal.aborted) return;
        if (err instanceof ApiError && err.status === 401) onExpired();
        else setError(true);
      });
    return () => controller.abort();
  }, [open, onExpired]);

  return (
    <details
      className="admin-panel"
      onToggle={(event) => setOpen(event.currentTarget.open)}
    >
      <summary>Viewer playback quality</summary>
      {open && (
        <>
          <p className="admin-notice">
            Last {report?.days ?? 7} days. History comes from updated desktop
            clients while watching. Publisher routes are sampled from
            overlapping screen uploads.
          </p>
          {error ? (
            <p role="alert">Could not load viewer quality.</p>
          ) : !report ? (
            <p role="status">Loading viewer quality…</p>
          ) : report.rows.length === 0 ? (
            <p>No sampled playback yet.</p>
          ) : (
            <div className="admin-quality-table">
              <table aria-label="Viewer playback quality by PC and route">
                <thead>
                  <tr>
                    <th scope="col">Viewer PC</th>
                    <th scope="col">Publisher PC</th>
                    <th scope="col">Stream</th>
                    <th scope="col">Viewer route</th>
                    <th scope="col">Sampled publisher route</th>
                    <th scope="col">Sampled viewing</th>
                    <th scope="col">Frozen seconds per hour</th>
                    <th scope="col">Freezes</th>
                    <th scope="col">Dropped frames</th>
                    <th scope="col">Packet loss</th>
                    <th scope="col">Average viewer ICE RTT</th>
                    <th scope="col">Average jitter</th>
                    <th scope="col">Average jitter buffer</th>
                  </tr>
                </thead>
                <tbody>
                  {report.rows.map((row) => (
                    <tr
                      key={`${row.viewerKey}/${row.publisherKey}/${row.kind}/${row.viewerRoute}/${row.publisherRoute}`}
                    >
                      <th scope="row">
                        {row.viewerName} · {row.viewerKey.slice(-6)}
                      </th>
                      <td>
                        {row.publisherName} · {row.publisherKey.slice(-6)}
                      </td>
                      <td>{row.kind === "screen" ? "Screen" : "Camera"}</td>
                      <td>{routeLabels[row.viewerRoute]}</td>
                      <td>{routeLabels[row.publisherRoute]}</td>
                      <td>
                        {Math.round(row.observedMs / 1000).toLocaleString()} s ·{" "}
                        {dataSize(row.receivedBytes)}
                      </td>
                      <td>
                        {((3_600 * row.freezeMs) / row.observedMs).toFixed(1)}
                      </td>
                      <td>{row.freezes.toLocaleString()}</td>
                      <td>{row.droppedFrames.toLocaleString()}</td>
                      <td>
                        {row.lossFraction === null
                          ? "—"
                          : `${(100 * row.lossFraction).toFixed(2)}%`}
                      </td>
                      <td>{milliseconds(row.rttMs)}</td>
                      <td>{milliseconds(row.jitterMs)}</td>
                      <td>{milliseconds(row.bufferMs)}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
              {report.truncated && <p>Showing the 200 most recent groups.</p>}
            </div>
          )}
        </>
      )}
    </details>
  );
}
