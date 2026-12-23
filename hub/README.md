# fvp-hub — FVP Hub API

The server behind the FVP Hub on https://freedomvideoplayer.online.

- Phase 2: **accounts** (sign-up, sign-in, sessions, password / email changes, account deletion).
- Phase 3: **the profile Hub** (upload, browse / search, movie and profile pages, download, "My
  profiles"). Everything is free during the launch period: any signed-in account can upload and
  download; browsing needs no account. No payments, votes, reports or moderation UI yet.
- Phase 4: **the desktop app** — app sign-in with bearer tokens, "find profiles for this file" by
  fingerprint (`POST /api/match`), uploads and downloads from the app; author pseudonyms, the
  "finished" date and the source file details of each profile; the owner's upload-limit exemption.

Depends on `../crates/fvp-core` (the `.free` format, validation and Ed25519 verification shared with
the desktop app), so the Hub and the app always agree on what a valid profile is.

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
| `PROFILE_DIR` | no | Default `/data/profiles`. Where uploaded profile files are stored. Created if missing; the hub exits (code 6) at start-up if it can't write there. Put it on a persistent volume. |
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
| `GET /api/account/me` | | `{ username, email, has_email, created_at }` or 401. Session cookie **or** app token. |
| `POST /api/account/password` | `{ current_password, new_password }` | `{ ok: true }`; ends the user's other sessions |
| `POST /api/account/email` | `{ email \| null, current_password, ack_no_reset? }` | `me`; removing the email needs `ack_no_reset: true` |
| `POST /api/account/delete` | `{ current_password, confirm: "DELETE" }` | `{ ok: true }`; deletes the user (sessions, profiles and download records cascade; stored files no live profile uses are deleted), clears the cookie |
| `GET /api/hub/recent?limit=` | | `{ profiles: [card] }`: newest live profiles, latest version of each (limit 1–50, default 20) |
| `GET /api/movies/search?q=&year=` | | `{ imdb_id, movies: [{ id, imdb_id, title, year, profile_count }] }`. `q` is a title (tolerant: substring or trigram similarity on the normalised title) or an IMDb id / IMDb URL (exact). Only movies with at least one live profile. |
| `GET /api/movies/:id` | | `{ movie, profiles: [card] }` (latest versions, most downloaded first) |
| `GET /api/profiles/:id` | | Profile summary: card fields + MAPS tiers with summaries, Agenda Notice `{ text, author }`, `signer_pubkey`, `versions: [{ id, version, created_at }]` (live versions, newest first), `latest_id`. **Never the snip times, never the file.** |
| `GET /api/profiles/:id/download` | | Signed in (401 otherwise). The stored `.free`, `Content-Disposition: attachment; filename="<movie> - <profile>.free"`. Records one download per account per profile; the uploader's own downloads aren't recorded. |
| `POST /api/profiles` | `{ free, imdb_id?, title?, year?, altcha }` | Signed in + ALTCHA. 201 `{ id, movie_id, version }`. See *Uploads* below. |
| `GET /api/account/profiles` | | Signed in. `{ profiles: [card] }`: your live uploads, every version |
| `POST /api/profiles/:id/delete` | `{}` | Signed in, owner only. Marks the profile removed and deletes its file (no other live profile can use it). |
| `POST /api/app/login` | `{ username, password, device_name }` | `{ token, username }`. The desktop app's sign-in: same checks, generic error and rate limits as `/api/account/login`; no cookie. No `Origin` needed. |
| `POST /api/app/logout` | `{}` | Bearer token. Revokes it. `{ ok: true }` |
| `GET /api/account/apps` | | Website session only. `{ apps: [{ id, device_name, created_at, last_used_at }] }`: live app sign-ins, most recently used first |
| `POST /api/account/apps/:id/revoke` | `{}` | Website session only, owner only. Ends that app sign-in. |
| `POST /api/match` | `{ duration_ms, container, codec, phash_samples }` | No account, no `Origin` needed. `{ matches: [card + quality] }`, `quality` = `exact` \| `close`, exact first, at most 20. See *Matching*. 60 requests / 10 min per IP. |

**App tokens.** The desktop app can't use the cookie, so it signs in with `POST /api/app/login` and
sends `Authorization: Bearer <token>`. Accepted by: `me`, download, upload, `GET /api/account/profiles`,
app logout. Never by password / email / delete / app-sign-in management (403 `browser_only`). The
token is 32 random bytes, base64url, like session tokens; only its SHA-256 is stored
(`app_tokens.token_hash`). Expiry 180 days, sliding (renewed at most once a day when used). At most 20
per account (signing in on a 21st device ends the least recently used). Changing the password ends
every app sign-in. Expired tokens are deleted hourly. Uploads with a token still need a solved ALTCHA
challenge: the app fetches `/api/captcha/challenge` and solves it in Rust (`fvp_core::altcha`), so app
uploads are bot-gated like browser ones.

A **card** is `{ id, name, version, uploader, finished_at, source, snip_count, total_cut_ms, total_affected_ms, duration_ms,
categories: [{ name, count, ms }], maps_filtered, maps_unfiltered, has_agenda_notice, signed, downloads,
created_at, movie: { id, title, year, imdb_id } }`. `downloads` = distinct accounts that downloaded any
version of the profile. `total_cut_ms` = time skipped (union of skip snips); `total_affected_ms` = time
changed by any snip (union). Public ids are the database's positive bigint (`/hub/profile?id=42`).
`uploader` is the profile's **pseudonym** (author name), not the account's username. `finished_at` =
the file's `payload.completed_at` (when the author marked it finished) or null. `source` = the file's
`payload.source` (`{ width, height, duration_ms, bitrate_bps, container, video_codec, audio_codecs, fps }`,
any part may be missing) or null. The profile page also gets `uploaded_by_you` (true when the request's
session cookie belongs to the uploader).

### Rules

- **Username:** 3–32 chars of `[A-Za-z0-9_.-]`, starts with a letter or digit, unique case-insensitively;
  reserved: admin, administrator, root, fvp, hub, support, moderator, system, anonymous, null.
- **Password:** 10–128 characters, not equal to the username (case-insensitive). Stored as argon2id
  (m = 19 MiB, t = 2, p = 1; at most 4 hashes at once).
- **Email:** optional, unique case-insensitively. Without one, sign-up needs `ack_no_reset: true`. No email
  is ever sent in this phase (`email_verified` stays false).
- **Captcha:** sign-up needs a solved ALTCHA challenge (`maxnumber` 1,000,000: about 1–3 s in a desktop
  browser): HMAC signature checked in constant time, expiry
  10 minutes (inside the signed salt), single use (spent challenges kept in memory until they expire).
- **Login:** one generic error ("Wrong username or password."). Unknown usernames are verified against a
  dummy hash so timing doesn't reveal which accounts exist.
- **Rate limits** (in memory, see below): 10 failed password checks / 15 min per IP, 5 / 15 min per
  (IP, username) pair, so failures from elsewhere can't lock an account's owner out (wrong "current
  password" entries and `/api/app/login` count too); 5 sign-ups / hour per IP; 20 spent captchas / hour
  per IP (sign-ups and uploads, failed ones too; admins exempt on uploads); 30 captcha challenges / 10
  min per IP. Then 429.
- **Form check:** the website's sign-up and upload forms send `website_url_confirm` (an off-screen
  field people never see) and `form_ms` (time from form shown to submit). Filled field **and** under
  3 s: refused as `captcha_invalid`. One signal alone is only logged. Absent fields (the app) carry no signal.
- **CSRF:** every non-GET request needs `Content-Type: application/json` **and** `Origin` equal to
  `SITE_ORIGIN`, else 403. Exceptions to the `Origin` part only (JSON is still required): requests
  with `Authorization: Bearer …` (CSRF needs credentials a browser attaches by itself; a bearer token
  never is, and a cross-site page can't add that header without a CORS preflight, which this API
  never approves), `POST /api/app/login` (returns the token in the body, sets no cookie) and
  `POST /api/match` (read-only).
- **Body limit:** 16 KB (413, JSON), except `POST /api/profiles`: 1 MiB (the `.free` text itself at most
  768 KiB).
- **Session cookie** `fvp_session`: 32 random bytes, base64url; `HttpOnly; SameSite=Lax; Path=/;
  Max-Age=2592000` (+ `Secure` unless `COOKIE_SECURE=false`). Only its SHA-256 is stored
  (`sessions.id_hash`). Sliding 30-day expiry, renewed at most once a day. Expired sessions are deleted
  hourly.
- **Logs:** method, path, status, latency, and account events by numeric user id. Never passwords,
  tokens, cookies, request bodies or email addresses.

### Uploads

`POST /api/profiles`, in this order:

1. **Limits:** 3 uploads / hour and 10 / day per account **and** per IP (in memory, like the other
   limits), and 250 / rolling 24 hours site-wide, counted from the `profiles` table so it survives
   restarts. Then 429.
2. **Validate** with fvp-core: parse as `FreeFile`, schema version known (newer is refused),
   `validate()`. pHash samples: at most 100, each hash at most 64 characters.
3. **Signature:** if `signature` or `pubkey` is present, `fvp_core::profile::verify` must pass, else
   400 `tampered`. The result is kept in the database (`signed`, `signer_pubkey`).
4. **Wordlist** (`wordlist.txt`, whole words, simple look-alikes folded) on everything the Hub shows:
   profile name, movie title, category names, MAPS summaries, Agenda Notice text and author.
5. **Captcha** (ALTCHA, single use), checked after validation so a bad file doesn't burn it.
6. **Strip**, then serialise (pretty JSON) and hash (SHA-256) the stored copy:
   - `payload.fingerprint.filename` becomes `""` and `payload.fingerprint.size_bytes` becomes `0` (the
     uploader's copy). Duration, container, codec and pHash samples are kept: matching needs them. They
     are also stored in columns for phase 4 ("profiles for my file").
   - `signature` and `pubkey` are removed. **Signed, then stored unsigned:** stripping changes the
     signed payload, so the original signature can't verify any more. The Hub verified it at upload
     and records that (`signed`, `signer_pubkey`); the profile page's "signed" badge comes from that.
   - The top-level `uploader` handle is removed (the Hub shows the account's username).
   - Everything else is kept as written, including `authorship_history` (the author's public edit
     log) and the profile's own movie metadata. Fields the app's `FreeFile` type doesn't know are
     dropped by the parse / serialise round trip.
7. **Duplicate:** a live profile with the same stored SHA-256 gives 409 `duplicate` with `profile_id`.
   (The same profile uploaded from different copies of the film strips to the same bytes.)
8. **Movie:** the form's `imdb_id` (bare id or IMDb URL), `title` and `year` win, else the profile's
   `imdb_id`, `imdb_url`, `movie_title`, `movie_year`. A title is required. Found by IMDb id; else an
   IMDb-less movie with the same normalised title and year adopts the id; else by normalised title
   (and year); else created.
9. **Versioning:** same uploader + same movie + same profile name (case-insensitive) = a new version
   (`version` + 1, `previous_version_id`, same `lineage_id`). Older versions stay; listings show the
   latest live version (the `latest_profiles` view).
10. **Store:** the row is inserted in a transaction and the file written (`<sha>.free`, temp file +
    rename) before commit; a failed commit deletes a file nobody uses.

### Pseudonyms

A profile is published under its pseudonym: `metadata.author`, else the handle on the last
`authorship_history` entry, else the account's username. Rules: the username rules (3–32 of
`[A-Za-z0-9_.-]`, starts with a letter or digit, not reserved) plus single spaces inside (trimmed and
collapsed), case-insensitive, wordlist applies (400 `invalid_pseudonym`). A pseudonym belongs to the first
account that uploads with it (`pseudonyms` table); one account may own several. Another account's
pseudonym, or another account's username, is refused before the captcha is spent: 409
`pseudonym_taken`. Deleting the account frees its pseudonyms (cascade). Migration 0004 back-fills
existing profiles' `author` with the uploader's username and reserves those usernames as their pseudonyms.

### Owner exemption

Accounts with `users.is_admin = true` skip the per-account and per-IP upload limits (3/hour, 10/day).
The 250/day site-wide cap still applies. No UI: set it in the database
(`UPDATE users SET is_admin = true WHERE username_lower = '…';`).

### Matching

`POST /api/match` takes the fingerprint the app computed for an open video (never its file name or
size). The database pre-filters the latest live versions by stored duration (±3 %, at least ±2 s,
closest first, at most 2000), then each is scored with fvp-core's `score_against`, the same scoring
the app uses for `.free` files in a video's folder. Both sides' file name and size are set to
different placeholders, so "both unknown" never counts as the same file. Exact (same pictures by
pHash and length within 2 s, …) is reported as `exact`, Soft as `close`; Weak (only the length
agrees) is not offered. Sorted exact first, then most downloaded, then newest.

### Storage

`PROFILE_DIR/<sha256>.free`, immutable and content-addressed. A file is deleted when its profile is
removed by its uploader or the uploader's account is deleted, as long as no other live profile uses
the same hash. A removed profile keeps its database row (summary, `status = 'removed'`) until the
account is deleted.

### Account deletion and profiles

Deleting an account deletes its profiles (every version, `ON DELETE CASCADE`), their download
records, the account's own download records, and the stored files no other live profile uses.
Nothing is kept "anonymised".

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

For uploads also set `$env:PROFILE_DIR = "$env:TEMP\fvp-profiles"`. Then `npm run dev` in `website\`: Astro's dev server proxies `/api` to `127.0.0.1:8080`, so
http://localhost:4321/signup works end to end.

Tests (no database needed): `cargo test`. Release build: `cargo build --release`.

## Deploy (Coolify, Netcup)

- **Build pack:** Dockerfile. **Build context / base directory:** the repo root (`/`).
  **Dockerfile:** `hub/Dockerfile`. The root `.dockerignore` limits the context to `hub/` and `crates/`
  (the hub depends on `crates/fvp-core`).
- **Port:** 8080 (container). **No public domain**: it's reached only through the website's nginx.
- **Network:** the shared `coolify` network with the alias **`fvp-hub`** (nginx proxies to
  `http://fvp-hub:8080`).
- **Env:** `DATABASE_URL`, `ALTCHA_HMAC_KEY`, `SITE_ORIGIN=https://freedomvideoplayer.online`
  (`PROFILE_DIR` defaults to `/data/profiles`).
- **Persistent storage:** a volume mounted at **`/data`** (profile files live in `/data/profiles`). The
  image creates `/data` owned by uid 10001, so a new named volume works as-is; a bind-mounted host
  directory must be `chown 10001:10001`. Back it up with the database: the rows point at these files.
- **Database:** a PostgreSQL resource on the same network; back it up with the other databases.
  Migration 0002 runs `CREATE EXTENSION IF NOT EXISTS pg_trgm` (a trusted extension: the database
  owner may create it on PostgreSQL 13+; the official postgres:17 image ships it).
- The image runs as a non-root user (uid 10001) and has a Docker `HEALTHCHECK` (`fvp-hub healthcheck`
  → `GET /api/health`).

The website's nginx allows request bodies up to 1100 KB on `/api/` (for uploads; the hub enforces
the per-route limits). The website needs no other settings for this: if the hub is down, nginx still serves the site and
`/api/*` answers 503 JSON.
