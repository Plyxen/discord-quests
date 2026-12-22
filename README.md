# Discord Quests for Sunbird

A native Rust plugin for [Sunbird](https://github.com/sunbird-tools/sunbird), Discord Phoenix's client mod platform. It adds a quest board inside Discord, with optional automation for Orb quests (all off by default):

```text
/quests
/quests view:Ready
/quests view:Orbs
```

The board shows each quest's name, status, task, progress, reward, and deadline. Use the **Active**, **Ready**, **Orbs**, and **All** buttons to change the view, or **Refresh** to read Discord again. It is a compiled WebAssembly component, not a JavaScript userscript.

## Automation (off by default)

The plugin's settings page has these switches, all **off** except **Orb quests only**:

- **Auto-accept Orb quests** — accepts active quests that pay Orbs through Discord's `POST /quests/{id}/enroll` request (with the quest's `traffic_metadata_sealed`).
- **Auto-complete Orb quests** — for accepted Orb quests: sends `POST /quests/{id}/video-progress` for `WATCH_VIDEO` / `WATCH_VIDEO_ON_MOBILE` tasks (about one step every 9 seconds until the target); sends `POST /quests/{id}/heartbeat` for `PLAY_ON_DESKTOP` tasks every 55 seconds until the target; sends the same heartbeat with a `stream_key` and `application_id` for `STREAM_ON_DESKTOP` tasks; and completes `ACHIEVEMENT_IN_ACTIVITY` tasks through the activity's own Discord Says backend.
- **Stream quests** — builds a stream key in Discord's format, `call:<dmChannelId>:<ownerId>` from the first DM channel (falling back to a guild voice channel as `guild:<guildId>:<channelId>:<ownerId>`), and sends `{stream_key, application_id, terminal:false}` to the quest heartbeat every 55 seconds. The key stays in memory and is never logged. Discord's desktop client normally opens a stream heartbeat only while a real Go Live is running with another person in the channel; a direct heartbeat may be accepted, or Discord may reject it with a 4xx or not credit progress, in which case the plugin logs the refusal once and stops retrying that quest. No `STREAM_ON_DESKTOP` quest was in the live catalogue during testing (checked across 90 delivered quests), so this path is not yet confirmed end to end.
- **Achievement activities** — Discord validates these on the app's backend, not the client, so the plugin follows Orion's OAuth flow: takes a snapshot of the app's existing OAuth grants (`GET /oauth2/tokens`), authorizes the app through the signed-in session (`POST /oauth2/authorize` with `authorize: true`), gets a proxy ticket (`POST /applications/{appId}/proxy-tickets`), exchanges the code at `https://{appId}.discordsays.com/.proxy/acf/authorize`, reports the target to `/.proxy/acf/quest/progress` with the quest id in `X-Discord-Quest-ID` and the body, and revokes only any OAuth grant the flow created. Existing grants are never touched; tokens, codes, proxy tickets and grant ids are never logged or stored. Activities Discord blocks as age-gated or delisted (HTTP 403 code 50165) are skipped and logged once. The flow refuses redirects and only contacts the HTTPS host `{appId}.discordsays.com`.
- **Auto-claim rewards** — claims completed Orb quests with `POST /quests/{id}/claim-reward`. Discord may require a captcha; when it refuses, the plugin logs it and leaves the reward for you to claim in Discord.
- **Orb quests only** — on by default, so only quests that pay Orbs are touched. Turn it off to let the switches work on every quest.

Not supported: `PLAY_ON_XBOX` and `PLAY_ON_PLAYSTATION` tasks (Discord requires a linked Xbox/PlayStation account that is online and playing the game on console; `POST /quests/{id}/console/start` returned 403 `Missing Permissions` code 50013 in testing on an account with no console links), and any other task type. Those quests can still be accepted if **Auto-accept** is on, but this plugin skips completing them and logs that once.

**Account risk:** this automates quests and spoofs progress. Orion's README notes Discord has been enforcing against quest automation since April 2026 (system notices, 14-day quest restrictions, quests locked, account-standing strikes). Use the switches at your own risk.

## Install

1. Download `discord-quests.wasm` from the latest GitHub release.
2. In Sunbird, open **Settings → Sunbird → Plugins** and install the file.
3. Enable **Discord Quests** if it is not enabled already.
4. Run `/quests` in any channel, or click **Open quest board** on the plugin's settings page. The result opens in a plugin page, not as a public message.

The plugin declares `discord-read`, `discord-write` and `http`. The write grant is only used by the auto switches above; `http` is used only for the achievement flow's two `{appId}.discordsays.com` POSTs. With the switches off the plugin only reads `/quests/@me` and makes no writes or web requests. Sunbird shows the grants on the plugin's page.

## Privacy and permissions

With the switches off, the plugin makes one read request when you run `/quests` or press **Refresh**, and stores no copy of the response. With an auto switch on, the background loop reads `/quests/@me` about once a minute when idle (more often while a watch task or heartbeat is due) and sends only the enroll, video-progress, heartbeat, claim-reward or achievement requests the switches ask for. For a `STREAM_ON_DESKTOP` quest it reads `/users/@me/channels` (or `/users/@me/guilds` and `/guilds/{id}/channels`) once to build an in-memory stream key and never logs it. For an `ACHIEVEMENT_IN_ACTIVITY` quest it temporarily authorizes the quest's app through Discord's own OAuth flow, revokes only the grant it created in the same run, and makes the two `{appId}.discordsays.com` POSTs with a refused-redirect fetch. It needs no gateway, message or native-code grant; it logs action counts and statuses, never tokens, codes, proxy tickets, grant ids, stream keys or request headers.

## Project layout

```text
discord-quests/
├── Cargo.toml                    workspace, pinned Sunbird SDK revision
├── rust-toolchain.toml           Sunbird's pinned nightly for WebAssembly
├── discord-quests/
│   ├── Cargo.toml                the plugin crate
│   └── src/
│       ├── lib.rs                exposes the model to host tests
│       ├── model.rs              pure quest, time, sorting, and formatting logic
│       └── plugin.rs             Sunbird command, Discord calls, automation loop, and UI
└── .github/workflows/build.yml   release build and wasm artifact
```

The presentation, filtering, and formatting logic is ordinary Rust with no host calls, so it runs under host-side unit tests. The command, page, and automation layer uses only typed `sunbird-sdk` APIs (`discord::get`, `discord_write::send`, `host::defer/sleep`, `settings`).

## Build from source

Prerequisites:

- Rust via `rustup`. The checked-in toolchain file installs the pinned nightly, `rust-src`, and the `wasm32-unknown-unknown` target.
- [Binaryen](https://github.com/WebAssembly/binaryen/releases) `wasm-opt` on `PATH`, or set `WASM_OPT` to its executable. The current build uses Binaryen version 134.a.
- A checkout of [Sunbird](https://github.com/sunbird-tools/sunbird) to build its `plugin-pack` tool, or a compatible installed `plugin-pack`.

```powershell
git clone https://github.com/Plyxen/discord-quests.git
git clone https://github.com/sunbird-tools/sunbird.git sunbird

$env:WASM_OPT = "C:\path\to\binaryen\bin\wasm-opt.exe"
Push-Location sunbird
try {
   cargo run --release -p plugin-pack -- ..\discord-quests\discord-quests --out ..\discord-quests\dist
} finally {
   Pop-Location
}
```

That writes `dist/discord-quests.wasm`. Run the packager from the Sunbird checkout: the plugin repository's Cargo config selects the WebAssembly target for its own builds. `plugin-pack` shrinks the module with `wasm-opt`, wraps it as a WebAssembly component, checks its imports against the declared grants, and preserves the plugin manifest.

For the host-side logic tests, run from the directory that contains the clone so the plugin's WebAssembly Cargo config does not apply:

```powershell
cargo +nightly-2026-11-20 test --manifest-path discord-quests\Cargo.toml --target x86_64-pc-windows-msvc -p discord-quests --lib
```

Use the native host triple for your machine (`x86_64-unknown-linux-gnu` on x86-64 Linux, or `aarch64-apple-darwin` on Apple silicon, for example). No host test touches Discord or Sunbird.

## Verification

- Twelve host unit tests cover timestamp parsing, deadline and duration formatting, task labels and progress, status classification, view filtering and ordering, and summary text.
- `0.4.0` was built with `plugin-pack`, loaded on Windows desktop Sunbird prerelease `2026.12.21.0103-603308f-pre.1` as enabled and supported with no error, and reports `discord-read`, `discord-write` and `http`. `GET /users/@me/channels` returned 200 with 50 usable DM channels and `GET /users/@me/guilds` returned 44 guilds, so a stream key can be built when a `STREAM_ON_DESKTOP` quest appears; none was present in the 90 delivered quests tested, so the stream heartbeat path is implemented from the documented request format but not yet verified end to end.
- Live checks with the switches on a real account: `POST /quests/{id}/enroll` returned 200 and set `enrolled_at`; `POST /quests/{id}/video-progress` with timestamp steps advanced `progress.WATCH_VIDEO` (7.6 -> 7, then 14 -> completed); `POST /quests/{id}/heartbeat` with `{application_id, terminal:false}` returned 200 and moved `progress.PLAY_ON_DESKTOP` by the elapsed seconds (536 -> 540 over 4 seconds). `POST /quests/{id}/claim-reward` with `{platform:0, location:11, is_targeted:false, metadata_sealed:null, traffic_metadata_sealed}` returned 403 code 10008 in that check, so auto-claim logs the refusal and leaves the reward for manual claiming.
- Achievement flow live check on two active Orb quests (`Werwulf`, app 1550095387505860719, and `Dune: Part Three`, app 1576901211469119488): both completed via Discord Says (`progress` 5/5 recorded by Discord, status done) and both were claimed afterwards. `GET /oauth2/tokens` showed zero grants for either app after the run, so only the temporary grant was created and it was revoked. The bypass code follows Orion's verified request contract, including `X-Discord-Quest-ID` and `quest_id` in the progress body; the initial build that sent an empty `X-Auth-Token` header failed in WinHTTP on Windows (os error 12150), so the authorize POST omits that empty header.
- Discord currently reports HTTP 400 or `Unknown Message` (code 10008) for the API claim request even on completed quests, so auto-claim is kept off by default and the plugin logs the refusal and leaves the reward for manual claiming.
- Console-only check: `POST /quests/1580333474475409611/console/start` returned 403 `Missing Permissions` (code 50013) in all variants because the test account has no linked Xbox/PlayStation connection; console tasks remain unsupported.
- The automation switches are off by default; a live loop with only Orb quests enabled was left running with no Orb quests active at the time.

## Data handling notes

- Raw Discord endpoints use both `snake_case` and camelCase shapes depending on where the data comes from, so the parser accepts both for quest configuration and user status.
- `task_config_v2` is preferred when it contains tasks; legacy `task_config` is the fallback. Progress is read per task key, with the stream-seconds field as a fallback.
- The displayed task is the one with the most credited progress. If none has progress, desktop tasks are preferred, then video, activity, achievement, console, and unknown tasks.
- A quest with `completed_at` and no `claimed_at` is **Ready to claim** until its reward deadline (`rewards_expire_at`), and **Expired** after it. A claimed quest is **Claimed**. An unfinished quest past `expires_at` is **Expired**. An accepted quest is **In progress**. Everything else is **Available**.
- Orb totals only include rewards that explicitly carry a positive `orb_quantity` or `orbQuantity`. Reward names are displayed as Discord sends them.
- A quest whose task config joins its tasks with `and` needs all of them: the board lists the unfinished ones as **Also needed** instead of **Other options**. The auto settings still work on one task per quest.
- The board belongs to one account. Switching accounts closes it and opens it again for the new one, and an answer whose `user_status.user_id` is another account's is asked for again, up to three times, then refused. An answer without any accepted quest names no user, so it can't be checked that way.
- Deadlines are relative to the device clock. A missing or unparseable deadline is treated as no listed deadline, not as an expired quest. Status is based on Discord's timestamps, not on a locally computed progress target.

The parser is defensive: missing optional fields fall back to readable placeholders, and server-provided text is collapsed to a single line before display.

## Scope and compatibility

This is not affiliated with Discord or Sunbird. Sunbird's plugin API is still moving with Phoenix early-access builds, so a Sunbird update can require rebuilding against a newer SDK revision. The plugin keeps the public API surface intentionally small.

With the auto switches on, the plugin sends Discord's own quest enroll, progress/heartbeat, claim and OAuth requests through the signed-in client session, and for achievement quests posts the two progress calls to the quest app's own `discordsays.com` backend. It does not patch Discord's modules, inject game processes, or contact any other server.

## License

The plugin source is MIT licensed. Sunbird and `sunbird-sdk` are separate projects under their own license (EUPL-1.2).
