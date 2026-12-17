# Cloudflare Named Tunnel (Mobile WebUI)

Current contract for exposing Canban's self-hosted **Mobile Web App (PWA)** over HTTPS using a **Cloudflare Named Tunnel** (`cloudflared`) alongside—or instead of—**Tailscale Serve**.

Canban's Mobile WebUI gateway listens on loopback (`127.0.0.1:7421` by default). Enabling an optional **Cloudflare Named Tunnel** lets you reach the Mobile Web App from iOS Safari or Android Chrome over your own HTTPS hostname without opening router ports, managing TLS certificates, or installing Tailscale on your phone.

> **Named Tunnels:** Canban uses **Cloudflare Named Tunnels** bound to your own Cloudflare account and custom HTTPS hostname.

## Prerequisites

Install the `cloudflared` binary on the machine running Canban (`Canban.app` or headless `canband`):

- **macOS (Homebrew):**
  ```sh
  brew install cloudflared
  ```
- **Linux:** Install Cloudflare's official `cloudflared` package (`.deb` / `.rpm`) or standalone binary from [Cloudflare's `cloudflared` downloads](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/) and ensure `cloudflared` is in `PATH`.

> **Do not run `cloudflared service install`:** Canban spawns, monitors, and terminates the `cloudflared` child process automatically whenever the Mobile WebUI gateway starts or stops. You do not need system service units or local `config.yml` files.

## Step 1: Create a Named Tunnel in Cloudflare Zero Trust

1. Sign in to the [Cloudflare Zero Trust dashboard](https://one.dash.cloudflare.com/).
2. Navigate to **Networks → Tunnels** and click **Create a tunnel**.
3. Choose **Cloudflared**, give the tunnel a name (for example `canban-home`), and save.
4. Copy the **Tunnel Token** shown on the connector installation step (you only need the token string itself—do not run the `cloudflared service install` command).
5. Open the **Public Hostname** tab and add a route:
   - **Subdomain / Domain:** e.g., `canban.yourdomain.com`
   - **Service Type:** `HTTP`
   - **URL:** `127.0.0.1:7421` (matching Canban's Mobile WebUI port)
   Cloudflare automatically creates the CNAME DNS record and provisions HTTPS TLS.

## Step 2: Configure Canban

### Option A: Desktop Settings

1. Open **Settings → Hosts → Mobile WebUI** in Canban.
2. Enable **Cloudflare Tunnel**.
3. Enter your **Public URL** (`https://canban.yourdomain.com`) and paste your **Tunnel Token**.
4. Click **Save**. Canban encrypts the token in its local Vault, starts `cloudflared`, and surfaces live status (`Starting` → `Connected` / `Reconnecting` / `Error`).
5. Generate a pairing QR code / link from Desktop and open it on your phone (then tap **Add to Home Screen** in iOS Safari or Android Chrome).

### Option B: Headless CLI

Pass the public URL via flags and supply the token through an environment variable (default `CANBAN_CF_TUNNEL_TOKEN`, or override with `--cloudflare-token-env <VAR>`):

```sh
export CANBAN_CF_TUNNEL_TOKEN="<your-tunnel-token>"
canban web start --cloudflare-tunnel --cloudflare-url https://canban.yourdomain.com
```

In a second terminal, generate a one-time pairing code and QR code:

```sh
canban web pair
```

`canban web pair` automatically selects the active **Cloudflare Tunnel** HTTPS URL (or the active **Tailscale Serve** HTTPS URL when Cloudflare Tunnel is off).

## Step 3: Add Cloudflare Access (Strongly Recommended)

Adding a **Cloudflare Access** self-hosted application policy puts authentication in front of your hostname at Cloudflare's edge, blocking scanners and unauthenticated visitors before any traffic reaches your machine:

1. In [Cloudflare Zero Trust](https://one.dash.cloudflare.com/), go to **Access → Applications → Add an application → Self-hosted**.
2. Set the application domain to `canban.yourdomain.com`.
3. Add an **Allow** policy restricted to your identity (for example, your email address via One-Time PIN or your GitHub account).
4. Save the policy.

## Coexistence with Tailscale Serve

Cloudflare Named Tunnel and **Tailscale Serve** are independent and can run **simultaneously**:

- Enabling, reconfiguring, or disabling Cloudflare Tunnel does not disrupt Tailscale Serve (and vice versa).
- Both proxies terminate TLS and forward requests to the same local Mobile WebUI gateway (`127.0.0.1:7421`).
- You can use Tailscale Serve on tailnet devices while keeping a Cloudflare Named Tunnel available for devices outside your tailnet.

## Security Model

Canban treats public HTTPS exposure as defense in depth:

- **Vault-encrypted token & env-only injection:** The Tunnel Token is encrypted at rest in Canban's local SQLite Vault (`XChaCha20-Poly1305`, keyed by `<CANBAN_HOME>/vault.key`) and passed to `cloudflared` strictly via the `TUNNEL_TOKEN` environment variable. It is never written to plaintext JSON (`web_server.json`), never passed in CLI arguments, and never returned by any RPC.
- **Default-deny for unpaired visitors:** Unpaired browsers cannot view Projects, Cards, Chats, Diffs, or invoke RPCs. Unauthenticated session checks also omit the host machine name.
- **Explicit one-time pairing & per-IP rate limiting:** Pairing requires an explicit one-time **8-character code** (10-minute TTL) generated from Desktop or `canban web pair`. Failed attempts are rate-limited per client IP via `CF-Connecting-IP` (alongside a global brute-force cap), and probes when no pairing code is active do not lock out the owner.
- **Strict origin, HTTPS & cookie boundaries:** Requests are validated against `Origin` plus `CF-Visitor` / `X-Forwarded-Proto` HTTPS headers, sessions use 256-bit `HttpOnly; Secure; SameSite=Lax` cookies, and the gateway enforces a strict RPC allowlist that blocks shell, terminal, file, device, and admin methods.

## Diagnostics & Troubleshooting

- **Check `cloudflared` detection:** Open **Settings → Diagnostics** to verify that `cloudflared` is discovered in `PATH` and inspect its version.
- **Port mismatch (502 Bad Gateway):** The **Service URL** configured on your Cloudflare Public Hostname (`http://127.0.0.1:<port>`) must match Canban's Mobile WebUI listening port (default `7421`). Whenever you change the Mobile WebUI port in Canban, update the Public Hostname target in Cloudflare Zero Trust to match.
- **Do not enable "Cache Everything" on `/api/*`:** Cloudflare Cache Rules or Page Rules that cache `/api/*` break pairing, session cookies, RPC responses, and real-time event streams. Keep Cloudflare's default caching behavior or add an explicit **Bypass cache** rule for `/api/*`.
- **Avoid duplicate connectors:** Do not run `cloudflared service install` with the same Tunnel Token that Canban manages, or two connectors will compete for the same tunnel.
- **Auth / token errors:** If Cloudflare rejects the Tunnel Token (revoked or malformed), Canban stops reconnecting and displays an error state until you save a valid token.
