import assert from "node:assert/strict";
import { createHash, randomBytes } from "node:crypto";
import { mkdtempSync, realpathSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, join } from "node:path";
import { test } from "node:test";
import { Accounts } from "../src/accounts.js";
import { buildApp } from "../src/app.js";
import { loadConfig } from "../src/config.js";

const origin = "http://localhost:5173";
const admin = "turn-test-admin-not-a-production-secret";
const keyId = "a".repeat(32);
const keySecret = "b".repeat(64);
const selected = "123456789012345678";
const unselected = "123456789012345679";
const relay = {
  urls: [
    "turn:turn.cloudflare.com:3478?transport=udp",
    "turns:turn.cloudflare.com:443?transport=tcp",
  ],
  username: "synthetic-user",
  credential: "synthetic-credential",
};

function login(accounts: Accounts, id: string) {
  const proof = randomBytes(32).toString("base64url");
  const flow = accounts.start(
    createHash("sha256").update(proof).digest("hex"),
  )!;
  const browser = accounts.authorize(flow.id)!;
  accounts.complete(accounts.consume(browser.state, browser.browser)!, {
    id,
    username: "Same display name",
  });
  const result = accounts.poll(flow.id, proof);
  assert.equal(result.status, "ready");
  return result.token;
}

test("only the selected signed-in native participant gets the relay on room connection", async () => {
  const dir = mkdtempSync(join(tmpdir(), "podetelar-cloudflare-turn-"));
  const config = loadConfig({
    PUBLIC_URL: origin,
    ADMIN_TOKEN: admin,
    LIVEKIT_API_KEY: "turn-test-key",
    LIVEKIT_API_SECRET: "turn-test-sfu-not-a-production-secret",
    DATABASE_PATH: join(dir, "rooms.db"),
    CLOUDFLARE_TURN_KEY_ID: keyId,
    CLOUDFLARE_TURN_KEY_SECRET: keySecret,
  });
  config.webRoot = join(dir, "no-web");
  const now = () => 1_700_000_000_000;
  const accounts = new Accounts(config.databasePath, origin, now);
  const selectedLogin = login(accounts, selected);
  const otherLogin = login(accounts, unselected);
  accounts.close();
  let requests = 0;
  let available = true;
  let duringIssuance: (() => Promise<unknown>) | undefined;
  const app = await buildApp(config, {
    usagePolling: false,
    now,
    cloudflareFetch: async (url, init) => {
      requests++;
      assert.equal(
        url,
        `https://rtc.live.cloudflare.com/v1/turn/keys/${keyId}/credentials/generate-ice-servers`,
      );
      assert.equal(init?.redirect, "error");
      assert.equal(
        new Headers(init?.headers).get("authorization"),
        `Bearer ${keySecret}`,
      );
      assert.deepEqual(JSON.parse(String(init?.body)), { ttl: 86400 });
      await duringIssuance?.();
      return available
        ? Response.json({
            iceServers: [
              { urls: ["stun:stun.cloudflare.com:3478"] },
              {
                ...relay,
                urls: [
                  ...relay.urls,
                  "turn:unrelated.example:3478?transport=udp",
                ],
              },
            ],
          })
        : new Response(null, { status: 502 });
    },
  });
  try {
    const setCookie = (value: unknown) => String(value).split(";")[0]!;
    const adminLogin = await app.inject({
      method: "POST",
      url: "/api/admin/login",
      headers: { origin },
      payload: { password: admin },
    });
    const adminCookie = setCookie(adminLogin.headers["set-cookie"]);
    const toggle = (enabled: boolean, cookie = adminCookie) =>
      app.inject({
        method: "POST",
        url: `/api/admin/accounts/${selected}`,
        headers: { origin, cookie },
        payload: {
          action: enabled
            ? "enable-cloudflare-turn"
            : "disable-cloudflare-turn",
        },
      });
    const directory = async () => {
      const response = await app.inject({
        url: "/api/admin/accounts",
        headers: { cookie: adminCookie },
      });
      assert.equal(response.statusCode, 200);
      assert.ok(!response.body.includes(keySecret));
      const data = response.json();
      assert.equal(data.cloudflareTurnAvailable, true);
      return data.accounts.find(
        (account: { userId: string }) => account.userId === selected,
      ).cloudflareTurn;
    };
    assert.equal(await directory(), 0);
    assert.equal((await toggle(true, "")).statusCode, 401);
    assert.equal((await toggle(true)).statusCode, 204);
    assert.equal(await directory(), 1);
    const created = await app.inject({
      method: "POST",
      url: "/api/rooms",
      headers: { origin, authorization: `Bearer ${admin}` },
      payload: { name: "TURN room", displayName: "Creator" },
    });
    assert.equal(created.statusCode, 201);
    const roomUrl = `/api/rooms/${created.json().room.id}`;
    const invitation = new URLSearchParams(
      new URL(created.json().invitationUrl).hash.slice(1),
    ).get("invite");
    const participant = async (token?: string) => {
      const response = await app.inject({
        method: "POST",
        url: `${roomUrl}/join`,
        headers: {
          origin,
          ...(token ? { authorization: `Bearer ${token}` } : {}),
        },
        payload: { displayName: "Same display name", invitation },
      });
      assert.equal(response.statusCode, 200);
      return setCookie(response.headers["set-cookie"]);
    };
    const selectedRoom = await participant(selectedLogin);
    const otherRoom = await participant(otherLogin);
    const guest = await participant();
    const media = async (cookie: string, supported = true, native = true) => {
      const response = await app.inject({
        method: "POST",
        url: `${roomUrl}/${native ? "native-" : ""}media-token`,
        headers: {
          origin,
          cookie,
          ...(supported ? { "x-podetelar-cloudflare-turn": "1" } : {}),
        },
        payload: { hardwareDecoders: ["h264"] },
      });
      assert.equal(response.statusCode, 200);
      assert.equal(response.headers["cache-control"], "no-store");
      assert.ok(!response.body.includes(keySecret));
      return response.json().cloudflareTurn;
    };
    assert.equal(await media(guest), undefined);
    assert.equal(await media(otherRoom), undefined);
    assert.equal(await media(selectedRoom, false), undefined);
    assert.equal(await media(selectedRoom, true, false), undefined);
    assert.equal(requests, 0);
    assert.deepEqual(await media(selectedRoom), [relay]);
    available = false;
    assert.equal(await media(selectedRoom), undefined);
    available = true;
    duringIssuance = async () =>
      assert.equal((await toggle(false)).statusCode, 204);
    assert.equal(await media(selectedRoom), undefined);
    assert.equal(await directory(), 0);
    assert.equal(await media(selectedRoom), undefined);
    assert.equal(requests, 3);
  } finally {
    await app.close();
    const real = realpathSync(dir);
    assert.equal(dirname(real), realpathSync(tmpdir()));
    assert.ok(basename(real).startsWith("podetelar-cloudflare-turn-"));
    rmSync(real, { recursive: true });
  }
});
