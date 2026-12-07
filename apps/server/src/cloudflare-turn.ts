import { z } from "zod";
import type { Config } from "./config.js";

const turnUrls = new Set([
  "turn:turn.cloudflare.com:3478?transport=udp",
  "turn:turn.cloudflare.com:443?transport=udp",
  "turn:turn.cloudflare.com:3478?transport=tcp",
  "turn:turn.cloudflare.com:80?transport=tcp",
  "turns:turn.cloudflare.com:5349?transport=tcp",
  "turns:turn.cloudflare.com:443?transport=tcp",
]);
const iceResponse = z.object({
  iceServers: z
    .array(
      z.object({
        urls: z.array(z.string()).min(1).max(12),
        username: z.string().min(1).max(512).optional(),
        credential: z.string().min(1).max(512).optional(),
      }),
    )
    .max(4),
});

export async function cloudflareIceServers(
  config: NonNullable<Config["cloudflareTurn"]>,
  ttl: number,
  fetcher: typeof fetch = fetch,
) {
  try {
    const response = await fetcher(
      `https://rtc.live.cloudflare.com/v1/turn/keys/${config.keyId}/credentials/generate-ice-servers`,
      {
        method: "POST",
        headers: {
          Authorization: `Bearer ${config.keySecret}`,
          "Content-Type": "application/json",
        },
        body: JSON.stringify({ ttl }),
        redirect: "error",
        signal: AbortSignal.timeout(4000),
      },
    );
    if (!response.ok) {
      await response.body?.cancel();
      return null;
    }
    const parsed = iceResponse.safeParse(await response.json());
    if (!parsed.success) return null;
    const servers = parsed.data.iceServers.flatMap((server) => {
      const urls = server.urls.filter((url) => turnUrls.has(url));
      return urls.length && server.username && server.credential
        ? [{ urls, username: server.username, credential: server.credential }]
        : [];
    });
    return servers.length ? servers : null;
  } catch {
    return null;
  }
}
