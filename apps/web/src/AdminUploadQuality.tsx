import { useEffect, useState } from "react";
import type { UploadQualityReport, UploadRoute } from "@podetelar/contracts";
import { ApiError, request } from "./api";
import { dataSize } from "./usage";

const routeLabels: Record<UploadRoute, string> = {
  udp: "UDP",
  tcp: "TCP",
  turn: "TURN",
  unknown: "Unknown",
};
const milliseconds = (value: number | null) =>
  value === null ? "—" : `${Math.round(value)} ms`;

export function AdminUploadQuality({ onExpired }: { onExpired: () => void }) {
  const [open, setOpen] = useState(false);
  const [report, setReport] = useState<UploadQualityReport | null>(null);
  const [error, setError] = useState(false);

  useEffect(() => {
    if (!open) return;
    const abort = new AbortController();
    void request<UploadQualityReport>("/api/admin/upload-quality", {
      signal: abort.signal,
    })
      .then((data) => {
        setError(false);
        setReport(data);
      })
      .catch((err: unknown) => {
        if (abort.signal.aborted) return;
        if (err instanceof ApiError && err.status === 401) onExpired();
        else setError(true);
      });
    return () => abort.abort();
  }, [open, onExpired]);

  return (
    <details
      className="admin-panel"
      onToggle={(event) => setOpen(event.currentTarget.open)}
    >
      <summary>Screen upload quality</summary>
      {open && (
        <>
          <p className="admin-notice">
            Last 7 days. The route is the selected upload transport. Cloudflare
            offered means the app received relay credentials. The history
            samples active RTP windows and can miss periods with no packets.
          </p>
          {error ? (
            <p role="alert">Could not load upload quality.</p>
          ) : !report ? (
            <p role="status">Loading upload quality…</p>
          ) : report.rows.length === 0 ? (
            <p>No sampled screen uploads yet.</p>
          ) : (
            <div className="admin-quality-table">
              <table aria-label="Screen upload quality by PC and route">
                <thead>
                  <tr>
                    <th scope="col">PC</th>
                    <th scope="col">Route</th>
                    <th scope="col">Cloudflare offered</th>
                    <th scope="col">Samples</th>
                    <th scope="col">Sampled upload</th>
                    <th scope="col">Packet loss</th>
                    <th scope="col">Samples with 2%+ loss</th>
                    <th scope="col">Average publisher ICE RTT</th>
                    <th scope="col">Average peak jitter</th>
                  </tr>
                </thead>
                <tbody>
                  {report.rows.map((row) => (
                    <tr
                      key={`${row.deviceKey}/${row.route}/${row.cloudflareOffered}`}
                    >
                      <th scope="row">
                        {row.displayName} · {row.deviceKey.slice(-6)}
                      </th>
                      <td>{routeLabels[row.route]}</td>
                      <td>{row.cloudflareOffered ? "Yes" : "—"}</td>
                      <td>
                        {row.windows.toLocaleString()} ·{" "}
                        {Math.round(row.observedMs / 1000).toLocaleString()} s
                      </td>
                      <td>{dataSize(row.uploadedBytes)}</td>
                      <td>{(100 * row.lossFraction).toFixed(2)}%</td>
                      <td>{row.highLossWindows.toLocaleString()}</td>
                      <td>{milliseconds(row.rttMs)}</td>
                      <td>{milliseconds(row.jitterMs)}</td>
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
