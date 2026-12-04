# fvp-hub — FVP Hub API

The server behind the FVP Hub on https://freedomvideoplayer.online. Phase 2: **accounts only**
(sign-up, sign-in, sessions, password / email changes, account deletion). No profiles, uploads or
payments yet.

Rust + axum + sqlx + PostgreSQL. Standalone Cargo project (not in a workspace). Every route is under
`/api`; the website's nginx proxies `/api/` here, so browsers only ever talk to the site's own origin.

## Environment

| Variable | Required | Meaning |
|---|---|---|
| `DATABASE_URL` | yes | `postgres://user:password@host:5432/db` |
| `ALTCHA_HMAC_KEY` | yes | Secret for signing captcha challenges, at least 32 bytes (`openssl rand -hex 32`). Changing it invalidates open challenges only. |
| `SITE_ORIGIN` | yes | The site's origin, e.g. `https://freedomvideoplayer.online`. POST requests must carry exactly this `Origin`. |
| `BIND_ADDR` | no | Default `0.0.0.0:8080`. |
| `COOKIE_SECURE` | no | Default `true`. Set `false` only for local development over plain http. |
| `RUST_LOG` | no | Default `info,sqlx=warn`. |

Missing or invalid settings stop the server at start-up with a list of every problem (exit code 2).
Migrations in `migrations/` run automatically at start-up.

## Endpoints

Errors are always JSON: `{ "error": "<code>", "message": "<human text>" }`. 429 responses carry
`Retry-After`.

| Method & path | Body | Result |
|---|---|---|
| `GET /api/health` | | `{ "ok": true }`, or 503 when the database is unreachable |
| `GET /api/captcha/challenge` | | ALTCHA challenge (classic v1 format: `algorithm, challenge, maxnumber, salt, signature`) |
| `POST /api/account/signup` | `{ username, password, email?, ack_no_reset?, altcha }` | 201 + `me`, sets the session cookie |
| `POST /api/account/login` | `{ username, password }` | `me`, sets the session cookie |
| `POST /api/account/logout` | `{}` | `{ ok: true }`, deletes the session, clears the cookie |
| `GET /api/account/me` | | `{ username, email, has_email, created_at }` or 401 |
| `POST /api/account/password` | `{ current_password, new_password }` | `{ ok: true }`; ends the user's other sessions |
| `POST /api/account/email` | `{ email \| null, current_password, ack_no_reset? }` | `me`; removing the email needs `ack_no_reset: true` |
| `POST /api/account/delete` | `{ current_password, confirm: "DELETE" }` | `{ ok: true }`; deletes the user (sessions cascade), clears the cookie |

### Rules

- **Username:** 3–32 chars of `[A-Za-z0-9_.-]`, starts with a letter or digit, unique case-insensitively;
  reserved: admin, administrator, root, fvp, hub, support, moderator, system, anonymous, null.
- **Password:** 10–128 characters, not equal to the username (case-insensitive). Stored as argon2id
  (m = 19 MiB, t = 2, p = 1; at most 4 hashes at once).
- **Email:** optional, unique case-insensitively. Without one, sign-up needs `ack_no_reset: true`. No email
  is ever sent in this phase (`email_verified` stays false).
- **Captcha:** sign-up needs a solved ALTCHA challenge: HMAC signature checked in constant time, expiry
  10 minutes (inside the signed salt), single use (spent challenges kept in memory until they expire).
- **Login:** one generic error ("Wrong username or password."). Unknown usernames are verified against a
  dummy hash so timing doesn't reveal which accounts exist.
- **Rate limits** (in memory, see below): 10 failed password checks / 15 min per IP, 5 / 15 min per
  username (wrong "current password" entries count too), 5 sign-ups / hour per IP. Then 429.
- **CSRF:** every non-GET request needs `Content-Type: application/json` **and** `Origin` equal to
  `SITE_ORIGIN`, else 403.
- **Body limit:** 16 KB (413, JSON).
- **Session cookie** `fvp_session`: 32 random bytes, base64url; `HttpOnly; SameSite=Lax; Path=/;
  Max-Age=2592000` (+ `Secure` unless `COOKIE_SECURE=false`). Only its SHA-256 is stored
  (`sessions.id_hash`). Sliding 30-day expiry, renewed at most once a day. Expired sessions are deleted
  hourly.
- **Logs:** method, path, status, latency, and account events by numeric user id. Never passwords,
  tokens, cookies, request bodies or email addresses.

### Why the rate limiter is in memory (not a `login_attempts` table)

The hub runs as one container and the records only matter for 15–60 minutes. Keeping them in memory
means IP addresses are never written to disk, and a restart only ever clears counters (it can't lock
anyone out). The same goes for spent captcha challenges: after a restart a challenge spent in the last
10 minutes could be replayed once, which is acceptable for a sign-up captcha. If the hub ever runs as
several replicas, move both to Postgres.

### Client IP (for the per-IP limits)

The chain is visitor → Coolify's Traefik → website nginx → hub.

- The website's nginx uses the realip module: it trusts `X-Forwarded-For` only from private addresses
  (Traefik on the Docker network) and takes the right-most untrusted entry, so `$remote_addr` is the
  visitor. It then sends the hub **`X-Forwarded-For: $remote_addr`** (exactly one entry).
- The hub trusts `X-Forwarded-For` only when the TCP peer is a private / loopback address (nginx on the
  Docker network), and then uses only the **last** entry. From any other peer the header is ignored and
  the peer address is used.

## Run locally

Needs a PostgreSQL you can reach (none is bundled).

```powershell
. C:\Dev\Freedom_video_player\scripts\dev-env.ps1   # MSVC linker
cd C:\Dev\Freedom_video_player\hub
$env:DATABASE_URL = "postgres://fvp:fvp@localhost:5432/fvp_hub"
$env:ALTCHA_HMAC_KEY = "dev-only-key-dev-only-key-dev-only-key"
$env:SITE_ORIGIN = "http://localhost:4321"
$env:COOKIE_SECURE = "false"
$env:BIND_ADDR = "127.0.0.1:8080"
cargo run
```

Then `npm run dev` in `website\`: Astro's dev server proxies `/api` to `127.0.0.1:8080`, so
http://localhost:4321/signup works end to end.

Tests (no database needed): `cargo test`. Release build: `cargo build --release`.

## Deploy (Coolify, Netcup)

- **Build pack:** Dockerfile. **Build context / base directory:** the repo root (`/`).
  **Dockerfile:** `hub/Dockerfile`. The root `.dockerignore` limits the context to `hub/` and `crates/`
  (phase 3 adds `crates/fvp-core` as a dependency).
- **Port:** 8080 (container). **No public domain**: it's reached only through the website's nginx.
- **Network:** the shared `coolify` network with the alias **`fvp-hub`** (nginx proxies to
  `http://fvp-hub:8080`).
- **Env:** `DATABASE_URL`, `ALTCHA_HMAC_KEY`, `SITE_ORIGIN=https://freedomvideoplayer.online`.
- **Database:** a PostgreSQL resource on the same network; back it up with the other databases.
- The image runs as a non-root user (uid 10001) and has a Docker `HEALTHCHECK` (`fvp-hub healthcheck`
  → `GET /api/health`).

The website needs no settings of its own for this: if the hub is down, nginx still serves the site and
`/api/*` answers 503 JSON.
