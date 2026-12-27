import { expect, test } from "@playwright/test";
import { createTestRoom } from "../scripts/test-room.js";

test("invitation prepares a private one-time handoff by mouse and keyboard", async ({
  page,
  request,
  baseURL,
}) => {
  const created = await createTestRoom(
    request,
    baseURL!,
    `Browser handoff ${Date.now()}`,
  );
  expect(created.status()).toBe(201);
  const { invitationUrl, room } = await created.json();
  const secret = new URL(invitationUrl).hash.slice("#invite=".length);
  const urls: string[] = [];
  const paths: string[] = [];
  page.on("request", (request) => {
    urls.push(request.url());
    paths.push(new URL(request.url()).pathname);
  });
  await page.clock.install();
  await page.goto(invitationUrl);
  const open = page.getByRole("button", {
    name: "Join room in PodeTelar",
    exact: true,
  });
  const installer = page.getByRole("link", {
    name: "View Windows release on GitHub",
  });
  await expect(installer).toHaveAttribute(
    "href",
    "https://github.com/Felipebmaitan/podetelar/releases/latest",
  );
  await expect(installer).toHaveAttribute("referrerpolicy", "no-referrer");
  await expect(open).toBeVisible();
  await expect(
    page.getByRole("heading", { name: "In this room" }),
  ).toBeVisible();
  const tickets = new Set<string>();
  const readLink = async () => {
    const url = new URL((await open.getAttribute("href"))!);
    expect(url.protocol).toBe("podetelar:");
    expect(url.href.includes(secret)).toBe(false);
    const ticket = url.hash.slice("#handoff=".length);
    expect(/^[A-Za-z0-9_-]{43}$/.test(ticket)).toBe(true);
    expect(tickets.has(ticket), "handoff ticket was reused").toBe(false);
    tickets.add(ticket);
    return url.href;
  };
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("Page.enable");
  for (const width of [1280, 390]) {
    await page.setViewportSize({ width, height: 800 });
    expect(
      await page.evaluate(
        () => document.documentElement.scrollWidth <= innerWidth + 1,
      ),
    ).toBe(true);
    const href = await readLink();
    const requested = new Promise<string>((resolve) =>
      cdp.once("Page.frameRequestedNavigation", (event) => resolve(event.url)),
    );
    if (width === 390) await open.press("Space");
    else await open.click();
    expect((await requested) === href).toBe(true);
    await expect(open).toBeVisible();
  }
  const [ticket] = tickets;
  const redeemed = await request.post("/api/app-links/redeem", {
    headers: { Origin: baseURL! },
    data: { ticket },
  });
  expect(redeemed.status()).toBe(200);
  expect((await redeemed.json()).invitationUrl === invitationUrl).toBe(true);
  expect(
    (
      await request.post("/api/app-links/redeem", {
        headers: { Origin: baseURL! },
        data: { ticket },
      })
    ).status(),
  ).toBe(404);
  expect(
    paths.some((path) => /\/(join|media-token|native-media-token)$/.test(path)),
  ).toBe(false);
  expect(
    (await page.request.get(`/api/rooms/${room.id}/session`)).status(),
  ).toBe(401);
  // Each activation also refreshes the link. Compare against the idle link
  // so an activation alone cannot satisfy the timer assertion.
  const idle = await readLink();
  await page.clock.fastForward(46000);
  await expect
    .poll(async () => {
      const href = await open.getAttribute("href");
      return Boolean(href && href !== idle);
    })
    .toBe(true);
  await readLink();
  expect(
    await page.evaluate(() => localStorage.length + sessionStorage.length),
  ).toBe(0);

  for (const value of [secret, ...tickets]) {
    expect(urls.some((url) => url.includes(value))).toBe(false);
  }
});

test("a bare room URL does not reveal people or offer a handoff", async ({
  page,
}) => {
  await page.goto(`/r/${"a".repeat(22)}`);
  await expect(
    page.getByText("Open a valid room invitation link to join."),
  ).toBeVisible();
  await expect(page.getByRole("button")).toHaveCount(0);
});
