# AGENTS.md — phone-panel-from-hell

Audience: AI coding agents. Dense on purpose. Read fully before changing anything; the "Pitfalls" section is the
expensive knowledge.

## What it is

An old Android phone, plugged into a Linux desktop by USB (or on the same Wi-Fi), becomes an always-on status panel.

- **Agent** (`src/`, Rust, binary `hellpanel`): runs on the PC as a systemd user service. Serves one HTML page and
  streams data over SSE. Measures only while a client is connected. ~2–4 MB RSS, ~0 % CPU idle, ~0.2 % CPU with one
  client at 250 ms.
- **Client** (`web/panel.html`): one file, ES5, no build step, no dependencies. Every view lives in the same page.
- **Android app** (`app/`, ~12 KB APK, Java, no Gradle): full-screen WebView set as the launcher (HOME), so it comes
  back by itself after a reboot.

Reference hardware: LG G3 Stylus (LG-D690), Android 5.0.2, System WebView 95, 1 GB RAM, 640×360 CSS px in landscape.
PC: Arch-based Linux, Hyprland (Wayland), PipeWire, AMD Ryzen + AMD GPU, user systemd, adb installed.

## File map

| Path | Role |
|------|------|
| `src/main.rs` | `App` state, spawns tasks, binds the two listeners, memory watch |
| `src/config.rs` | TOML config with a default for every key; `$HELLPANEL_CONFIG` overrides the path |
| `src/hub.rs` | SSE fan-out: last value per event (replayed to new clients), client count (`watch`) to gate measurers |
| `src/web.rs` | axum routes, page build (placeholder substitution), buttons/wake launch, place, doorbell trigger |
| `src/metrics.rs` | CPU / GPU / RAM / network (fast), temperatures / GPU power / ping (slow), disks, 6-min history |
| `src/procs.rs` | process table (own SSE stream, only while that view is open) |
| `src/weather.rs` | Open-Meteo (no key), every 15 min while watched |
| `src/media.rs` | MPRIS over D-Bus (zbus): now playing |
| `src/audio.rs` | default sink mute state (libpulse, works with pipewire-pulse), own thread |
| `src/notifs.rs` | desktop notifications via D-Bus `BecomeMonitor`, last 20, persisted |
| `src/adb.rs` | keeps `adb reverse tcp:PORT tcp:PORT` set, speaking the adb server protocol |
| `src/doorbell.rs` | Home Assistant websocket subscription; on "on" → doorbell view with cameras |
| `src/limits.rs` | panel-port listener: connection caps, request/idle timeouts; token bucket for button presses |
| `src/util.rs` | helpers (`~` expansion, atomic save, base64, local time) |
| `web/panel.html` | client; `I18N` table (`en`, `es`) |
| `web/panelmono-*.woff2` | IBM Plex Mono subsets (OFL, renamed), embedded as base64 into the page at startup |
| `app/` | `AndroidManifest.xml`, `java/dev/hellpanel/MainActivity.java`, `Containerfile`, `build`, `build-in-container.sh` |
| `systemd/hellpanel.service` | user unit (`MemoryMax=64M`, `Restart=always`) |
| `install` | build + install binary + unit + example config (if missing) + restart |
| `config.example.toml` | every key, commented |

## Architecture

```
phone WebView ──HTTP/SSE──> 127.0.0.1:8780 on the phone ──adb reverse (USB)──> agent :8780 (0.0.0.0)
              └─fallback──> http://PC_LAN_IP:8780 (Wi-Fi)
host scripts ──HTTP──> agent :8781 (127.0.0.1 only)
phone WebView ──WebSocket (MSE)──> go2rtc (cameras, direct, not through the agent)
```

- tokio `current_thread` runtime. Every source is a task that publishes JSON strings into `Hub`.
- `Hub::set` remembers and dedups (only sends on change); `Hub::send` is fire-and-forget (fast values).
- Gating: tasks call `hub::wait_for_clients` and race their sleep against `clients.wait_for(|n| *n == 0)`. Nobody
  watching ⇒ no reads (except a 3 s history sample so graphs are full on connect).
- Page build at startup (`web::build_panel`): replaces `/*FONT*/` (two `@font-face` with base64 data), `"__CONF__"`
  (JSON: name, lang, cameras, canWake, …), `"__POWER_ON_URL__"`, `__VERSION__` (FNV hash of the final page). The
  client compares `hello.v` with its `VERSION` and reloads if the agent was updated.

## HTTP contract

Port `port` (default 8780, 0.0.0.0) — reachable by the phone:

| Method | Path | Effect |
|--------|------|--------|
| GET | `/` | the page |
| GET | `/api/events` | SSE, main stream (events below); 503 when 32 streams (events + procs) are open |
| GET | `/api/procs` | SSE, `procs` only; counts as a separate client set |
| POST | `/api/button/{id}` | runs the configured `cmd` of button `id` (204 / 404 / 500; 429 past 20 at once + 5/s) |
| POST | `/api/wake` | if away: runs `place.wake_cmd`, at most every 15 s |
| GET | `/api/health` | `{version, uptime, clients, procs_clients}` (the app probes this) |

Port `local_port` (default 8781, 127.0.0.1 only) — host only:

| Method | Path | Effect |
|--------|------|--------|
| PUT | `/api/place` | body `{"place":"tv","panel":false}` |
| POST | `/api/doorbell/test` | fires the doorbell view without Home Assistant |
| GET | `/api/health` | same as above |

Commands (buttons, wake) run via `systemd-run --user --collect --quiet -- CMD…` so they live outside the service
cgroup (restarting the agent does not kill them). `~/` in argv is expanded.

## SSE events (`/api/events`)

| Event | Payload | Cadence |
|-------|---------|---------|
| `hello` | `{v, t, hist:{step, n, cpu[], gpu[], ram[], dn[], up[]}}` | first, on connect |
| `fast` | `{c, g, r, d, u}` — CPU %, GPU %, RAM %, down/up bytes/s | `fast_ms` (GPU refreshed every `gpu_ms`) |
| `slow` | `{cpuT, gpuT, gpuJ, gpuW, ramU, ramT, ping}` — °C, °C (edge, junction), W, bytes, ms | 2 s |
| `disks` | `[{n, p, free}]` | 60 s |
| `media` | `{app, title, artist, playing}` or `{}` | on change |
| `audio` | `{muted}` | on change |
| `weather` | `{name, current, daily}` (Open-Meteo shapes) | 15 min |
| `notifs` | `{items:[{ts, h, app, title, text, n?}]}` | on change |
| `place` | `{place, panel}` | on PUT |
| `doorbell` | `{h, ts, secs}`, then `null` after `secs` | on ring |

`/api/procs`: `procs` = `{cores, memTotal, memUsed, load, procs:[{n, cpu, mem, c}]}`, grouped by program name, every 2 s.

All remembered events are replayed on connect, so a reloaded client is complete immediately.

## Client views (`web/panel.html`)

Priority: `doorbell` > `off` (no SSE data for 20 s) > `away` (`place.panel === false`) > chosen page
(`status` | `buttons` | `procs`).

- Tap on Status: left column → Processes, elsewhere → Buttons. Buttons returns after 30 s idle, Processes after 5 min.
- `off`: PC unreachable; tap POSTs to the power-on URL (e.g. Home Assistant webhook → Wake-on-LAN). After 60 s the
  screen is dimmed. The app keeps a saved copy of the page, so this view works even when the phone boots with the PC off.
- `away`: black, minimum brightness; tap → `/api/wake`.
- `doorbell`: vibrates, full brightness, up to two go2rtc cameras over MSE (`/api/ws?src=NAME`), countdown.
- Bridge (only inside the app; no-ops in a browser): `HellPanel.brightness(0..1 | -1 system)`, `.vibrate(ms)`,
  `.reload()`, `.version()`.

Styling: blue/cyan text-mode look (Norton Commander style, 1990s DOS file manager). Pure CSS, change the `:root`
variables and the `.bar`/`.b` rules to restyle. Sizes are in `vh` so it scales to any landscape screen.

## Android app (`app/`)

- `Config.ORIGINS` is generated at build time from `PANEL_URLS` (space-separated, preferred first). Use USB first:
  `PANEL_URLS="http://127.0.0.1:8780 http://192.168.1.10:8780" app/build 2`.
- Every 10 s probes `/api/health` on each origin; switches to the first one that answers, prefers earlier ones.
- Saves the last page HTML to app storage; loads it with `loadDataWithBaseURL(origin)` if nothing answers.
- `screenOrientation="sensorLandscape"`: either landscape side, follows the phone when flipped.
- Flags: keep screen on, fullscreen, show when locked, dismiss keyguard. `minSdk 21`, `targetSdk 22` (no runtime
  permissions, cleartext allowed).
- `PROBE=1 app/build` drops the HOME category (marker `<!--HOME-->` in the manifest) for testing next to the current
  launcher.
- Build: Podman image pinned by digest (Temurin 17) + build-tools 35.0.1 + platform 35 r02 (sha1-checked). aapt2 →
  javac `--release 8` → d8 → zip with fixed timestamp → zipalign → apksigner. Same inputs ⇒ same unsigned APK hash.
- Signing key: `$KEY_DIR` (default `~/secrets/hellpanel-key`), generated on first build. Losing it means uninstalling
  the app to update it.
- Install: `adb install -r app/out/hellpanel.apk`, then press Home on the phone and choose HellPanel → "Always".

## Configuration

`~/.config/hellpanel/config.toml`, see `config.example.toml`. Secrets are never in it: `power_on_url_file` and
`doorbell.ha_credentials` are paths, read once at startup, never logged. Restart the service after editing.

## Build, install, run

```sh
./install                                   # cargo build --release, ~/.local/bin/hellpanel, unit, example config
journalctl --user -u hellpanel -f           # logs (stderr)
curl -s 127.0.0.1:8781/api/health
curl -sN 127.0.0.1:8780/api/events | head   # raw SSE
curl -X POST 127.0.0.1:8781/api/doorbell/test
curl -X PUT -H 'content-type: application/json' -d '{"place":"tv","panel":false}' 127.0.0.1:8781/api/place
```

Firewall: if the phone uses Wi-Fi, open `port` to the LAN only (e.g. `ufw allow from 192.168.1.0/24 to any port 8780 proto tcp`).

Native deps: `libpulse` (headers at build time), a D-Bus session bus. Rust ≥ 1.82 (edition 2021; `Option::is_none_or`).

## Measured costs (reference hardware) — keep these in mind when changing cadences

| Thing | Cost |
|-------|------|
| One WebView frame on the phone (any change, any size) | ~60 ms CPU. **Frames per second is what matters**, not what is drawn |
| Phone, Status view at 250 ms | ~25 % of one core |
| Phone, dark screen (`away`) | ~2 % |
| Phone, doorbell with two H.264 MSE streams | ~140 % |
| amdgpu sysfs read (`gpu_busy_percent`, `gpu_metrics`, hwmon temp/power) | ~1 ms CPU each (firmware query) |
| `/proc/stat` / `/proc/meminfo` / `/proc/net/dev` / `statistics/*_bytes` | ~20 / 2 / 90 / 45 µs |
| Agent, nobody watching | 0 % CPU |

Consequences already applied:
- Canvas graphs are redrawn once per history step (3 s), not per sample.
- The bar being filled is a `<div>` moved with `transform` and quantized to 2 % steps: no frame when nothing visible changed.
- `put(id, html)` only touches the DOM when the string differs.
- GPU: one `gpu_metrics` read per `gpu_ms` gives busy + temperatures + power (offsets for v1.1–1.3: edge temp @4,
  hotspot @6, gfx activity @16, socket power @22, little-endian u16).
- Files are kept open and re-read with `pread`.

## Pitfalls (each one cost real debugging time)

1. **Never `adb reverse --list`** (protocol `reverse:list-forward`). On Android 5.0.2 it crashes adbd and the USB
   device re-enumerates. The agent sets the reverse only when a device appears in `host:track-devices`; that is
   enough (the reverse is lost only when adbd or the adb server restart, and both show up as a new device).
2. **Never `adb kill-server`** nor a second adb server on another port: other tools share the server. If none is
   running, the agent starts one inside its own systemd scope (`--unit=adb-server`) so it survives agent restarts.
3. **Traffic through adb reverse arrives from 127.0.0.1.** So "localhost-only" endpoints cannot be protected by
   checking the peer address: they live on a separate port bound to 127.0.0.1 that is never reverse-forwarded.
4. **D-Bus monitor connections must never send** after `BecomeMonitor` or the bus disconnects them. zbus is fine as
   long as no `ObjectServer` is registered on that connection.
5. The Notify method call does not carry the notification id; the daemon's method return does. Match by
   (sender, serial) → reply_serial to learn ids, so `replaces_id` updates overwrite rows.
6. In the client, do not name globals `history`, `close`, `open`, `status`, `name`, `top`… (they shadow `window`
   properties in old WebViews). ES5 only: no `let`, arrows, template strings, `fetch` polyfills assumed absent.
7. WebView 95 MSE: test codecs with `MediaSource.isTypeSupported`; go2rtc must send H.264 (no transcoding needed).
8. `rsync --delete` to a build copy removes an untracked `Cargo.lock`: keep it committed.
9. Doorbell: test with `POST /api/doorbell/test`, not by triggering the real sensor (real automations may notify people).
10. **One activity instance only.** Starting it with `am start -n` and then pressing Home left two instances in two
    tasks (two WebViews, duplicate SSE streams, double phone CPU). Make it the launcher and use the Home key; the app
    destroys its WebView in `onDestroy`. Quick check: `GET /api/health` → `clients` should equal the number of screens.
11. **Dead viewers.** A phone that drops off Wi-Fi never closes its SSE stream; the kernel would keep it (and the
    measurers) alive ~15 min. The panel listener sets TCP keepalive (20 s + 3×5 s) and `TCP_USER_TIMEOUT` 30 s
    (`main.rs` `drop_dead_peers`): measured drop after 31 s with the peer's packets firewalled.
12. Launcher: `adb shell pm hide dev.hellpanel` (no root needed on the reference phone; verify on yours) makes Android fall back to the previous
    preferred HOME app; `pm unhide` brings it back. Useful as an instant rollback.

## Security model

- `port` has no authentication: anyone who can reach it sees the PC stats, notification texts and can press the
  configured buttons. Keep it on a trusted LAN or USB only (bind stays 0.0.0.0 for Wi-Fi fallback; firewall it).
- The phone can only run commands listed in `[[button]]` / `place.wake_cmd`; ids are looked up, nothing from the
  request reaches argv.
- Browser pages are not trusted callers (`web.rs` `guard`, both ports): `Host` must be an IP, a dotless name,
  `.local`/`.lan`/`.localhost`/`.home.arpa`/`.internal` or listed in `allowed_hosts` (DNS rebinding), and a non-GET
  request carrying `Origin` must come from that same host (CSRF: any site open on the PC could otherwise POST
  `/api/button/ID` or the doorbell test without a preflight). curl/scripts send no `Origin` and pass. Refusals → 403,
  logged.
- Port `port` limits (`limits.rs`, `limits::PANEL`): 256 connections, 16 per LAN address (loopback exempt: adb
  reverse and local browsers), a request must arrive whole within 10 s, a connection with no traffic for 120 s is
  closed (SSE writes at least every 15 s). Over the cap the socket is closed at once. `local_port` has none of this.
- The power-on URL is embedded in the served page (the "off" view needs it without the PC). Treat it as LAN-visible.
- The Home Assistant token stays in the agent; the phone never talks to HA. Cameras are fetched from go2rtc directly
  by the phone, so go2rtc must be reachable from it.

## Adapting (common requests)

- **New data source**: add `src/foo.rs` with `pub async fn task(app: Arc<App>)`, publish with `app.hub.set("foo", json)`,
  gate on `wait_for_clients` if it costs anything, spawn it in `main.rs`, add `on('foo', fn)` in `connect()` and render
  with `put()`.
- **Intel/NVIDIA GPU**: replace `metrics::Gpu` reading (`gpu_metrics`) with your source (`nvidia-smi` is too slow per
  sample — use NVML or `/sys/class/drm/card*/device/gpu_busy_percent` equivalents) and keep the `g`, `gpuT`, `gpuW` fields.
- **No doorbell / no HA**: leave `[doorbell]` out; the view never shows.
- **Another language**: add a key to `I18N` in `panel.html` and set `lang`.
- **Bigger/smaller phone**: nothing to do for landscape (vh units). Portrait needs new grid templates.
- **Different look**: CSS only; keep the frame-cost rules (no CSS animations, no per-sample canvas redraws).
- **X11/GNOME/KDE**: nothing compositor-specific in the agent; buttons are whatever commands you configure.
- **Place switching**: anything can `PUT /api/place`. At startup the agent can read a state file + INI (`[name]`
  sections, `panel = yes`, optional `key = N`) via `place.startup_state` / `place.startup_conf`.

## Testing without the phone

- Any browser on the PC: `http://127.0.0.1:8780/` (bridge calls become no-ops). Use a 640×360 window.
- Headless screenshot: `firefox --headless --screenshot out.png --window-size=640,360 http://127.0.0.1:8780/`
  (SSE data may arrive after the capture; wrap the page in an iframe that waits a few seconds if needed).
- Second instance for experiments: `HELLPANEL_CONFIG=/tmp/test.toml target/release/hellpanel` with other ports and
  `[adb] enabled = false`.
- Phone CPU: `adb shell top -m 5 -d 2` while the view is open.

## Conventions

- Comments explain *why* and record measured numbers; keep them updated when you measure again.
- No new runtime processes on the PC per sample (no shelling out in loops).
- One page, no frameworks, no build step for the client.
