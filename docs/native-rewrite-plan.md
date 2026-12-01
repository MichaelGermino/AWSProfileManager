# AWS Profile Manager 2.0 — native Rust rewrite plan (GPUI)

Status: draft, revised 2026-11-14 (switched from Tauri to GPUI). Owner: Michael.

The plan is a fully native Rust app with a GPUI interface (an earlier draft used Tauri).

## 1. Goals and non-goals

**Goals**

1. **Same features, same behaviour, same data.** A user who updates from 1.x keeps every profile,
   folder, setting, saved IdP credential, master password and (where technically possible) SSO
   session. Every 1.x feature exists in 2.0. This is the top priority.
2. **Minimal memory.** No Electron, no Node, no webview in normal use. Targets (Windows, summed
   working set of the whole process tree):
   - Hidden in tray: **≤ 25 MB**.
   - Window open, Profiles screen, idle: **≤ 80 MB**.
   - Terminal open with one shell: **≤ 100 MB** (shell processes excluded).
   - Baseline (1.6.1 installed build, 2026-11-14, after hours running): **461 MB working set /
     372 MB private** across 5 Electron processes (main 138, GPU 93, utility 58, renderers 99 + 73),
     plus ~34 MB for the terminal shell and winpty.
3. **Proven parity.** Behaviour is captured by tests against the Electron app first. The same
   scenarios then run against the Rust backend (automatically, shared data files) and as GPUI UI tests
   (one translated test per Electron UI test, tracked by ID). 2.0 ships only when every scenario
   passes on both.
4. **Seamless upgrade.** Windows users move from 1.x to 2.0 through the existing in-app updater.
5. **A refreshed UI** (unslop) that no longer reads as AI-generated, without changing features.

**Non-goals for 2.0**

- New features. Anything new waits for 2.1.
- Changing the data model, file formats or the security model.
- Linux support (GPUI supports it; not in scope).

## 2. Guiding principles

- **Tests before code.** A feature's parity tests exist and pass on Electron before its Rust port starts.
- **Backend first, UI-agnostic.** All behaviour lives in a library crate with no UI dependency. The
  GPUI app is a thin layer over it. This also isolates the project from GPUI API churn.
- **Never silently lose data.** Migration only adds files; it never rewrites or deletes a 1.x file.
  Reinstalling 1.x after 2.0 must still work.
- **Same contracts.** File paths, JSON shapes, keychain service/account names, the `v1:` ciphertext
  format and the `~/.aws/credentials` layout stay byte-compatible.
- **Security model unchanged.** Secrets stay in the backend. The UI layer receives only non-secret
  results, exactly as the renderer does today. Everything in `docs/ai-constraints.md` still applies.
- **Pin everything.** GPUI is not stable on crates.io; it is used as a git dependency pinned to one
  Zed commit and upgraded deliberately, never by accident.

## 3. Architecture of 2.0

### 3.1 Why GPUI, and what it costs

GPUI is the GPU-rendered Rust UI framework from the Zed editor (Apache-2.0). Discord is rebuilding its
desktop client on it (CTO confirmation, November 2026). Compared with a webview approach it removes
the browser engine entirely, which is where most of the remaining memory goes.

The cost: the React UI (≈13k lines) is rewritten in Rust, and features the browser gave for free
(terminal emulator, markdown, drag and drop, video, an embedded web page for SSO sign-in,
accessibility) need native replacements. Each one is listed in §3.4 with its plan.

### 3.2 Repository layout

Same repo, branch `native-2.0`. Electron code stays and keeps working until
cutover, because the parity tests run against it.

```
native/                    Cargo workspace
  crates/
    apm-core/              ALL behaviour: storage, keychain, crypto, SAML, STS, Identity Center,
                           scheduler, credentials file, AI client, CLI docs, backup, org config,
                           audit log, update checks. No UI dependency. Exposes a typed API plus
                           `dispatch(channel, json) -> json` mirroring the 1.x IPC contract (for tests).
                           The shell process is here too (`terminal.rs`, portable-pty).
    apm-ui/                GPUI views: shell, Profiles, Settings, Terminal, wizard, modals, tour,
                           splash, tray HUD, log viewer. Depends on apm-core.
    apm-app/               main(): wires everything, owns the event loop. OS integration
                           (`platform.rs`: single instance, autostart, shortcuts, window icons),
                           the tray (`tray.rs`), the embedded sign-in and console windows
                           (`webwin.rs`, wry) and the test control channel (`control.rs`).
  tools/                   apm-release (signed update feeds, notices), installer and screenshot scripts
  installer/windows/       NSIS installer
  tests/fixtures/          shared JSON vectors, scenarios and UI flows (also read by the Electron harness)
src/                       1.x Electron app (kept as the parity reference until cutover; it has the
                           test hooks and the refreshed UI on this branch)
tests/
  parity/                  Playwright suite against Electron (UI flows + backend scenarios)
  vectors/                 vitest run of the shared vectors against the TypeScript originals
  fakes/                   fake IdP / STS / OIDC / SSO portal / Open WebUI / GitHub (Node)
  perf/                    memory and startup measurement
```

As built there are three crates. The plan first had `apm-platform`, `apm-terminal` and
`apm-sso-webview` as crates of their own; that code lives in `apm-app` and `apm-core` as listed
above. Where §3.3 and §3.4 name those crates, read the files above.

### 3.3 Backend port map (`apm-core`, `apm-platform`)

| 1.x (TypeScript)                                   | 2.0 (Rust)                                                    | Notes |
|----------------------------------------------------|---------------------------------------------------------------|-------|
| `appPaths.ts`                                      | `apm_platform::paths`                                         | Identical paths: `%APPDATA%\AWSProfileManager`, `~/Library/Application Support/AWSProfileManager`. |
| `profileStorage.ts`, `folderStorage.ts`, `uiPrefsService.ts`, `settingsService.ts`, `rolesCache.ts` | `apm_core::store` (`serde_json`) | Preserve unknown fields (`#[serde(flatten)]`) so a 1.x reinstall loses nothing. Same migrations. Atomic writes. `ui-prefs.json` also takes the terminal panel sizes that lived in `localStorage`. |
| `credentialStorage.ts` (keytar + `v1:` AES-GCM)    | `keyring` + `aes-gcm` + `pbkdf2`                              | Same service `AWSProfileManager`, same accounts, same `v1:` envelope, PBKDF2-SHA256 100k. Cross-language vectors. No plaintext fallback. |
| `ssoTokenStore.ts` (Electron `safeStorage`)        | `apm_core::sso_store` with DPAPI / Keychain-held key          | Migration of existing sessions in §6.3. |
| `credentialsFile.ts` (`ini`)                       | own INI writer                                                | Byte-identical output to the `ini` package; golden files. |
| `awsAuthService.ts`                                | `reqwest` (cookie store) + `scraper` + `quick-xml`; STS via plain HTTPS POST | `AssumeRoleWithSAML` is unauthenticated, no SDK needed. Regex fallback kept. |
| `identityCenterService.ts`                         | `reqwest` + PKCE + `tokio` loopback server                    | Pinned port, `scopes` param, coalesced logins, scheduler never interactive. |
| `enterpriseTls.ts`                                 | `reqwest` + `rustls-platform-verifier`                        | OS trust store directly. 120 s connect timeout and `AWSProfileManager/<version>` User-Agent on the one shared client. |
| `refreshScheduler.ts`, `refreshFailureCounters.ts` | `apm_core::scheduler` (`tokio`)                               | 60 s tick, 15 min window, 2-strike pause. |
| `ptyService.ts` (node-pty)                         | `apm_terminal` (`portable-pty`, ConPTY)                       | Shell spawns on first visit to the Terminal screen. |
| `aiService.ts`                                     | `reqwest` streaming + SSE parser, `CancellationToken`         | `tool_choice: 'none'`, history trim, empty-reply error, JSON fallback. |
| `awsCliDocsService.ts`, `browserFetchService.ts`   | `reqwest` + `scraper`                                         | Same cache dir and 24 h TTL. |
| `consoleSignIn.ts`, `externalBrowser.ts`           | `apm_core::console` + `apm_platform::browsers`                | Same browser keys; never `cmd /c start`. |
| `autoUpdater.ts` (electron-updater)                | `apm_core::updater` (own)                                     | §7. GitHub releases, ed25519 signature (`minisign-verify`), pre-release toggle. |
| `changelogService.ts`, `tourService.ts`, `devFlags.ts` | ports                                                     | Same settings keys; `FORCE_WHATS_NEW` kept. |
| `configBackup.ts`, `orgConfigFile.ts`              | ports                                                         | Backup v2 byte-compatible; v1 restore supported. |
| `authAuditLog.ts`, `networkStatus.ts`, `networkErrorClassifier.ts` | ports                                         | Classifier gets a fixture-driven mapping from `reqwest` errors. |
| `appIcon.ts`, `shortcutIcon.ts`                    | `apm_platform::icons` (`windows` crate: `IShellLinkW`, `WM_SETICON`) | Runtime window + tray icon change; shortcut repointing rules kept. Built (2026-11-15): `apm-app/src/platform.rs` (WM_SETICON, IShellLinkW; release builds only for shortcuts). |
| `tray.ts`, `trayHud.ts`                            | `tray-icon` + `muda` crates; HUD is a small GPUI popup window | Badge drawn with `image`; monochrome tinting per platform. Built (2026-11-15): `apm-app/src/tray.rs` (status, badge, menu model, HUD placement; unit tested), `apm-ui/src/hud.rs` (destroyed when hidden). |
| `main.ts` lifecycle                                | `apm_app` + `single-instance` (named mutex / socket), `auto-launch` | Splash (GPUI window, 700 ms floor as 1.x), hide-to-tray destroys windows. Built (2026-11-15): named mutex + message-only window keyed on the app-data dir; login item writes 1.x's Run value `electron.app.AWS Profile Manager`, so an update replaces it; `startMinimizedToTray` opens no window (1.x showed it anyway). |
| Native dialogs (`dialog.showOpenDialog` etc.)      | `rfd`                                                         | |
| `src/shared/*.ts` (profileGrouping, ssoOrg, masterPassword, orgConfig, terminalProfile) | `apm_core` modules | Renderer-side logic is ported too; vectors shared with the TS versions. |

### 3.4 UI port map (`apm-ui`, GPUI)

| 1.x (React)                                        | 2.0 (GPUI) | Plan / risk |
|----------------------------------------------------|------------|-------------|
| App shell, sidebar, custom title bar, routing      | GPUI root view with client-side title bar (Windows draws min/max/close; macOS traffic lights) | Zed does exactly this; low risk. |
| Profiles page, folders, search, context menus, `FloatingMenu` | GPUI views, `uniform_list`, popover/menu elements | Medium. |
| Drag & drop reorder (dnd-kit)                      | GPUI `on_drag` / `on_drop` with custom drop indicators | Medium; same rules (drag while filtered, folder drop targets). |
| Settings (all tabs), developer options (7 taps)    | GPUI forms | Large but straightforward. Text input via gpui-component or own `TextInput`. |
| Setup wizard (9 steps)                             | GPUI views | Medium. |
| Modals (credentials, role picker, master password, changelog) | GPUI overlay views | Low. |
| Embedded terminal (xterm.js)                       | `apm_terminal` (alacritty_terminal grid) rendered by a GPUI element | **High.** Zed's terminal view is GPL and cannot be copied into this MIT app; write our own renderer on the Apache-2.0 `alacritty_terminal` crate. Must handle colours, cursor, selection, copy/paste, resize, scrollback, IME. |
| AI assistant panel + markdown (react-markdown, remark-gfm) | `pulldown-cmark` → GPUI styled text; code blocks with "Insert into terminal" | Medium. GFM tables and lists must render; `isRunnable` rule kept. |
| Command explorer / details panel                   | GPUI views | Low–medium. |
| Feature tour (SVG spotlight, `data-tour` anchors)  | GPUI overlay drawing a dimmer with a rounded hole around an element's bounds | Medium. Anchors become element IDs registered at paint time; same rules (navigate then wait for anchor, direction-aware skip, swallow clicks, return to start route). |
| Background video (`appmedia://`, `<video>`)        | Platform decoder → frames → GPUI image: Media Foundation (Windows), AVFoundation (macOS) | **High.** No video in GPUI. Must loop, honour fragmented MP4 duration, pause when hidden. Phase 0 spike decides the approach. |
| Embedded SSO sign-in (`BrowserWindow`, `persist:sso-<hash>`) | `apm_sso_webview`: separate native window hosting `wry` (WebView2 / WKWebView) with per-org data directory / `data_store_identifier` | Medium. Only alive during sign-in, so no idle memory cost. macOS < 14 uses the external browser. Built (Windows, 2026-11-15): `apm-app/src/webwin.rs`, a plain Win32 top-level window per web window on its own thread (not a GPUI window: the core asks from tokio threads and a sign-in starts hidden), hosting wry. The embedded console (`consoleBrowserMode` embedded) uses the same module: one `console-webview/` data folder with a WebView2 profile per AWS profile. WebView2 processes (~145 MB private) exit within 6 s of the window closing. |
| Auth log viewer window, tray HUD, splash           | Small GPUI windows | Low. |
| Toast notifications (`notify` event)               | GPUI toast view | Low. |
| Tooltips, icons, avatars, icon picker              | GPUI + an SVG icon set (lucide SVGs) | Low. |
| Accessibility (Chromium gives it for free)         | GPUI AccessKit integration | **High / uncertain.** AccessKit support in GPUI is new and incomplete. Phase 0 checks what works with Windows Narrator and macOS VoiceOver. |

`gpui-component` (longbridge, Apache-2.0) offers inputs, tables, lists, popovers and a markdown view.
Its compatibility with a given GPUI commit is disputed in the community, so Phase 0 decides whether to
use it (pinned) or build the handful of widgets we need ourselves.

## 4. Memory strategy

1. **No browser engine in normal use.** GPUI draws directly with DirectX 11 / Metal.
2. **Destroy windows when hidden to tray.** Only the tray, scheduler and backend remain.
3. **Lazy terminal.** PTY spawns on first visit to the Terminal screen.
4. **Webview only for SSO sign-in**, created for the sign-in and dropped right after.
5. **Video decoding only while visible**; frames are not cached beyond what playback needs.
6. **One shared `reqwest::Client`** and one `tokio` runtime.
7. **Release profile:** `opt-level = "s"`, `lto = true`, `codegen-units = 1`, `strip = true`,
   `panic = "unwind"` (not `abort`: tokio contains a panic to the task that hit it, so a bug in a
   background refresh cannot take the tray app down; decided in Phase 5, see §10.6).

Every item is verified by the perf suite (§5.7).

## 5. Test strategy

There is no test suite today. Electron is the reference: the suite is written and green against
Electron first. Because the new UI is native, UI tests cannot be shared directly; behaviour is shared
instead, in three ways.

### 5.1 Layers

| Layer | What it proves | Electron side | Rust side | How parity is enforced |
|-------|----------------|---------------|-----------|------------------------|
| A. Logic vectors | Pure functions give identical output | vitest on TS modules | `cargo test` in `apm-core` | Same JSON files in `native/tests/fixtures/vectors/` |
| B. Backend scenarios | Every IPC call: same results, same events, same files and keychain state | Playwright calls `window.electron.*` via `page.evaluate` | `cargo test` calls `apm_core::dispatch(channel, args)` | Same scenario files in `native/tests/fixtures/scenarios/` run by both runners — no translation needed |
| C. UI flows | A user can do everything they can do today | Playwright `getByRole` (role + accessible name) | Windows UI Automation against the built app (same role + name contract; proven in spike (e)); GPUI `TestAppContext` only for widget-level unit tests | **Same flow files** in `native/tests/fixtures/flows/` run by both apps — no translation step. macOS GPUI: VoiceOver/AX API runner later, or Windows-only for UI flows |
| D. Data compatibility | 2.0 reads 1.x data; 1.x still reads it after 2.0 ran | Electron writes golden data dirs | Rust reads/writes them | Round-trip tests |
| E. Platform behaviour | Tray, autostart, single instance, shortcuts, updater, proxy | scripted / checklist | scripted / checklist | Checklist §5.6 |
| F. Visual | Screens match the approved design | — | GPUI screenshots of each view | Baselines from the approved design (§9) |
| G. Performance | Memory and startup budgets | baseline numbers | enforced budgets | `tests/perf/` |

Because flows locate everything by role and accessible name, they are also an accessibility
spec: every control a flow touches must be named for screen readers in both apps. Phase 1 adds
the missing names to the 1.x React UI (invisible change); the GPUI UI must expose the same names.

### 5.2 Scenario files (layer B)

A scenario is data, so one file drives both apps:

```json
{
  "id": "BE-FOLDERS-003",
  "title": "Deleting a folder ungroups its profiles and never deletes them",
  "given": { "dataDir": "fixtures/datadirs/two-folders" },
  "steps": [
    { "call": "folders:delete", "args": ["f1"], "expect": null },
    { "call": "profiles:getAll", "expect": { "match": "profiles-ungrouped.json" } }
  ],
  "then": { "files": { "folders.json": "folders-after-delete.json" } }
}
```

Runners: `tests/parity/scenarios.spec.ts` (Electron, via `window.electron`) and
`native/crates/apm-core/tests/scenarios.rs` (Rust, via `dispatch`). Events are asserted the same way
(`expectEvents: [["auth:refreshStarted", "p1"], ...]`). `src/shared/ipcContract.ts` lists all 87
request channels and 18 events; a coverage script fails if any channel has no scenario.

### 5.3 Test hooks

Added to the Electron code on the branch (local testing only, never released) and mirrored in Rust
behind a `test-hooks` cargo feature that release builds do not enable:

As built:

- Both apps: `APM_TEST_MODE=1` (turns the hooks on), `APM_APPDATA_DIR`, `APM_AWS_CREDENTIALS_FILE`,
  `APM_KEYCHAIN_SERVICE` (per-run service name, cleaned up), `APM_HOST_MAP` (STS, OIDC, SSO portal,
  GitHub, CLI docs, console federation → fakes), `APM_TEST_CA_FILE` (the fakes' certificate
  authority).
- Electron only: `APM_USERDATA_DIR`, `APM_SPLASH_MIN_MS=0`, `APM_SCHEDULER_TICK_MS` (the Rust
  scenario runner passes the tick to `start_scheduler` instead).
- Rust app only: `APM_TEST_CONTROL_PORT` (the control channel: keys, typed text, queued file-dialog
  answers, recorded events and external opens), `APM_TEST_RECORD`, `APM_WINDOW_DISPLAY`.
- `APM_DISABLE_UPDATER` is read by release builds of the Rust app; it is not a test hook.

The clock is not an environment variable: the scenario runner advances `apm_core::env::Clock`
(`advanceClock` steps).

### 5.4 Fakes (`tests/fakes/`, one Node process, HTTPS with a test CA)

IdP (form login, cookies, redirects, SAMLResponse with one / many / no roles, bad password); STS
(`AssumeRoleWithSAML` success/errors/slow); OIDC + SSO portal (RegisterClient, authorize + PKCE,
CreateToken, ListAccounts, ListAccountRoles, GetRoleCredentials, expiry); Open WebUI (models,
streaming SSE, JSON fallback, `tool_calls` with null content, 403 for `User-Agent: node`); GitHub
(release notes, update feeds); AWS CLI docs pages. A proxy-mode run installs the test CA into the OS
store to prove enterprise-TLS behaviour.

### 5.5 Feature inventory

Every row gets at least one B scenario and/or C flow. This list is the parity checklist.

**Profiles** — create SAML / Identity Center, edit (top Save/Cancel, cancel-on-leave), delete, create
many, reorder by drag, search, drag while filtered; folders: create, rename, colour, icon, delete
(profiles survive), collapse persisted, move via right-click, drag into folder, dangling `folderId`
renders ungrouped, `applyLayout` single write; icon picker, avatar; dashboard expiry and role text.

**Auth** — SAML refresh with stored creds, missing creds → credentials modal, wrong password, role
picker, cached role, STS error, network down; credentials file written under `credentialProfileName`
with other profiles preserved; refresh all, auto-refresh profiles, event order; scheduler interval,
15-minute window, 2 failures → paused + event, pause/resume persisted; Identity Center sign-in
(embedded and external), session reuse per org, silent refresh, refresh-token expiry →
`ssoLoginRequired` (not a failure), sign out, list accounts, detect region, coalesced logins; console
sign-in per browser key, multi-session enable.

**Credentials and security** — default credentials set/forget/display; master password create,
unlock, wrong password, status, forget all + reset, keychain values are `v1:` when enabled; no secret
ever reaches the UI layer (assert on every API result); no secret in any log.

**Terminal and AI** — PowerShell / system shell / Git Bash (Windows path gating), resize, input,
output, colours, selection, copy/paste, scrollback; insert command from AI reply and command explorer
(writes, never runs); CLI command explorer and cache TTL; AI config status, models, streaming, stop
keeps partial text, follow-ups send the whole thread, empty reply shows `finish_reason`.

**Settings and app** — every settings field round-trips (generated from the `Settings` type);
appearance: app icon change applies live to window, tray and shortcuts; background video choose,
clear, seamless loop, fragmented MP4 full duration, pause when hidden; monochrome tray; launch at
startup; browser list; bash path picker; open credentials file; backup v2, restore v1/v2; org config
export/import; auth audit log entries, clear, viewer window; what's new: changelog once per version,
tour offered from the modal, skip banks the tour, newest unseen tour wins, missing anchors under dev
flag, return to start route, developer options; setup wizard all steps and both auth types; updates
check / download / install / pre-release toggle; window minimize / maximize / close-to-tray, single
instance focuses existing window, splash then main, sidebar collapsed persisted; tray menu, HUD,
badge colours (amber / red / gray rules); keyboard navigation and focus order.

### 5.6 Manual checklist

Real corporate network behind a TLS-inspecting proxy; real IdP and Identity Center org; Windows
Start-menu and taskbar shortcut icons after an update; light/dark taskbar tray tinting; macOS menu-bar
template icon, Dock re-open, login-shell `PATH`, Intel and Apple Silicon; screen readers (Narrator,
VoiceOver) and keyboard-only use; high-DPI and multi-monitor.

### 5.7 Performance suite

`tests/perf/measure-memory.ps1` (done) sums working set and private bytes over a process tree. Phase 1
adds scenario drivers: tray only, Profiles idle, Terminal open, 30 minutes of scheduler activity
(leak check), plus startup time to interactive. Budgets in §1 are enforced on the Rust app.

## 6. Data and upgrade compatibility

### 6.1 Byte-compatible files

`profiles.json`, `settings.json`, `folders.json`, `ui-prefs.json`, roles cache, auth audit log,
`aws-cli-docs-cache/`, `background/`, backups (v1/v2), org config files, `~/.aws/credentials`. Golden
fixtures and round trips: 1.x writes → 2.0 reads → 2.0 writes → 1.x reads.

### 6.2 Keychain

Same service and account names, same `v1:` envelope; TS↔Rust vectors both directions including the
wrong-password case. macOS may ask once to allow the new binary to read items created by the Electron
app; covered in release notes.

### 6.3 SSO sessions

1.x encrypts `sso-sessions.json` values with Electron `safeStorage` (Windows: AES-256-GCM `v10` with a
DPAPI-protected key in Electron's `Local State` under `%APPDATA%ws-profile-manager` — Electron's
userData is named after the package name; verified by spike (g); macOS:
AES-128-CBC with a key from the "AWS Profile Manager Safe Storage" Keychain item).

2.0 keeps the same file and shape (`{ "sso:<hash>": value }`, the shared scenarios check it) and
reads both formats per value:
- 2.0 writes `apm2:` + base64 of a DPAPI blob (Windows) or AES-256-GCM under a random key held in the
  keychain account `__sso_session_store_key__` (macOS); the `v1:` master-password layer stays inside.
- 1.x values are decoded read-only and replaced only when that org's session is next written
  (lazy migration; reading never rewrites the file).
- Rolling back: 1.x reads an `apm2:` value as absent, so it costs one sign-in per org, never a crash.
- An unreadable value counts as absent; there is no plaintext fallback.
- The macOS Keychain account names for the 1.x key are from Electron's source and still need a check
  against a real 1.x install on the Mac.

### 6.4 Not migrated

Embedded-browser cookies from 1.x (one SSO re-sign-in per org); terminal panel sizes from
`localStorage` (reset to default).

### 6.5 Installer, identity, autostart, shortcuts

NSIS installer, hand-written (`native/installer/windows/installer.nsi`; cargo-packager could not take
over electron-builder's registry identity), same product name and identifier. A pre-install step
silently runs the 1.x uninstaller without touching app data; the login item and shortcuts are kept,
because 2.0 uses the same names, paths and AppUserModelID (details in §10.6). macOS: `.app` in a dmg, plus a `.tar.gz` for the
updater.

## 7. Update path

### 7.1 From 1.x (Windows, automatic)

electron-updater downloads whatever `latest.yml` names, checks the sha512 and runs it with `/S`. The
2.0.0 GitHub release carries the native NSIS installer plus a generated `latest.yml` (version, file,
sha512, size), so 1.6.x clients take it as a normal update. Ship it to the pre-release channel first,
then stable. Keep publishing a `latest.yml` for the newest 2.x for a few months for stragglers. No
extra 1.x release is needed.

### 7.2 2.0 onwards (own updater in `apm-core`)

Hourly check of the GitHub releases (stable, plus pre-releases when allowed); each 2.x release carries
`apm-update.json` (per platform: installer URL, sha256, minisign signature); download; verify the
minisign (ed25519) signature (key pair generated once, public key compiled in) and the sha256; Windows runs the NSIS
installer silently and exits; macOS replaces the `.app` bundle and relaunches. Same UI states as today
(available, downloading %, downloaded, installing, error, no update).

### 7.3 macOS

1.x mac builds are unsigned, so mac users already update by hand; they download the 2.0 dmg. The own
updater verifies its own signature, so auto-update works for unsigned builds from 2.0 on (to verify
on Michael's Mac in Phase 0).

### 7.4 Rollback

Migration is additive, so reinstalling the latest 1.x keeps working. Stated in the release notes.

## 8. Build, CI and release

- Workflow: `prepare` (draft release) → `build-windows` ‖ `build-mac` (x64 + arm64) → `feeds` (generate
  `latest.json` and the bridge `latest.yml`, sign) → `publish`.
- Secrets: `APM_UPDATER_KEY` + `APM_UPDATER_KEY_PASSWORD` (the minisign updater key, §10.6); existing
  optional mac signing secrets.
- As built (§10.6): `.github/workflows/native-release.yml` (v2.* tags; the release stays a draft) and
  `.github/workflows/native-ci.yml`; `release.yml` (1.x) ignores v2.* tags.
- CI: `cargo test`, `cargo clippy -D warnings`, `cargo fmt --check` on Windows and macOS; vitest for TS
  vectors; Playwright parity suite on Electron (Windows); GPUI UI tests (both OSes); perf budgets.
- `cargo deny` for licences (the app is MIT: no GPL crates, in particular nothing from Zed's GPL
  crates) and advisories.
- Icons: `npm run icons` replaced by a Rust or Playwright script; outputs stay committed.
- At cutover: delete `src/`, `package.json` Electron deps, rebuild scripts, CJS marker script,
  `overrides` block.

## 9. UI refresh (unslop)

Because the UI is rebuilt anyway, the design is settled **before** the GPUI build, so it is built
once in its final form instead of replicated and then redesigned.

1. Run the unslop process on the current React UI in Electron, on the branch: audit every screen
   (Profiles, Settings, Terminal and AI panel, wizard, modals, tour card, splash, tray HUD, log
   viewer, title bar) against the slop signs.
2. Write the direction (product, character, world, moments, signature) and get Michael's approval.
   Expected shape: calm and exact, quiet chrome, colour reserved for status (expiry, refresh state).
3. Apply the nine passes (spacing, color, icons, copy, type, layout, details, visuals, motion) to the
   React UI. The Electron parity suite must stay green: tests locate by role, test ID and `data-tour`,
   never by class or copy that the redesign may change.
4. Extract the result as design tokens (colours, spacing scale, radii, type sizes, motion durations)
   into `native/crates/apm-ui/src/theme.rs`. The refreshed Electron screens become the visual reference
   for GPUI (layer F baselines).
5. Write the 2.0 release notes and a new tour id for 2.0.

## 10. Phases

| Phase | Work | Exit criteria |
|-------|------|---------------|
| **0. Baseline and spikes** (≈2 weeks) | Done: IPC contract (`src/shared/ipcContract.ts` + `scripts/check-ipc-contract.mjs`), memory script and 1.6.1 baseline. Spikes: (a) pinned GPUI window with custom title bar, tray via `tray-icon`, destroy-on-hide, memory measured; (b) terminal: `portable-pty` + `alacritty_terminal` grid rendered in GPUI (colours, input, resize); (c) background video frames into GPUI on Windows (Media Foundation); (d) `wry` sign-in window with a per-org data directory; (e) AccessKit / Narrator check; (f) gpui-component builds against the pinned GPUI; (g) decode a 1.x `safeStorage` value in Rust; (h) on the Mac: GPUI build, video via AVFoundation, unsigned self-update. | Every spike works or has an agreed fallback. Memory of spike (a) confirms the budgets are reachable. |
| **1. Parity suite on Electron** (≈4 weeks) | Test hooks, fakes, scenario runner, UI flows with IDs, vectors, golden data dirs, perf drivers. | Full §5.5 inventory green on Electron. |
| **2. Unslop on Electron** (≈2–3 weeks) | §9. | Direction approved; suite still green; tokens extracted. |
| **3. `apm-core` + `apm-platform`** (≈6–8 weeks) | Port in order: paths + stores → keychain + master password → credentials file → SAML + STS → scheduler → Identity Center → console → AI → CLI docs → backup / org config / audit → updater → migration. | All vectors and scenarios green in Rust on Windows and macOS. |
| **4. `apm-ui`** (≈10–14 weeks) | Shell + title bar + tray + windows → Profiles + folders + drag/drop → modals → Settings → wizard → terminal → AI panel + markdown → command explorer → tour → background video → SSO webview → log viewer, HUD, splash. | Every UI flow ID has a passing GPUI test; visual baselines match; memory budgets met. |
| **5. Migration and packaging** (≈2 weeks) | Installer, 1.x uninstall step, SSO migration, feeds, upgrade tests on clean VMs from 1.5 / 1.6 with real data. | Upgrade keeps all data; 1.x reinstall still works. |
| **6. Beta → release** | 2.0.0-beta on the pre-release channel, then stable. | No data-loss or auth regressions during beta. |

Rough total: 7–9 months part-time with Claude Code doing most of the implementation. The UI phase is
the largest and least predictable part.

### 10.1 Phase 0 results (Windows, 2026-11-14)

Memory is reported three ways by `tests/perf/measure-memory.ps1`: **Task Manager** (private working
set, the default "Memory" column), working set (includes shared system DLLs) and private bytes
(committed). The spike code was removed once the crates replaced it; it is in git history up to `bc8246d` (`spikes/`).

| Spike | Result |
|-------|--------|
| (a) GPUI shell + tray (`gpui-pre` 0.3.12, `gpui-component` 0.9.1, `tray-icon`) | Works. Window open: **16 MB** Task Manager (57 MB working set), 1 process. Closing the window needs `QuitMode::Explicit` (default quits on Windows). After close + `K32EmptyWorkingSet`: **under 2 MB** Task Manager. Private bytes stay ~84 MB (committed, paged out). Exe 8.6 MB. |
| (b) Terminal (`portable-pty` + `alacritty_terminal` 0.26) | Works. PowerShell with PSReadLine colours, 256/true colour, cursor, input, resize, DSR replies. Automated round-trip test passes. Still to build: selection, copy/paste, scrollback UI, IME. |
| (c) Background video (Media Foundation → BGRA → `RenderImage`) | Works and loops with **every frame**, including a fragmented MP4 whose header declares a wrong duration (8.4 s for 10 s) — the 1.x bug cannot occur because playback loops on end of stream. GPUI text renders over it. **Too expensive as built**: ~140 MB and ~70% of one core for 720p30 (CPU colour conversion + a new texture per frame). Next: decode at window size, reuse one buffer, hardware decode; possibly a small GPUI patch for an external D3D11 texture (macOS GPUI already has `surface()`). **Built in Phase 4 (2026-11-15, `apm-ui/src/video`), no GPUI patch:** see below. |
| (d) Embedded SSO (`wry` 0.57 in a GPUI window) | Works, with a per-org data directory. Adds ~74 MB (WebView2 processes) only while the sign-in window is open; they exit within 4 s of closing. |
| (e) Accessibility (AccessKit in `gpui-pre`) | Works. Windows UI Automation (what Narrator uses) sees roles, names and patterns (button/Invoke, switch/Toggle, spinner/RangeValue, list/items). A Toggle performed through UI Automation changed state. This also gives a way to drive the real GPUI app in end-to-end tests (`spikes/gpui-shell/uia-probe.ps1` in git history). |
| (f) `gpui-component` against the pinned GPUI | Builds and runs (`Root`, `TitleBar`); it pins `gpui-pre =0.3.12`, so the pair is one coherent version. |
| (g) 1.x `safeStorage` decode in Rust | Works: DPAPI key from `%APPDATA%\aws-profile-manager\Local State`, AES-256-GCM `v10`. The decrypted value carries the `v1:` master-password layer as expected. |
| (h) macOS (GPUI build, AVFoundation video, unsigned self-update) | Pending — on Michael's Mac. |

**Background video as built (Phase 4, 2026-11-15).** Media Foundation source reader on its own
thread, low-latency mode, video stream only, loops by seeking to 0 at end of stream. Up to 720p:
software decode, the decoder's NV12 box-scaled and converted on the CPU straight to the size it is
drawn at (behind the app it is blurred, so it is decoded at 1/(blur/2) of the window and blurred
there with two box passes: 236×132 for a 1280×800 window at the default 12 px; ~1.6 ms a frame).
Above 720p: played from a 720p copy (below; until 2026-11-30 DXVA hardware decode, which is
what blew up on integrated GPUs). At most 30 frames a second; paused while the window is hidden or
minimized (GPUI's window-visibility callback), stopped when the scope does not show it, decoder
released with the window. Each frame is a new `RenderImage` (GPUI cannot update a texture in
place); frames are capped at 1024 px a side so they share GPUI's 1024² atlas texture instead of
creating one per frame. Measured (NVIDIA, 30 fps H.264, working set; window open without video
72 MB):

| Case | Working set | Task Manager | CPU (one core = 100%) |
|------|------------:|-------------:|----:|
| No video | 72 MB | 23 MB | ~1% |
| App scope, 720p, software (default) | 98–101 MB | 43–45 MB | 21–38% (varies with content and machine load; our thread ~7%, UI ~5%, the rest the decoder's workers) |
| App scope, 720p, forced hardware | 115–121 MB | 58–64 MB | 10–15% |
| App scope, 1080p: software / hardware (default) | 119 / 123 MB | 62 / 63 MB | 25% / 10% |
| Sign-in screen, 720p sharp (1024×576 frames) | 109 MB | 54 MB | 34–41% |
| Scope "auth" after unlocking (no decoder) | 72 MB | 23 MB | ~1% |
| Minimized | unchanged | unchanged | 1–2% |
| Window closed | 3–4 MB | 2–3 MB | 0.2–0.6% |

So the 720p default stays within the window-open budget + 30 MB (80 + 30); 1080p and above used
the GPU and exceeded it by ~13 MB (they now play a 720p copy, below). Commit (private bytes) returns to the no-video level after closing,
except after the sharp sign-in background: ~20 MB stays committed but not resident (most likely
the GPU driver keeping upload buffers for the larger frames; Task Manager shows 2–3 MB).

Glass: GPUI cannot blur what is behind an element, so the video itself is blurred (above) and
covered by a tint whose opacity follows the frame's mean luminance, aiming at 4.5:1 for body text
against the average frame (dark mode darkens bright footage more; floors 45% dark / 55% light).
Title bar, rail, cards and wells become translucent; dialogs, menus, toasts and the tour stay
solid, as in 1.x. The sign-in card over the sharp video is a tint without blur.

What did not help: NV12 readback from DXVA (more memory and CPU than letting the GPU scale), the
video processor in software (+8 MB), limiting decoder threads (no change). Low-latency mode was the
big win (−20 MB hardware, −70 MB software).

**Large videos: a 720p copy (2026-11-30).** On a work laptop with an integrated GPU, opening the
window from the tray with a 4K background took the process to 1.0–1.7 GB before it settled. DXVA
surfaces on an integrated GPU are system RAM charged to the process, and the decoder was opened
three times at start-up (size probe, first frame, playback). The table above was measured on an
NVIDIA card, where they live in VRAM and none of this shows.

- Hardware decode is now opt-in only (`APM_VIDEO_HW=1`); every video decodes in software.
- A video over 1280×736 is played from a copy: ≤ 720p (same pixel count, same aspect, never
  upscaled), ≤ 30 fps, H.264 at 2.5 Mbit/s, no audio, made once with Media Foundation's sink writer in
  `<app data>/background-cache/{stem}-{size}-{mtime}.mp4`. The name follows the file, so replacing
  the video makes a new copy; choosing another video or removing it deletes the folder. The setting
  still names the original, so `settings.json` and 1.x are unchanged. `APM_VIDEO_PROXY=0` plays
  the original instead.
- While the copy is made, the original's first frame is shown as a still (the app looks right at
  once), and Settings says "Getting the video ready to play smoothly". The original is not played
  meanwhile; that would be the very decode the copy avoids. Written to `.part` and renamed when
  complete, so a quit or crash mid-copy leaves nothing that looks finished. If the copy fails the
  original plays (software decode) and the reason goes to stderr.
- The decoder is opened once per start (the open reader is handed on to playback).
- The copy scales the decoder's NV12 on the CPU (the playback box filter, exact 2:1 and 3:1 fast
  paths) rather than with the video processor, and the sink writer runs in low-latency mode,
  which stops the encoder queueing 4K frames (−250 MB).
- The pixel loops (NV12 convert, blur, luminance, the copy's scaler) live in their own crate,
  `apm-pixels`, built at `opt-level = 3` while the rest of release stays at `"s"`: they need loop
  vectorisation. 4K → 720p scaling is 5.7 ms a frame at `"s"`, 1.0 ms at 3 without LTO, and 3.1 ms
  in the LTO release build (LTO vectorises at link time, at the crate-wide `"s"`). The crate costs
  2.5 KB of exe; all of `apm-ui` at 3 cost 2.6 MB.

Measured with a 3840×2160, 30 fps, 92 s H.264 file, release build unless noted (private bytes;
NVIDIA desktop, so the hardware row understates an integrated GPU):

| Case | Private bytes | Time |
|------|--------------:|-----:|
| Before: 4K, DXVA hardware | ~300 MB (398 MB peak) | — |
| Before: 4K, software | ~183 MB | — |
| Making the copy, video processor scaling, encoder not low-latency (fastrel) | ~563 MB | — |
| Making the copy, video processor scaling, low-latency (fastrel) | ~313 MB | 19 s |
| Making the copy, as built | ~276 MB (~350 MB in the first 2 s) | 28 s (19 decoding, 8.5 scaling), 27 MB file |
| Playing the copy | ~117 MB | decode 1.1 ms + convert/blur 0.86 ms a frame |

Other findings: GPUI's first **debug** build stalled (> 30 min) while release builds take ~3–4 min, so
use release (or `opt-level = 1` dev) builds; one transient rustc crash (access violation) was cured by
a rebuild. `PrintWindow(PW_RENDERFULLCONTENT)` captures GPUI windows for visual tests.

**Comparison:** 1.6.1 Electron measured at the same time (window open, terminal open, after days
running): 91 MB Task Manager / 497 MB working set / 389 MB private over 9 processes.

**Fresh-start Electron baseline** (`tests/perf/electron-memory.spec.ts`, 2026-11-14, 15 s settle,
median of 5 samples; includes the background PowerShell that 1.x starts at launch):

| State | Task Manager | Working set | Private | Processes |
|-------|-------------:|------------:|--------:|----------:|
| Profiles idle | 206 MB | 618 MB | 384 MB | 9 |
| Terminal open | 189 MB | 604 MB | 367 MB | 9 |
| Hidden to tray | 185 MB | 600 MB | 394 MB | 9 |

GPUI spike for comparison: 16 MB with the window open, under 2 MB in the tray, 1 process.

### 10.2 Phase 1 status (2026-11-14): complete

- Backend scenarios: all 87 request channels and 18 events covered; 112+ scenarios against fake
  IdP, STS, Identity Center (PKCE), Open WebUI, GitHub, AWS federation and CLI docs.
- Logic vectors: 111 (crypto, SAML roles, credentials INI editing, org config, grouping, ...).
- UI flows: 43 shared flows by role + accessible name (profiles, folders, SAML and Identity Center
  profile creation, credentials and role dialogs, master password and unlock, release notes and
  tour, wizard, AI assistant, terminal tools, settings, backup/restore, appearance).
- Bugs found and fixed in 1.x on this branch (each pinned by tests): API key sent to the renderer,
  credentials file re-serialised (comments/line endings lost, dotted names broken), SAML role
  parsing quirk, credential prompt every minute, emoji-length master passwords, stale kept-alive
  socket failures (console fallback, idle SSO calls), master-password confirm unusable from the
  keyboard, drag-and-drop reordering impossible from the keyboard. Every React control now has an
  accessible name.
- Layer D (1.x data -> 2.0 -> 1.x round trips) runs in Phase 3 once the Rust store exists; the
  byte-format rules it checks are already pinned by scenarios and vectors.

### 10.3 Phase 2 status (2026-11-14): in progress

Direction (approved): calm, exact, a little technical. Graphite neutrals; primary buttons are
off-white on dark and near-black on light; teal only for selection and focus; green / amber / red
only for credential state. Type is IBM Plex Sans with Plex Mono for figures and meta. Signature: a
status dot plus a mono countdown (`47m left`, `2d 3h left`, amber under 15 minutes), defined once in
`src/renderer/components/CredentialStatus.tsx`.

- **Light and dark themes** (added at Michael's request). Settings → Appearance → Theme: System
  (default, follows the OS live), Light, Dark. Colours are CSS variables in
  `src/renderer/theme.css`; `nativeTheme.themeSource` follows the setting so the splash, tray HUD and
  auth log viewer (`prefers-color-scheme`) and the window background match. The terminal has a palette
  per theme and switches live. Pinned by BE-SETTINGS-010 and UI-APPEARANCE-003; flows gained the
  `pressed` / `unpressed` states (UIA TogglePattern). GPUI scope: `theme.rs` carries both palettes and
  follows the OS appearance when set to System.
- Component vocabulary in `src/renderer/index.css` (`.btn-*`, `.input`, `.label`, `.card`,
  `.nav-item`, `.segmented`, `.status-dot`, `.countdown`); the GPUI port mirrors the same set.
- Profiles: one-line rows (56px) without nested cards, folders as plain sections, a subtitle with
  real counts, one primary action. Countdown fixes: never-refreshed profiles read "Not signed in"
  instead of "— left", long sessions show days, expiry drops the seconds and names the zone (PT).
- Wizard: SAML users who skip the master password are no longer sent to a credentials step that
  cannot save; the skip label says what happens.

**2.0 layout and look (decided 2026-11-14, from the mockups at
https://claude.ai/artifact/5BG8wFHPVNfGpZj55XnUe8).** The first pass above polished 1.x; the GPUI
build targets this instead.

- Look: "direction B, refined 1.x". Neutral surfaces, the 1.x blurple (#5865f2 dark, #4752c4 light)
  only on the main button and the selection, Geist and Geist Mono, 10px controls / 12px cards.
  Chosen over a graphite / Plex / teal look because that one was too close to Parallax.
- Profiles: every profile visible; each row keeps one-click actions: an icon-only console button
  (sign-in icon instead when the profile is expired or never signed in) and Refresh, both with
  tooltips; move / edit / delete in a per-row menu and the context menu. Clicking the row body opens
  an optional side panel: session timeline, copyable `AWS_PROFILE` / `--profile` snippets, sign-in
  details, recent activity.
- Two appearance settings besides Theme: **Style** (Modern, or Classic = 1.x colours) and
  **Profile list** (Compact rows, or Cards = the 1.x card list with all buttons). Classic + Cards is
  the "1.x mode". Only the Profiles list has two layouts; everything else is shared, so the extra
  cost is small and RAM is unaffected (one layout renders at a time).
- Also in the mockups, to confirm per feature before building: Ctrl+K command palette, tray menu
  with every profile's status and one-click actions, Settings as one page with section nav, Terminal
  full width with tabs per profile and the assistant / command explorer as toggled panels.

### 10.4 Phase 3 status (2026-11-14): backend ported, Windows green

Rust workspace in `native/` (`apm-core`). Run `cargo test -p apm-core` from `native/`.

- Vectors (layer A): all 90 cases green. Scenarios (layer B): all 119 green on Windows, none pending.
- Every IPC channel in the contract is handled by `Core::dispatch`: stores, dashboard, keychain and
  master password, SAML + STS refresh, Identity Center (OIDC/PKCE, loopback, portal, session store),
  scheduler, terminal process (ConPTY), AI, CLI docs, backup / org config, release notes and tour,
  console sign-in, browsers, app icons, background video, update check, auth audit log.
- Shared fixtures changed during the port: BE-CLIDOCS-001 now starts counting requests after the
  first list call (1.x's background Terminal mount fetched it earlier; 2.0 has none). Verified on both.
- Left for the rest of Phase 3:
  - Mac: moved to the end of the project (Michael, 2026-11-14). All Mac checks (Phase 0 spike h,
    the Phase 3 suite on macOS: Keychain layout, safeStorage decode, browsers, login shell, and the
    GPUI app) run in one pass after Windows is complete.
  - Release signing key for updates: **done in Phase 5** (§10.6). Was: generate the minisign key pair, keep the secret key out of
    the repo (release machine / CI secret), compile the public key in (`update_public_key`). Until
    then 2.0 checks for updates but installs nothing. Each 2.x release attaches `apm-update.json`
    (per platform: installer URL, sha256, minisign signature).
- 2.0 keeps everything it owns under the app-data directory: `cache/aws-cli-docs`, `background/`
  (video copy; the stored path is absolute, so 1.x and 2.0 both find either copy) and
  `sso-webview/` (per-org sign-in browser data). Electron's userData (`%APPDATA%ws-profile-manager`,
  named after the package name, not productName) is only read, for the 1.x SSO key in `Local State`.
- Layer D (`tests/parity/roundtrip.spec.ts`): 1.x writes data (master password, saved sign-in,
  settings with an API key, folders, credentials file), the 2.0 core unlocks it with the 1.x
  verifier, sees exactly 1.x's view, changes it (layout, section rename, folder order, saved sign-in),
  and 1.x then sees exactly 2.0's view; files 1.x rewrites come out byte-identical to 2.0's. Needs
  `cargo build -p apm-core --example dispatch`. Identity Center sessions are covered by unit tests
  (Electron's safeStorage format) rather than this test.
- Updater (§7.2): check, download with progress, sha256 + minisign verification, hand-off to the
  host to run the installer; first check 5 s after start, then hourly. End-to-end test with a local
  stand-in for GitHub (`tests/updater.rs`), including a swapped installer that is refused.
- Fixed in both 1.x and 2.0 (decided 2026-11-14): an SSO token refresh that fails for a transient
  reason (network, throttling, 5xx) keeps the refresh token; only a rejection (`invalid_grant` and
  similar) ends the silent session (BE-SSO-012). Backups leave out the Open WebUI API key, and
  restoring one keeps the key saved on the machine (BE-BACKUP-007).
- Note: BE-SSO-003 needs port 54321 free during the run.

### 10.5 Phase 4 status (2026-11-15): UI done on Windows

- UI flows (layer C): **39 of 39** shared flows pass against the GPUI app on Windows, driven only
  through UI Automation patterns (no injected input): `cd native && cargo build -p apm-app --profile
  fastrel && cargo test -p apm-app --profile fastrel --test flows -- --nocapture`.
- Built: shell, title bar, tray menu and badge, destroy-on-hide windows, Profiles (list and cards,
  folders, drag and drop), modals, Settings, wizard and bulk import, tour, what's new, Terminal with
  the embedded terminal and the AI panel, command explorer, background video, embedded sign-in and
  console windows (wry, alive only while open), auth log viewer, HUD, splash, single instance.
- Memory measured so far (Windows, summed over the process tree):

  | State | Measured | Budget (§1) |
  |-------|----------|-------------|
  | Window open, Profiles, idle | ~72–77 MB working set | ≤ 80 MB |
  | Hidden to tray | ~4 MB | ≤ 25 MB |
  | Terminal open (one shell, shell excluded) | +3 MB over the window | ≤ 100 MB |
  | Background video 720p playing | ~100 MB | — |
  | Embedded web window (sign-in / console) | +145 MB private, only while it is open | — |

  1.6.1 for comparison: 461 MB working set.
- Left: visual baselines (layer F) as automated checks, the perf suite as enforced budgets (§5.7),
  and everything on macOS (the Mac pass at the end).

### 10.6 Phase 5 status (2026-11-15): packaging and migration built on Windows; VM checks and Mac left

**Release build.** `cargo build -p apm-app --release --no-default-features` (no test hooks: none of
the `APM_*` sandbox variables exist in the binary). Profile: `opt-level = "s"`, fat LTO, one codegen
unit, stripped, **`panic = "unwind"`** (tokio contains a panic to its task; under `abort` a bug in a
background refresh would end the tray app; GPUI's own `catch_unwind` calls are test-only). Exe
**25.5 MB** (24.3 MiB; `native/target/release/aws-profile-manager.exe`), installed as `AWS Profile Manager.exe`.
`crates/apm-app/build.rs` embeds the icon and VERSIONINFO (ProductName/FileDescription/InternalName
"AWS Profile Manager", LegalCopyright "Copyright © 2026 AWS Profile Manager" as 1.x; CompanyName
"AWS Profile Manager" instead of 1.x's leftover Electron default "GitHub, Inc."). The application
manifest comes from GPUI (`windows-manifest`, always on through gpui-platform): PerMonitorV2 DPI,
Common Controls v6, asInvoker, Windows 10 compatibility, segment heap. A second manifest cannot be
linked, so `longPathAware` is not declared (std already uses `\\?\` paths for long paths).

**Identity (same as 1.x, read from the installed 1.6.1).** appId `com.awsprofilemanager.app`;
electron-builder's GUID `d557df58-8eda-5532-9fc4-6897818bafbc` (HKCU uninstall entry and
`HKCU\Software\<GUID>` with InstallLocation, KeepShortcuts=true, ShortcutName); per-user install in
`%LOCALAPPDATA%\Programs\aws-profile-manager`; exe `AWS Profile Manager.exe`; uninstaller
`Uninstall AWS Profile Manager.exe`; shortcuts "AWS Profile Manager" in the Start menu and on the
desktop with AppUserModelID `com.awsprofilemanager.app`; login item HKCU Run
`electron.app.AWS Profile Manager`. 2.0 now sets its process AppUserModelID to
`com.awsprofilemanager.app` (1.x's process ran as `electron.app.AWS Profile Manager`, so its window
and its pinned shortcut were separate taskbar buttons; 2.0 groups them) and, at start, gives any of
its shortcuts that lack it the same id (`platform::sync_shortcut_app_ids_in`, unit-tested).

**Installer** (`native/installer/windows/installer.nsi`, built by `native/tools/build-installer.ps1`;
**9.6 MB** (9.2 MiB; 29 MB installed), `native/target/dist/AWS-Profile-Manager-Setup-<version>.exe`). Hand-written NSIS 3,
one-click like 1.x (progress only), per-user, no elevation. Flags as electron-builder's: `/S`,
`--updated`, `--force-run`, `--no-desktop-shortcut`. Steps:
1. Close the app (an update waits a few seconds for the old app to quit, then ends it; an
   interactive install asks first). Only this user's processes.
2. If the folder holds a 1.x (Electron) install: copy 1.x's own uninstaller to the plugins folder and
   run it as electron-builder does for an older version of itself:
   `/S /KEEP_APP_DATA /currentuser --updated [--keep-shortcuts] _?=<dir>` (never
   `--delete-app-data`; 1.x never set deleteAppDataOnUninstall). Retries 5 times; if it still fails,
   the install stops with 1.x untouched.
3. Install into the same folder, write the same registry entries, keep existing shortcuts (same
   target and id; pinned copies keep working), create missing ones (desktop: on a fresh install, or
   if one existed before), leave the login item as it is (same value name and exe path; the app
   rewrites it from its setting on every start).
4. Start the app unless silent without `--force-run`.
The uninstaller removes only its own files, the shortcuts (unless `--keep-shortcuts`), the login item
if it points at this exe (not on `--updated`) and its registry keys. **App data, keychain entries and
`~/.aws` are never touched** by the installer or either uninstaller. Rollback (§7.4): the 1.6.1
installer runs this uninstaller exactly the way step 2 runs 1.x's, then installs 1.x over it.
Validated by inspection only (7-Zip listing of the built installer, script review): no installer or
uninstaller was run on the development machine, which has the real 1.x install.

**Update feeds** (`native/tools/apm-release`, a workspace binary):
- `apm-release feeds --installer <exe> --version <v> --out <dir>` writes `apm-update.json` (what
  `updater::parse_manifest` reads: `{"version", "platforms": {"windows-x86_64": {"url", "sha256",
  "signature"}}}`, the signature a full minisign `.minisig` text with the file name and version as the
  trusted comment), `<installer>.minisig`, and the bridge feed `latest.yml` in electron-builder's exact
  layout (version, files[url, sha512 base64, size], path, sha512, releaseDate), plus
  `<channel>.yml` for a pre-release (electron-updater asks for `beta.yml` first when allowPrerelease
  is on and the tag is a beta). It refuses a key that does not match the committed public key and
  verifies its own signature before writing.
- Tests: `cargo test -p apm-release` — a generated manifest verifies with apm-core's own
  `parse_manifest` + `verify_installer`, a changed installer and another key are refused, manifests
  merge per platform, the compiled-in key equals the committed one, and (when the real key is on the
  machine) a signature from the release key verifies against the key compiled into the app.
  `node native/tools/check-bridge-feed.mjs <latest.yml> <version>` reads the bridge feed with
  electron-updater's own `parseUpdateInfo`/`resolveFiles` and checks sha512 and size.
- 2.0's updater now runs (it never started before): release builds start the hourly check
  (`APM_DISABLE_UPDATER` turns it off) and install with `/S --updated --force-run`, so the new
  version starts after the update.

**Updater key.** Generated 2026-11-15 with `apm-release keygen` (minisign, encrypted with a random
password; key id `6320B8F7B3AE2144`). Public key committed in `native/crates/apm-core/src/update_key.pub`
and compiled in (`CoreConfig::update_public_key`, `RELEASE_UPDATE_PUBLIC_KEY`). **Secret key:
`%USERPROFILE%\.apm-release\updater.key`, password in `%USERPROFILE%\.apm-release\updater.key.password.txt`**
(folder readable by Michael only), never in the repository. Back both up somewhere safe: losing them
means no 2.x client can be updated automatically again. **Michael: add them as GitHub Actions
secrets** `APM_UPDATER_KEY` (the whole `updater.key` file) and `APM_UPDATER_KEY_PASSWORD`.

**CI.** `.github/workflows/native-ci.yml` (on changes to native/, tests/, src/shared/, resources/):
fmt, clippy `-D warnings`, `cargo test -p apm-core` (vectors, scenarios with the fakes, updater),
`-p apm-release`, app unit tests, release build check; the UI flows on windows-latest (GitHub's
Windows runners have an interactive desktop, which UI Automation needs); layer D round trip with the
real Electron 1.x; `cargo deny` (Linux job); a macOS job left disabled (`if: false`, Mac last).
`.github/workflows/native-release.yml` (v2.* tags or by hand): prepare (tag = `native/Cargo.toml`
version, draft release) → build-windows (installer) ‖ build-mac (disabled) → feeds (signs with the
secrets, checks the bridge feed with electron-updater, uploads installer, feeds and .minisig) →
draft (release notes). **The release is left as a draft**; publishing is by hand. `release.yml`
(1.x) now ignores v2.* tags. No workflow has been run (nothing was pushed).

**How to release 2.x.**
1. Set `version` in `native/Cargo.toml` (`[workspace.package]`), write `docs/releasenotes/<version>.md`,
   commit, tag `v<version>`, push the tag (or run "Native release (2.0)" by hand with the tag).
2. Check the draft: installer, `apm-update.json`, `latest.yml` (+ channel file), `.minisig`.
3. Publish as a **pre-release** first (`2.0.0-beta.N`): 1.x clients with "allow pre-release" on
   update through electron-updater; 2.x betas through their own updater. Then publish `2.0.0` as
   Latest. Keep a `latest.yml` on the newest 2.x release for a few months (§7.1); every 2.x release
   made by this workflow has one.
4. Locally instead: `.\native\tools\build-installer.ps1 -Feeds` (needs NSIS; found on PATH,
   Program Files or electron-builder's cache).

**Migration checks (automated).** Layer D (`tests/parity/roundtrip.spec.ts`, real Electron 1.x and the
2.0 core via `examples/dispatch.rs`): (1) profiles, folders, settings (with the API key), collapsed
folders, the saved IdP credential and the master password move both ways, byte-identical files;
(2) new: Identity Center sessions written by 1.x's real Electron safeStorage are read by 2.0 (DPAPI
key from Electron's `Local State` beside the app data, as installed), reading does not rewrite
`sso-sessions.json`, a 2.0 write (sign-out of one org) keeps the other org's 1.x value byte for byte,
and 1.x then still reads it. Both pass. The `apm2:` write path and rollback-as-absent are covered by
the `sso::protect` unit tests and scenarios.

**Licences.** `native/deny.toml`; `cargo deny check` passes (licenses, advisories, bans, sources).
Allowed: MIT, Apache-2.0 (incl. LLVM exception), BSD-2/3, ISC, Zlib, 0BSD, CC0, Unlicense, BSL-1.0,
Unicode-3.0, MPL-2.0 (cssparser/selectors/dtoa-short, dwrote, option-ext; file-level copyleft, used
unmodified). No GPL; crates dual-licensed with GPL/LGPL (self_cell, r-efi) are used under their
permissive option. `apm-release notices` writes `THIRD_PARTY_NOTICES.txt` (shipped in the install
folder): 504 crates, their licence files, and the Geist (OFL-1.1), Lucide (ISC) and Heroicons (MIT)
licences; 25 crates ship no licence file and are listed with their SPDX licence. The repository has
no `LICENSE` file for the app itself (package.json says MIT) — worth adding.

**Manual VM checklist (Michael; clean Windows 11 VMs, nothing else can prove the installer).**
1. Fresh VM, install **1.5.x** from its GitHub release. Add real data: SAML profiles in two folders,
   an Identity Center org signed in, master password on, saved IdP credential, Open WebUI key, a
   custom app icon and tray style, launch at startup on, a background video, pin the app to the
   taskbar from the Start menu, keep the desktop shortcut.
2. Repeat on a second VM with **1.6.1**, same data.
3. In each, turn on Settings → Debug → Developer options → allow pre-release, check for updates, let it download
   `2.0.0-beta.N`, click restart. Expected: 2.0 starts by itself; same window position and theme;
   every profile, folder, colour and order; master password unlock; saved credential works; SSO org
   still signed in (silent refresh, no browser); AI key still set; app icon and tray style kept;
   pinned taskbar icon and desktop shortcut start 2.0 and group with its window; Apps & features
   shows "AWS Profile Manager 2.0.0-…" once (no 1.x entry left); `%LOCALAPPDATA%\Programs\aws-profile-manager`
   has no Electron files; HKCU Run still has `electron.app.AWS Profile Manager` → the 2.0 exe;
   reboot → starts in the tray; a scheduled refresh runs.
4. In 2.0, sign in to the SSO org again (writes an `apm2:` value) and change a profile.
5. **Rollback:** run the 1.6.1 installer. Expected: 1.6.1 installs over 2.0 without errors; all
   profiles, folders, settings and saved credentials present, including the change from step 4;
   the SSO org asks for one sign-in (its value is now 2.0's) and nothing crashes; shortcuts work.
6. Update again to 2.0 from 1.6.1 and repeat step 3's checks.
7. Also: an install from scratch on a clean VM with the 2.0 installer (interactive: progress, app
   starts, Start menu and desktop shortcuts); uninstall from Apps & features (app data, keychain
   entries and `~/.aws` stay; the Run entry is removed); `/S` silent install and uninstall.
8. 2.0 → 2.0.x through the 2.0 updater once a second 2.x release exists (signature check, restart).

**Left for Phase 5 / 6.**
- The VM checklist above (Michael).
- Secrets `APM_UPDATER_KEY` / `APM_UPDATER_KEY_PASSWORD` on GitHub (Michael), and the first push of
  the workflows (they have never run; expect small CI fixes).
- Mac: `.app`, dmg and `.tar.gz` packaging, the darwin entries in `apm-update.json`
  (`apm-release feeds --platform darwin-aarch64 --merge`), the Mac CI jobs, and §7.3.
- Code signing for Windows (optional): the installer and exe are unsigned, as 1.x's were;
  SmartScreen may warn on the first manual download.
- The development machine's PATH has a stray `C:\Program Files\nodejs"` entry again (seen
  2026-11-15): `npm`/`node` fail from cmd until it is removed (it needs an elevated edit).

## 11. Risks

| Risk | Mitigation |
|------|------------|
| GPUI API churn; not stable on crates.io | Git dependency pinned to one commit; upgrade in dedicated commits; UI kept thin over `apm-core`. |
| Terminal emulator quality (input, IME, selection, performance) | Built on `alacritty_terminal`; dedicated spike; terminal flows in the parity suite; manual daily-use check. |
| Background video in a native UI | Spike in Phase 0 on both OSes; frames decoded only while visible. |
| Accessibility regression vs Chromium | Phase 0 AccessKit check; keyboard navigation flows in the suite; screen-reader items on the manual checklist. |
| gpui-component incompatibility | Decide in Phase 0; fallback is our own small widget set. |
| Licence contamination (Zed GPL crates) | `cargo deny` licence policy in CI; clean-room implementation of terminal view and editor-like widgets. |
| SAML scraping differences in `reqwest` | Fake IdP mirrors the real flow; early manual test against the real IdP. |
| Corporate TLS proxy | `rustls-platform-verifier`; proxy-mode test; manual test on the corporate network. |
| WebView2 Conditional Access blocks embedded SSO | `ssoBrowserMode = 'external'` stays. |
| `safeStorage` decode fails | One SSO re-sign-in per org; never fatal. |
| Bridge update fails mid-install | Old app removed only after new files are in place; 1.x reinstall path. |
| Parity drift while 1.x keeps changing | Every 1.x fix lands with a scenario/flow first; it then fails on Rust until ported. |

## 12. Decisions

Resolved 2026-11-14:

1. **UI technology: GPUI** (native Rust), not Tauri. Backend in a UI-agnostic crate.
2. **Hidden to tray destroys windows**; backend, tray and scheduler stay alive.
3. **Lazy PTY:** spawns on first visit to the Terminal screen.
4. **macOS 14 minimum for embedded SSO**; older versions use the external browser.
5. **No 1.7.0 release.** Test hooks live on the branch for local testing only; the bridge update
   goes straight from 1.6.x.
6. **Unslop runs before the GPUI build** (§9), replacing the earlier "port first, then redesign"
   order, because the UI is rewritten anyway. Confirmed by Michael 2026-11-14.
