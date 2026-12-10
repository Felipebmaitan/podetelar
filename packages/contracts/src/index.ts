import { z } from "zod";

export const streamResolutions = [720, 1080, 1440, 2160] as const;
export const streamFrameRates = [15, 24, 30, 60, 90, 120] as const;
export const cameraResolutions = [480, 720, 1080, 1440, 2160] as const;
export const cameraFrameRates = [15, 24, 30, 60] as const;
const videoBitrate = z.number().int().min(1_000_000).max(100_000_000);
const cameraBitrate = z.number().int().min(500_000).max(8_000_000);
const automaticTargets = <
  const Resolution extends number,
  const Fps extends number,
>(
  resolutions: readonly Resolution[],
  frameRates: readonly Fps[],
  bitrate: typeof videoBitrate,
) =>
  z
    .array(
      z
        .object({
          resolution: z.literal(resolutions),
          fps: z.literal(frameRates),
          bitrateBps: bitrate,
        })
        .strict(),
    )
    .max(resolutions.length * frameRates.length)
    .refine(
      (rows) =>
        new Set(rows.map(({ resolution, fps }) => `${resolution}:${fps}`))
          .size === rows.length,
    );
export const streamPolicySchema = z
  .object({
    revision: z.number().int().nonnegative(),
    maxBitrateBps: videoBitrate.nullable(),
    maxResolution: z.literal(streamResolutions).nullable(),
    maxFps: z.literal(streamFrameRates).nullable(),
    automaticTargets: automaticTargets(
      streamResolutions,
      streamFrameRates,
      videoBitrate,
    ),
    maxCameraBitrateBps: cameraBitrate.nullable().optional(),
    cameraAutomaticTargets: automaticTargets(
      cameraResolutions,
      cameraFrameRates,
      cameraBitrate,
    ).optional(),
  })
  .strict();
export type StreamPolicy = z.infer<typeof streamPolicySchema>;
export const defaultStreamPolicy: StreamPolicy = {
  revision: 0,
  maxBitrateBps: null,
  maxResolution: null,
  maxFps: null,
  automaticTargets: [],
};

export const THUMBNAIL_INTERVAL_MS = 60_000;
export const PREVIEW_MAX_BYTES = 262_144;
export const PREVIEW_MAX_WIDTH = 960;
export const PREVIEW_MAX_HEIGHT = 540;
export const PREVIEW_TTL_MS = 180_000;
export const previewKindSchema = z.enum(["screen", "camera"]);
export type PreviewKind = z.infer<typeof previewKindSchema>;
export const trackSidSchema = z
  .string()
  .min(1)
  .max(128)
  .regex(/^[A-Za-z0-9_-]+$/);
export const previewSchema = z
  .object({
    trackSid: trackSidSchema,
    revision: z.string().regex(/^[A-Za-z0-9_-]{22}$/),
    width: z.number().int().min(1).max(PREVIEW_MAX_WIDTH),
    height: z.number().int().min(1).max(PREVIEW_MAX_HEIGHT),
    updatedAt: z.number().int().nonnegative(),
  })
  .strict();
export type Preview = z.infer<typeof previewSchema>;
export const previewAttribute = (kind: PreviewKind) =>
  `podetelar.preview.${kind}`;
export const roomIdSchema = z.string().regex(/^[A-Za-z0-9_-]{22}$/);
export const invitationSchema = z.string().regex(/^[A-Za-z0-9_-]{43}$/);
const nameSchema = z
  .string()
  .trim()
  .min(1)
  .max(60)
  .refine((value) => !/[\p{Cc}\p{Cf}]/u.test(value));

export const guestNameSchema = z.object({ displayName: nameSchema }).strict();
export const AVATAR_MAX_BYTES = 3_000_000;
export type GuestProfile = {
  participantId: string;
  displayName: string;
  avatarRevision: string | null;
  uploadsBlocked: boolean;
};
export type AdminGuestProfile = {
  id: string;
  deviceId: string;
  displayName: string;
  avatarRevision: string | null;
  uploadsBlocked: boolean;
  updatedAt: number;
  bytes: number;
  animated: boolean;
};
export type AdminGuestProfiles = {
  profiles: AdminGuestProfile[];
  nextOffset: number | null;
};

export const adminCreateRoomSchema = z.object({ name: nameSchema }).strict();
export const deviceIdSchema = z.string().regex(/^pc1_[0-9a-f]{64}$/);
export const createRoomSchema = z
  .object({
    name: nameSchema,
    displayName: nameSchema,
    deviceId: deviceIdSchema.optional(),
  })
  .strict();
export const joinRoomSchema = z
  .object({
    invitation: invitationSchema,
    displayName: nameSchema,
    deviceId: deviceIdSchema.optional(),
  })
  .strict();
export const accessChangeSchema = z
  .object({
    invitation: z.enum(["rotate", "disable"]),
    revokeSessions: z.boolean(),
  })
  .strict();
export const participantIdSchema = z.string().uuid();
export type AccessChange = z.infer<typeof accessChangeSchema>;
export type RoomAccess = {
  invitationEnabled: boolean;
  sessions: (Participant & { expiresAt: string })[];
  pendingDisconnects: number;
};
export type ChangedAccess = {
  invitationUrl?: string;
  pendingDisconnects: number;
};

export type CreateRoomInput = z.infer<typeof createRoomSchema>;
export type JoinRoomInput = z.infer<typeof joinRoomSchema>;
export type Room = { id: string; name: string; createdAt: string };
export type ManagedRoom = Room & { invitationEnabled: boolean };
export type RoomDirectory = { rooms: ManagedRoom[]; nextOffset: number | null };
export type AdminRoom = ManagedRoom & {
  members: Participant[];
  presence: "active" | "waiting" | "closing" | "unavailable";
};
export type AdminRoomDirectory = {
  rooms: AdminRoom[];
  nextOffset: number | null;
};
export type AdminCreatedRoom = { room: Room; invitationUrl: string };
export type Participant = { id: string; displayName: string };
export type RoomSession = {
  room: Room;
  participant: Participant;
  expiresAt: string;
};
export type CreatedRoom = RoomSession & { invitationUrl: string };
export type MediaAccess = {
  serverUrl: string;
  token: string;
  expiresInSeconds: number;
};
export const HARDWARE_DECODERS_ATTRIBUTE = "podetelar.decode.hardware.v1";
export const nativeMediaCapabilitiesSchema = z
  .object({
    hardwareDecoders: z
      .array(z.enum(["av1", "hevc", "h264"]))
      .max(3)
      .refine((codecs) => new Set(codecs).size === codecs.length),
  })
  .strict();
export type ApiErrorBody = { error: string };

export type UsagePoint = {
  at: number;
  durationMs: number;
  uploadedBytes: number;
  downloadedBytes: number;
};
export type UploadRoute = "udp" | "tcp" | "turn" | "unknown";
export type UploadQualityRow = {
  deviceKey: string;
  displayName: string;
  route: UploadRoute;
  cloudflareOffered: boolean;
  windows: number;
  observedMs: number;
  uploadedBytes: number;
  lossFraction: number;
  highLossWindows: number;
  rttMs: number | null;
  jitterMs: number | null;
};
export type UploadQualityReport = {
  days: number;
  rows: UploadQualityRow[];
  truncated: boolean;
};

export type ViewerQualityReport = {
  days: number;
  truncated: boolean;
  rows: {
    viewerKey: string;
    viewerName: string;
    publisherKey: string;
    publisherName: string;
    kind: "screen" | "camera";
    viewerRoute: UploadRoute;
    publisherRoute: UploadRoute;
    windows: number;
    observedMs: number;
    receivedBytes: number;
    decodedFrames: number;
    droppedFrames: number;
    freezes: number;
    freezeMs: number;
    lossFraction: number | null;
    jitterMs: number | null;
    bufferMs: number | null;
    rttMs: number | null;
  }[];
};
export type UsageReport = {
  from: number;
  to: number;
  bucketMs: number;
  lastSampleAt: number | null;
  available: boolean;
  uploadedBytes: number;
  downloadedBytes: number;
  userCount: number;
  page: number;
  retentionDays: number;
  points: UsagePoint[];
  users: {
    id: string;
    identityKind: "device" | "session";
    displayName: string;
    sessionCount: number;
    sessions: {
      id: string;
      roomId: string;
      displayName: string;
      admittedAt: number;
      uploadedBytes: number;
      downloadedBytes: number;
    }[];
    uploadedBytes: number;
    downloadedBytes: number;
    points: UsagePoint[];
  }[];
};
