import { useEffect, useState, type FormEvent } from "react";
import {
  cameraFrameRates,
  cameraResolutions,
  streamFrameRates,
  streamResolutions,
  streamPolicySchema,
  type StreamPolicy,
} from "@podetelar/contracts";
import { ApiError, request } from "./api";
import "./stream-policy-admin.css";

type PolicyResponse = {
  policy: StreamPolicy;
  enforcement: boolean;
  cameraEnforcement: boolean;
};

type TargetMap = Record<string, string>;

type PolicyDraft = {
  maxBitrate: string;
  maxResolution: string;
  maxFps: string;
  maxCameraBitrate: string;
  screenTargets: TargetMap;
  cameraTargets: TargetMap;
};

const endpoint = "/api/admin/stream-policy";

const resolutionLabel = (resolution: number) =>
  resolution === 2160 ? "4K" : `${resolution}p`;

const resolutionDimensions: Record<number, string> = {
  480: "640×480",
  720: "1280×720",
  1080: "1920×1080",
  1440: "2560×1440",
  2160: "3840×2160",
};

// Built-in HEVC / AV1 reference targets in Mbps matching apps/publisher/src/quality.rs
// and apps/publisher/src/sources/camera.rs.
const screenBuiltinMbps: Record<number, Record<number, number>> = {
  720: { 15: 1.5, 24: 2, 30: 2.5, 60: 4, 90: 6, 120: 8 },
  1080: { 15: 2, 24: 3.5, 30: 4, 60: 6, 90: 9, 120: 12 },
  1440: { 15: 3, 24: 5, 30: 6, 60: 10, 90: 15, 120: 20 },
  2160: { 15: 6, 24: 10, 30: 12, 60: 18, 90: 27, 120: 35 },
};

const cameraBuiltinMbps: Record<number, Record<number, number>> = {
  480: { 15: 0.5, 24: 0.5, 30: 0.6, 60: 1 },
  720: { 15: 0.8, 24: 0.8, 30: 1.1, 60: 1.8 },
  1080: { 15: 1.3, 24: 1.3, 30: 1.8, 60: 2.7 },
  1440: { 15: 2, 24: 2, 30: 2.6, 60: 4 },
  2160: { 15: 3.2, 24: 3.2, 30: 4, 60: 5.6 },
};

const cellKey = (resolution: number, fps: number) => `${resolution}-${fps}`;

const toMbpsString = (bps?: number | null) =>
  bps == null ? "" : String(bps / 1_000_000);

const canEditCameraCap = ({ cameraEnforcement, policy }: PolicyResponse) =>
  cameraEnforcement || policy.maxCameraBitrateBps != null;

function targetMapFromList(
  targets:
    | readonly { resolution: number; fps: number; bitrateBps: number }[]
    | undefined,
): TargetMap {
  const map: TargetMap = {};
  for (const target of targets ?? []) {
    map[cellKey(target.resolution, target.fps)] = toMbpsString(
      target.bitrateBps,
    );
  }
  return map;
}

function draftFromPolicy(policy: StreamPolicy): PolicyDraft {
  return {
    maxBitrate: toMbpsString(policy.maxBitrateBps),
    maxResolution:
      policy.maxResolution == null ? "" : String(policy.maxResolution),
    maxFps: policy.maxFps == null ? "" : String(policy.maxFps),
    maxCameraBitrate: toMbpsString(policy.maxCameraBitrateBps),
    screenTargets: targetMapFromList(policy.automaticTargets),
    cameraTargets: targetMapFromList(policy.cameraAutomaticTargets),
  };
}

function parseOptionalNumber(raw: string): number | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  const value = Number(trimmed);
  return Number.isFinite(value) ? value : Number.NaN;
}

function parseBitrateBps(raw: string): number | null {
  const mbps = parseOptionalNumber(raw);
  if (mbps === null) return null;
  return Number.isFinite(mbps) ? Math.round(mbps * 1_000_000) : Number.NaN;
}

function isOutOfRange(raw: string, min: number, max: number): boolean {
  const value = parseOptionalNumber(raw);
  if (value === null) return false;
  return !Number.isFinite(value) || value < min || value > max;
}

function validBitrateMbps(
  raw: string,
  min: number,
  max: number,
): number | null {
  const value = parseOptionalNumber(raw);
  if (value === null || !Number.isFinite(value) || value < min || value > max)
    return null;
  return value;
}

function countCustomCells(
  map: TargetMap,
  resolutions: readonly number[],
  frameRates: readonly number[],
): number {
  let count = 0;
  for (const resolution of resolutions) {
    for (const fps of frameRates) {
      if ((map[cellKey(resolution, fps)] ?? "").trim() !== "") count += 1;
    }
  }
  return count;
}

function sameOptionalNumber(a: string, b: number | null | undefined): boolean {
  const parsed = parseOptionalNumber(a);
  if (parsed === null && b == null) return true;
  return parsed !== null && b != null && parsed === b;
}

function sameOptionalBitrate(a: string, b: number | null | undefined): boolean {
  const parsed = parseBitrateBps(a);
  if (parsed === null && b == null) return true;
  return parsed !== null && b != null && parsed === b;
}

function sameTargets(
  draftMap: TargetMap,
  savedTargets:
    | readonly { resolution: number; fps: number; bitrateBps: number }[]
    | undefined,
  resolutions: readonly number[],
  frameRates: readonly number[],
): boolean {
  const saved = new Map<string, number>();
  for (const target of savedTargets ?? []) {
    saved.set(cellKey(target.resolution, target.fps), target.bitrateBps);
  }
  for (const resolution of resolutions) {
    for (const fps of frameRates) {
      const key = cellKey(resolution, fps);
      const parsed = parseBitrateBps(draftMap[key] ?? "");
      const existing = saved.get(key) ?? null;
      if (parsed === null && existing === null) continue;
      if (parsed !== existing) return false;
    }
  }
  return true;
}

function isDraftDirty(draft: PolicyDraft, data: PolicyResponse): boolean {
  const { policy } = data;
  if (data.enforcement) {
    if (!sameOptionalBitrate(draft.maxBitrate, policy.maxBitrateBps))
      return true;
    if (!sameOptionalNumber(draft.maxResolution, policy.maxResolution))
      return true;
    if (!sameOptionalNumber(draft.maxFps, policy.maxFps)) return true;
  }
  if (
    canEditCameraCap(data) &&
    !sameOptionalBitrate(draft.maxCameraBitrate, policy.maxCameraBitrateBps)
  ) {
    return true;
  }
  if (
    !sameTargets(
      draft.screenTargets,
      policy.automaticTargets,
      streamResolutions,
      streamFrameRates,
    )
  ) {
    return true;
  }
  if (
    !sameTargets(
      draft.cameraTargets,
      policy.cameraAutomaticTargets,
      cameraResolutions,
      cameraFrameRates,
    )
  ) {
    return true;
  }
  return false;
}

export function AdminStreamPolicy({ onExpired }: { onExpired: () => void }) {
  const [data, setData] = useState<PolicyResponse>();
  const [draft, setDraft] = useState<PolicyDraft>();
  const [error, setError] = useState("");
  const [canReloadError, setCanReloadError] = useState(false);
  const [saved, setSaved] = useState(false);
  const [busy, setBusy] = useState(false);
  const [reloading, setReloading] = useState(false);
  const [loadAttempt, setLoadAttempt] = useState(0);

  useEffect(() => {
    const abort = new AbortController();
    if (loadAttempt > 0) setReloading(true);
    request<PolicyResponse>(endpoint, { signal: abort.signal })
      .then((response) => {
        setData(response);
        setDraft(draftFromPolicy(response.policy));
        setError("");
        setCanReloadError(false);
      })
      .catch((caught: unknown) => {
        if (abort.signal.aborted) return;
        if (caught instanceof ApiError && caught.status === 401) onExpired();
        else {
          setError("Could not load stream quality settings.");
          setCanReloadError(true);
        }
      })
      .finally(() => {
        if (!abort.signal.aborted) setReloading(false);
      });
    return () => abort.abort();
    // onExpired only transitions authentication; do not refetch on renders.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [loadAttempt]);

  const updateDraft = (updater: (current: PolicyDraft) => PolicyDraft) => {
    setDraft((current) => (current ? updater(current) : current));
    setSaved(false);
    setError("");
    setCanReloadError(false);
  };

  const save = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!data || !draft || busy || reloading) return;
    setSaved(false);
    setError("");
    setCanReloadError(false);

    const collectTargets = (
      map: TargetMap,
      resolutions: readonly number[],
      frameRates: readonly number[],
    ) =>
      resolutions.flatMap((resolution) =>
        frameRates.flatMap((fps) => {
          const bitrateBps = parseBitrateBps(
            map[cellKey(resolution, fps)] ?? "",
          );
          return bitrateBps === null ? [] : [{ resolution, fps, bitrateBps }];
        }),
      );

    const maxCameraBitrateBps = canEditCameraCap(data)
      ? parseBitrateBps(draft.maxCameraBitrate)
      : data.policy.maxCameraBitrateBps;
    const cameraAutomaticTargets = collectTargets(
      draft.cameraTargets,
      cameraResolutions,
      cameraFrameRates,
    );
    const parsed = streamPolicySchema.safeParse({
      revision: data.policy.revision,
      maxBitrateBps: data.enforcement
        ? parseBitrateBps(draft.maxBitrate)
        : data.policy.maxBitrateBps,
      maxResolution: data.enforcement
        ? parseOptionalNumber(draft.maxResolution)
        : data.policy.maxResolution,
      maxFps: data.enforcement
        ? parseOptionalNumber(draft.maxFps)
        : data.policy.maxFps,
      automaticTargets: collectTargets(
        draft.screenTargets,
        streamResolutions,
        streamFrameRates,
      ),
      ...(maxCameraBitrateBps != null || data.policy.maxCameraBitrateBps != null
        ? { maxCameraBitrateBps }
        : {}),
      ...(cameraAutomaticTargets.length ||
      data.policy.cameraAutomaticTargets?.length
        ? { cameraAutomaticTargets }
        : {}),
    });

    if (!parsed.success) {
      setError(
        "Enter stream bitrates from 1 to 100 Mbps and camera bitrates from 0.5 to 8 Mbps.",
      );
      setCanReloadError(false);
      return;
    }

    setBusy(true);
    try {
      const next = await request<PolicyResponse>(endpoint, {
        method: "PUT",
        body: JSON.stringify(parsed.data),
      });
      setData(next);
      setDraft(draftFromPolicy(next.policy));
      setSaved(true);
    } catch (caught) {
      if (caught instanceof ApiError && caught.status === 401) onExpired();
      else {
        setError(
          caught instanceof ApiError
            ? caught.message
            : "Could not save stream quality settings.",
        );
        setCanReloadError(true);
      }
    } finally {
      setBusy(false);
    }
  };

  const policy = data?.policy;
  const locked = busy || reloading;
  const dirty = data && draft ? isDraftDirty(draft, data) : false;

  const activeLimitCount =
    draft && data
      ? [draft.maxBitrate.trim(), draft.maxResolution, draft.maxFps].filter(
          Boolean,
        ).length
      : 0;
  const screenCustomCount = draft
    ? countCustomCells(draft.screenTargets, streamResolutions, streamFrameRates)
    : 0;
  const cameraCustomCount = draft
    ? countCustomCells(draft.cameraTargets, cameraResolutions, cameraFrameRates)
    : 0;

  const activeMaxResolution =
    data?.enforcement && draft?.maxResolution
      ? Number(draft.maxResolution)
      : null;
  const activeMaxFps =
    data?.enforcement && draft?.maxFps ? Number(draft.maxFps) : null;
  const activeMaxScreenBitrate =
    data?.enforcement && draft
      ? validBitrateMbps(draft.maxBitrate, 1, 100)
      : null;
  const activeMaxCameraInput =
    data?.cameraEnforcement && draft
      ? validBitrateMbps(draft.maxCameraBitrate, 0.5, 8)
      : null;
  const activeEffectiveCameraCap =
    activeMaxScreenBitrate !== null && activeMaxCameraInput !== null
      ? Math.min(activeMaxScreenBitrate, activeMaxCameraInput)
      : (activeMaxCameraInput ?? activeMaxScreenBitrate);

  const maxBitrateInvalid =
    draft != null && isOutOfRange(draft.maxBitrate, 1, 100);
  const maxCameraBitrateInvalid =
    draft != null && isOutOfRange(draft.maxCameraBitrate, 0.5, 8);

  const enforcementStatusLabel = !data
    ? null
    : data.enforcement && data.cameraEnforcement
      ? "Enforcement active"
      : data.enforcement
        ? "Screen enforcement only"
        : "Enforcement unavailable";

  return (
    <main className="admin-main stream-policy-main">
      <div className="admin-heading policy-heading">
        <div className="policy-heading-copy">
          <h1>Stream quality</h1>
          <p className="policy-subtitle">
            Set enforced room ceilings and adjust Automatic bitrate targets for
            screens and cameras.
          </p>
        </div>
        {data && enforcementStatusLabel && (
          <div className="policy-status-group">
            <span
              className={`admin-status ${data.enforcement && data.cameraEnforcement ? "is-live" : ""}`}
            >
              {enforcementStatusLabel}
            </span>
          </div>
        )}
      </div>

      {error && (
        <div className="policy-banner is-error" role="alert">
          <p>{error}</p>
          {canReloadError && (
            <button
              type="button"
              disabled={locked}
              onClick={() => {
                setError("");
                setCanReloadError(false);
                setSaved(false);
                setLoadAttempt((value) => value + 1);
              }}
            >
              {reloading ? "Reloading…" : "Reload settings"}
            </button>
          )}
        </div>
      )}

      {policy && data && draft ? (
        <form
          className="stream-policy"
          noValidate
          onSubmit={(event) => void save(event)}
        >
          <section
            className="policy-section"
            aria-labelledby="policy-limits-heading"
          >
            <div className="policy-section-head">
              <div className="policy-section-title">
                <h2 id="policy-limits-heading">Per-stream limits</h2>
                <p>
                  Applies to screens and cameras. Tighter limits also apply to
                  streams already live.
                </p>
              </div>
              <div className="policy-section-meta">
                {activeLimitCount > 0 ? (
                  data.enforcement ? (
                    <span className="policy-count-pill">
                      {activeLimitCount}{" "}
                      {activeLimitCount === 1 ? "limit" : "limits"} set
                    </span>
                  ) : (
                    <span className="policy-count-label">
                      {activeLimitCount} saved (not enforced)
                    </span>
                  )
                ) : (
                  <span className="policy-count-label">No limits</span>
                )}
              </div>
            </div>

            <fieldset
              className="policy-fieldset"
              disabled={locked || !data.enforcement}
            >
              <legend className="sr-only">Per-stream limits</legend>
              <div className="policy-limits-grid">
                <div className="policy-field">
                  <label htmlFor="policy-max-bitrate">
                    Maximum video bitrate (Mbps)
                  </label>
                  <div
                    className={`policy-input-group ${
                      !data.enforcement ? "is-disabled" : ""
                    } ${
                      maxBitrateInvalid
                        ? "is-invalid"
                        : draft.maxBitrate.trim() !== ""
                          ? "is-active"
                          : ""
                    }`}
                  >
                    <input
                      id="policy-max-bitrate"
                      name="maxBitrate"
                      type="number"
                      inputMode="decimal"
                      min="1"
                      max="100"
                      step="any"
                      placeholder="No limit"
                      aria-invalid={maxBitrateInvalid || undefined}
                      aria-describedby="policy-max-bitrate-hint"
                      value={draft.maxBitrate}
                      onChange={(event) => {
                        const value = event.target.value;
                        updateDraft((current) => ({
                          ...current,
                          maxBitrate: value,
                        }));
                      }}
                    />
                    <span className="policy-unit" aria-hidden="true">
                      Mbps
                    </span>
                  </div>
                  <span
                    id="policy-max-bitrate-hint"
                    className="policy-field-hint"
                  >
                    Range 1 to 100 Mbps
                  </span>
                </div>

                <div className="policy-field">
                  <label htmlFor="policy-max-resolution">
                    Maximum resolution
                  </label>
                  <div className="policy-select-wrap">
                    <select
                      id="policy-max-resolution"
                      name="maxResolution"
                      className={draft.maxResolution ? "is-active" : ""}
                      value={draft.maxResolution}
                      onChange={(event) => {
                        const value = event.target.value;
                        updateDraft((current) => ({
                          ...current,
                          maxResolution: value,
                        }));
                      }}
                    >
                      <option value="">No limit</option>
                      {streamResolutions.map((resolution) => (
                        <option key={resolution} value={resolution}>
                          {resolutionLabel(resolution)}
                        </option>
                      ))}
                    </select>
                  </div>
                  <span className="policy-field-hint">
                    Caps published resolution
                  </span>
                </div>

                <div className="policy-field">
                  <label htmlFor="policy-max-fps">Maximum frame rate</label>
                  <div className="policy-select-wrap">
                    <select
                      id="policy-max-fps"
                      name="maxFps"
                      className={draft.maxFps ? "is-active" : ""}
                      value={draft.maxFps}
                      onChange={(event) => {
                        const value = event.target.value;
                        updateDraft((current) => ({
                          ...current,
                          maxFps: value,
                        }));
                      }}
                    >
                      <option value="">No limit</option>
                      {streamFrameRates.map((fps) => (
                        <option key={fps} value={fps}>
                          {fps} FPS
                        </option>
                      ))}
                    </select>
                  </div>
                  <span className="policy-field-hint">
                    Caps capture and publish rate
                  </span>
                </div>
              </div>
            </fieldset>

            {!data.enforcement && (
              <div className="policy-callout">
                <span className="policy-callout-dot" aria-hidden="true" />
                <p>Stream limits require a policy-enabled media server.</p>
              </div>
            )}
          </section>

          <section
            className="policy-section"
            aria-labelledby="policy-screen-targets-heading"
          >
            <div className="policy-section-head">
              <div className="policy-section-title">
                <h2 id="policy-screen-targets-heading">
                  Automatic video bitrate (Mbps)
                </h2>
                <p>
                  Blank cells use PodeTelar’s built-in recommendation.
                  Placeholders show built-in HEVC / AV1 targets.
                </p>
              </div>
              <div className="policy-section-meta">
                {screenCustomCount > 0 ? (
                  <span className="policy-count-pill">
                    {screenCustomCount} custom
                  </span>
                ) : (
                  <span className="policy-count-label">All built-in</span>
                )}
                {screenCustomCount > 0 && (
                  <button
                    type="button"
                    className="policy-quiet-btn"
                    disabled={locked}
                    aria-label="Clear screen bitrate overrides"
                    onClick={() =>
                      updateDraft((current) => ({
                        ...current,
                        screenTargets: {},
                      }))
                    }
                  >
                    Clear overrides
                  </button>
                )}
              </div>
            </div>

            <fieldset className="policy-fieldset" disabled={locked}>
              <legend className="sr-only">
                Automatic video bitrate (Mbps)
              </legend>
              <BitrateTargets
                prefix="target"
                resolutions={streamResolutions}
                frameRates={streamFrameRates}
                values={draft.screenTargets}
                builtins={screenBuiltinMbps}
                min={1}
                max={100}
                maxResolution={activeMaxResolution}
                maxFps={activeMaxFps}
                maxBitrate={activeMaxScreenBitrate}
                onChange={(key, value) =>
                  updateDraft((current) => ({
                    ...current,
                    screenTargets: { ...current.screenTargets, [key]: value },
                  }))
                }
              />
            </fieldset>
          </section>

          <section
            className="policy-section"
            aria-labelledby="policy-camera-heading"
          >
            <div className="policy-section-head">
              <div className="policy-section-title">
                <h2 id="policy-camera-heading">Camera</h2>
                <p>
                  Set an optional camera bitrate ceiling and override Automatic
                  camera bitrates in Mbps. Blank cells use built-in
                  codec-specific targets (HEVC shown).
                </p>
              </div>
              <div className="policy-section-meta">
                {cameraCustomCount > 0 ? (
                  <span className="policy-count-pill">
                    {cameraCustomCount} custom
                  </span>
                ) : (
                  <span className="policy-count-label">All built-in</span>
                )}
                {cameraCustomCount > 0 && (
                  <button
                    type="button"
                    className="policy-quiet-btn"
                    disabled={locked}
                    aria-label="Clear camera bitrate overrides"
                    onClick={() =>
                      updateDraft((current) => ({
                        ...current,
                        cameraTargets: {},
                      }))
                    }
                  >
                    Clear overrides
                  </button>
                )}
              </div>
            </div>

            <fieldset className="policy-fieldset" disabled={locked}>
              <legend className="sr-only">Camera</legend>

              <div className="policy-camera-cap-band">
                <div className="policy-field">
                  <label htmlFor="policy-max-camera-bitrate">
                    Maximum camera video bitrate (Mbps)
                  </label>
                  <div
                    className={`policy-input-group ${
                      !canEditCameraCap(data) ? "is-disabled" : ""
                    } ${
                      maxCameraBitrateInvalid
                        ? "is-invalid"
                        : draft.maxCameraBitrate.trim() !== ""
                          ? "is-active"
                          : ""
                    }`}
                  >
                    <input
                      id="policy-max-camera-bitrate"
                      name="maxCameraBitrate"
                      type="number"
                      inputMode="decimal"
                      min="0.5"
                      max="8"
                      step="any"
                      disabled={!canEditCameraCap(data)}
                      placeholder="Use the per-stream limit"
                      aria-invalid={maxCameraBitrateInvalid || undefined}
                      aria-describedby="policy-max-camera-bitrate-hint"
                      value={draft.maxCameraBitrate}
                      onChange={(event) => {
                        const value = event.target.value;
                        updateDraft((current) => ({
                          ...current,
                          maxCameraBitrate: value,
                        }));
                      }}
                    />
                    <span className="policy-unit" aria-hidden="true">
                      Mbps
                    </span>
                  </div>
                  <span
                    id="policy-max-camera-bitrate-hint"
                    className="policy-field-hint"
                  >
                    Range 0.5 to 8 Mbps
                  </span>
                </div>

                {!data.cameraEnforcement ? (
                  <div className="policy-callout">
                    <span className="policy-callout-dot" aria-hidden="true" />
                    <p>
                      {policy.maxCameraBitrateBps == null
                        ? "Camera limits require a media server with camera policy support."
                        : "Camera enforcement is unavailable. Clear the saved camera limit or reconnect a compatible media server."}
                    </p>
                  </div>
                ) : (
                  <p className="policy-camera-cap-note">
                    {activeMaxCameraInput !== null &&
                    activeMaxScreenBitrate !== null &&
                    activeMaxScreenBitrate < activeMaxCameraInput
                      ? `Per-stream limit (${activeMaxScreenBitrate} Mbps) is tighter and will take precedence.`
                      : activeMaxCameraInput !== null
                        ? `Camera publishers are capped at ${activeMaxCameraInput} Mbps.`
                        : activeMaxScreenBitrate !== null
                          ? `Inherits the ${activeMaxScreenBitrate} Mbps per-stream limit (up to 8 Mbps camera max).`
                          : "Leave blank to follow the per-stream bitrate limit."}
                  </p>
                )}
              </div>

              <BitrateTargets
                prefix="camera-target"
                resolutions={cameraResolutions}
                frameRates={cameraFrameRates}
                values={draft.cameraTargets}
                builtins={cameraBuiltinMbps}
                min={0.5}
                max={8}
                maxResolution={activeMaxResolution}
                maxFps={activeMaxFps}
                maxBitrate={activeEffectiveCameraCap}
                onChange={(key, value) =>
                  updateDraft((current) => ({
                    ...current,
                    cameraTargets: { ...current.cameraTargets, [key]: value },
                  }))
                }
              />
            </fieldset>
          </section>

          <div
            className={`policy-action-bar ${
              dirty ? "is-dirty" : saved ? "is-saved" : ""
            }`}
          >
            <div
              className={`policy-action-status ${
                saved ? "is-saved" : dirty ? "is-dirty" : ""
              }`}
              role="status"
            >
              <span className="policy-status-dot" aria-hidden="true" />
              <span>
                {saved
                  ? "Stream policy saved."
                  : reloading
                    ? "Reloading settings…"
                    : dirty
                      ? "Unsaved changes"
                      : "All changes saved"}
              </span>
            </div>
            <div className="policy-action-buttons">
              {dirty && (
                <button
                  type="button"
                  disabled={locked}
                  onClick={() => {
                    setDraft(draftFromPolicy(policy));
                    setError("");
                    setCanReloadError(false);
                    setSaved(false);
                  }}
                >
                  Discard changes
                </button>
              )}
              <button type="submit" className="admin-primary" disabled={locked}>
                {busy ? "Saving…" : "Save stream policy"}
              </button>
            </div>
          </div>
        </form>
      ) : error ? null : (
        <div className="admin-panel admin-empty">
          <p role="status">Loading stream quality settings…</p>
        </div>
      )}
    </main>
  );
}

function BitrateTargets({
  prefix,
  resolutions,
  frameRates,
  values,
  builtins,
  min,
  max,
  maxResolution,
  maxFps,
  maxBitrate,
  onChange,
}: {
  prefix: "target" | "camera-target";
  resolutions: readonly number[];
  frameRates: readonly number[];
  values: TargetMap;
  builtins: Record<number, Record<number, number>>;
  min: number;
  max: number;
  maxResolution: number | null;
  maxFps: number | null;
  maxBitrate: number | null;
  onChange: (key: string, value: string) => void;
}) {
  const camera = prefix === "camera-target";
  let hasDimmedOrCapped = false;
  for (const resolution of resolutions) {
    for (const fps of frameRates) {
      const aboveGeometry =
        (maxResolution !== null && resolution > maxResolution) ||
        (maxFps !== null && fps > maxFps);
      const raw = values[cellKey(resolution, fps)] ?? "";
      const parsed = validBitrateMbps(raw, min, max);
      const capped =
        parsed !== null && maxBitrate !== null && parsed > maxBitrate;
      if (aboveGeometry || capped) {
        hasDimmedOrCapped = true;
        break;
      }
    }
    if (hasDimmedOrCapped) break;
  }

  return (
    <div className="policy-matrix-block">
      <div className="policy-matrix-frame">
        <table
          className={`policy-matrix ${camera ? "is-camera" : "is-screen"}`}
        >
          <thead>
            <tr>
              <th scope="col">Resolution</th>
              {frameRates.map((fps) => {
                const aboveFps = maxFps !== null && fps > maxFps;
                const isBoundary = maxFps !== null && fps === maxFps;
                return (
                  <th
                    scope="col"
                    key={fps}
                    className={
                      aboveFps
                        ? "is-above-limit"
                        : isBoundary
                          ? "is-cap-boundary"
                          : undefined
                    }
                  >
                    {fps} FPS
                  </th>
                );
              })}
            </tr>
          </thead>
          <tbody>
            {resolutions.map((resolution) => {
              const aboveRes =
                maxResolution !== null && resolution > maxResolution;
              return (
                <tr key={resolution}>
                  <th
                    scope="row"
                    className={aboveRes ? "is-above-limit" : undefined}
                  >
                    <span className="policy-res-label">
                      <strong>{resolutionLabel(resolution)}</strong>
                      <small>{resolutionDimensions[resolution]}</small>
                    </span>
                  </th>
                  {frameRates.map((fps) => {
                    const key = cellKey(resolution, fps);
                    const value = values[key] ?? "";
                    const isCustom = value.trim() !== "";
                    const invalid = isOutOfRange(value, min, max);
                    const parsed = validBitrateMbps(value, min, max);
                    const aboveGeometry =
                      aboveRes || (maxFps !== null && fps > maxFps);
                    const capped =
                      parsed !== null &&
                      maxBitrate !== null &&
                      parsed > maxBitrate;
                    const builtin = builtins[resolution]?.[fps];
                    const cellClasses = [
                      "policy-cell",
                      aboveGeometry ? "is-above-limit" : "",
                      invalid
                        ? "is-invalid"
                        : capped
                          ? "is-capped"
                          : isCustom
                            ? "is-custom"
                            : "",
                    ]
                      .filter(Boolean)
                      .join(" ");
                    const title = invalid
                      ? `Enter a value from ${min} to ${max} Mbps.`
                      : capped
                        ? `Capped at ${maxBitrate} Mbps by the active bitrate limit.`
                        : aboveGeometry
                          ? "Above the current maximum resolution or frame rate."
                          : builtin != null
                            ? `Built-in HEVC target: ${builtin} Mbps`
                            : undefined;

                    return (
                      <td key={fps}>
                        <div className={cellClasses} title={title}>
                          <input
                            aria-label={`${camera ? "Camera " : ""}${resolutionLabel(resolution)} at ${fps} FPS, Mbps`}
                            aria-invalid={invalid || undefined}
                            aria-description={title}
                            name={`${prefix}-${resolution}-${fps}`}
                            type="number"
                            inputMode="decimal"
                            min={String(min)}
                            max={String(max)}
                            step="any"
                            placeholder={
                              builtin != null ? String(builtin) : "Auto"
                            }
                            value={value}
                            onChange={(event) =>
                              onChange(key, event.target.value)
                            }
                          />
                          {capped && !invalid && maxBitrate !== null ? (
                            <span
                              className="policy-cell-cap-tag"
                              aria-hidden="true"
                            >
                              ≤{maxBitrate}
                            </span>
                          ) : (
                            (isCustom || invalid) && (
                              <span
                                className="policy-cell-flag"
                                aria-hidden="true"
                              />
                            )
                          )}
                        </div>
                      </td>
                    );
                  })}
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
      <div className="policy-matrix-footer">
        <div className="policy-matrix-legend">
          <span className="policy-legend-item">
            <span className="policy-swatch is-custom" aria-hidden="true" />
            Custom override
          </span>
          <span className="policy-legend-item">
            <span className="policy-swatch is-builtin" aria-hidden="true" />
            Built-in target
          </span>
          {hasDimmedOrCapped && (
            <span className="policy-legend-item">
              <span className="policy-swatch is-capped" aria-hidden="true" />
              Outside current ceiling
            </span>
          )}
        </div>
        <span>
          {min}–{max} Mbps
        </span>
      </div>
    </div>
  );
}
