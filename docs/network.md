# Recovery and TLS relay

Native clients use automatic routing across SFU UDP/TCP and configured TURN.
When an active peer connection stays disconnected for three seconds, the
native SDK starts an ICE restart so it can find a usable route sooner. Short
interruptions can recover in place, and a failed restart still falls back to
a full reconnect. The app restores existing Watch selections when media returns.
The SDK bounds reconnect starts to ten attempts over 60 seconds, with a ten-second
signaling timeout and a 15-second deadline for the usual join attempt. Terminal failure
requires an explicit retry.

Diagnostics expose aggregate route, RTT and RTP counters. Candidate addresses,
SDP, credentials and raw RTC reports stay out of UI snapshots and logs. The
administrator-protected `/api/diagnostics` returns aggregate signaling counters.
Unknown fields remain unavailable rather than inferred.

## Cloudflare relay for a Discord account

Create a dedicated key in [Cloudflare Realtime TURN](https://developers.cloudflare.com/realtime/turn/generate-credentials/).
For GitHub CD, store the key ID and secret in the `production` environment as
`CLOUDFLARE_TURN_KEY_ID` and `CLOUDFLARE_TURN_KEY_SECRET`. The deployment sends
them on the restricted SSH command’s standard input and writes them into the
private `shared/release.env`. Run **Deploy VPS** with **Reapply Cloudflare TURN
production secrets** when rotating the key on an already deployed release.
To clear CD-managed credentials, remove both secrets and run the same option.

For deployments outside GitHub CD, set the same variables in the app's private
environment and recreate the app container. Keep the public SFU IPv4 and its
media UDP port reachable from Cloudflare, which relays media to public IPv4 peers.

In the administrator dashboard, open **Discord → Accounts**, expand the
account and select **Use Cloudflare relay** under **Media routing**. This takes
effect on that account's next room join in a current desktop app, including
joins from a Discord voice channel. People join and watch as usual. The app
tries Cloudflare for that connection, including any media the participant
publishes. If credentials cannot be issued or the first connection attempt
fails, the app tries its usual media routing. Existing connections keep their
current settings until the next join. While Cloudflare carries the media, the
desktop app uses the normal default watching budget and adjusts to live
receiver feedback, since the VPS speed test measures a different path.

The API issues temporary credentials for the remaining room session, and
keeps the TURN key on the server. Disabling the setting stops new issuance.
The VPS still sends a copy of each subscribed stream to the relay. Cloudflare
tracks that traffic under [Realtime pricing](https://developers.cloudflare.com/realtime/sfu/platform/pricing/).

To qualify on the deployed server, watch the same live stream from a selected
account and an unselected account. Confirm the selected desktop connection
uses a relay and verify the allocation in Cloudflare Realtime analytics. Unset
the preference and rejoin to compare playback, loss and RTT from the affected
network. A connected room alone may indicate successful fallback.

## Screen upload quality history

The administrator **Usage → Screen upload quality** section compares each PC’s
screen uploads by the SFU’s selected UDP, TCP, TURN, or unknown transport. The
Cloudflare column records whether the session was offered Cloudflare credentials.
A TURN sample can come from a different relay if the client fell back.

The SFU supplies packet loss, received video bytes, publisher ICE RTT, and peak
jitter for active screen upload windows. A window spanning an ICE route change
is grouped under Unknown. The app saves at most one window per session and
route every 30 seconds for 14 days. The report shows the last 7 days by default
and counts sampled windows with at least 2% packet loss. Samples link to
the existing PC usage identity. The collector keeps candidate addresses, raw
WebRTC reports, and media out of storage. This server feature works with
existing desktop releases.

Compare sessions from the same PC at similar stream settings with the relay
enabled and disabled. The report describes the publisher-to-SFU path. The
sampling can miss periods with no packets. Viewer freezes also depend on the
viewer’s connection and device. For quota use,
Cloudflare reports relay-client egress in
[TURN analytics](https://developers.cloudflare.com/realtime/turn/analytics/).

## Viewer playback quality history

Updated desktop clients send an aggregate about every 15 seconds while
subscribed to a screen or camera. The diagnostics panel can stay closed.
The administrator Usage page shows the last seven days by viewer and
publisher PC, stream kind, and sampled route. The server retains the windows
for 14 days. Samples include playback freezes, freeze time, dropped and decoded
frames, packet loss, jitter, jitter-buffer delay, and selected viewer ICE RTT.
The publisher route describes overlapping screen upload samples. Multiple
route labels or a lack of matching upload samples appear as Unknown.

WebRTC reports completed freezes after frames resume. Rates describe the
reported playback windows and can miss short watches or outages that end the
subscription. SDK dropped frames describe the WebRTC receiver. They do not
include frames overwritten in PodeTelar’s presentation queue. Compare the same
PCs with similar settings and viewer routes.
The collection sends window totals and a route label, with no media,
addresses, raw RTC reports, or credentials in the sample. Older clients
continue to watch normally and do not supply these windows.

## Linux qualification overlay

LiveKit v1.13.11 advertises its embedded TLS relay on **443**, irrespective of its configured listener port. A shared host needing another port can use its supported external TURN configuration. PodeTelar pins official Coturn **4.18.0-r0** by digest. This keeps the existing HTTPS listener separate; a network allowing only 443 still needs a suitable dedicated TURN address on 443. A UDP-blocked test does not certify that stricter network.

From the Linux repository, supply actual addresses and a valid certificate hostname/IP. TURN DNS must reach the server directly, without an HTTP-only proxy. Run as the private configuration/certificate owner; the addresses below are documentation examples:

```sh
export TURN_PUBLIC_HOST=relay.example.com
export TURN_PUBLIC_IP=192.0.2.1
export TURN_TLS_PORT=5349
export PODETELAR_UID="$(id -u)"
export PODETELAR_GID="$(id -g)"
export TURN_CERT_FILE=/absolute/private/path/fullchain.pem
export TURN_KEY_FILE=/absolute/private/path/privkey.pem
node scripts/setup-relay.mjs
docker compose --env-file .env -f compose.yaml -f deploy/relay/compose.yaml up -d
```

The generator validates addresses/ports, preserves an existing 32-byte secret, and writes ignored files under `.local/relay` with mode 0600. The relay reads the secret in its configuration; the SFU reads the same secret from a file. No secret is printed or placed in process arguments. Match mount ownership to the container UID/GID and keep the key/config directory private. This Linux qualification overlay retains loopback web/signaling bindings. See [deployment](deployment.md) for production HTTPS and renewal.

Coturn permits TLS client connections with participant-specific HMAC credentials from the SFU, initially valid for five minutes. Plaintext client listeners, DTLS, CLI and TCP relaying are disabled. An explicit SFU-IP exception plus IPv4/IPv6 deny ranges restricts destinations to that SFU. Allocation lifetimes, quotas, ports and container resources are bounded. Open TLS to intended clients and allow UDP between SFU and allocation ports 30000–30127, including Docker's container-to-host path. Clients need no public UDP on this route.

Limits are 1 CPU/512 MiB for the SFU and 0.5 CPU/128 MiB for TURN, with PID/read-only/tmpfs limits. The Coturn binary has a file capability, so its otherwise dropped set retains `NET_BIND_SERVICE` for execution. TURN allocation bandwidth guards do not provide a host-wide shaper or certify five-stream throughput.

## Checks

`npm run check` covers relay configuration and diagnostic policies. Use
`npm run native:room-smoke` for local native recovery and subscription behavior.
On Windows, run `npm run native:room-smoke -- --media-outage -g "UDP path"`
to interrupt the isolated SFU's UDP path while signaling stays up. The check
requires both newly decoded video and audio after recovery.
Production relay qualification must exercise actual native clients with UDP
blocked, verify TLS media and certificate names, reject invalid credentials and
continue decoding beyond credential/allocation renewal. Test a port-443-only
network separately if it is a supported deployment target. Local SFU checks do
not establish WAN or restrictive-network behavior.

Primary references: [pinned SFU ICE/TURN generation](https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/roommanager.go), [external TURN fields](https://github.com/livekit/livekit/blob/v1.13.11/pkg/config/config.go), [Coturn configuration/peer-policy precedence](https://github.com/coturn/coturn/blob/4.18.0/examples/etc/turnserver.conf), [official release](https://github.com/coturn/coturn/releases/tag/docker%2F4.18.0-r0), [RTC candidate statistics](https://www.w3.org/TR/webrtc-stats/#rtcicecandidatestats-dictionary).
