# Quest Companion for Sunbird

A native Rust plugin for [Sunbird](https://github.com/sunbird-tools/sunbird), Discord Phoenix's client mod platform. It adds a read-only quest board inside Discord:

```text
/quests
/quests view:Ready
/quests view:Orbs
```

The board shows each quest's name, status, task, progress, reward, and deadline. Use the **Active**, **Ready**, **Orbs**, and **All** buttons to change the view, or **Refresh** to read Discord again. It is a compiled WebAssembly component, not a JavaScript userscript.

## What this is, and what it is not

The request started from a Discord quest completer. That project's core spoofs running games and streams, manufactures watch and voice progress, and in some cases authorizes as the user to post forged achievement progress. Those actions misrepresent activity to Discord, can trigger quest restrictions or account-standing action, and are not included here.

I did not port, vendor, or adapt the supplied Rust translation of Orion. This is a separate, smaller plugin that only reads the account's quest data.

**Included**

- `/quests` with optional `view` choice: `Active`, `Ready`, `Orbs`, or `All`.
- A scrollable native Sunbird page with per-quest status, task progress, progress bar where available, reward text, and a relative deadline.
- Manual refresh and view filters. Data comes from `GET /quests/@me` through Phoenix's own signed-in session.
- An **Open quest board** button on the plugin's Sunbird settings page as an alternative to the command.

**Deliberately not included**

- No game, stream, voice, video, or achievement spoofing or heartbeats.
- No enrollment, claiming, OAuth authorization, or reward automation.
- No write requests to Discord, no external servers, no telemetry, and no stored copy of quest data.
- No background loop and no patching of Discord's modules.

Only the `discord_read` grant is declared. That means the plugin can read through the client's session; it does not request permission to change Discord state.

## Install

1. Download `quest-companion.wasm` from the latest GitHub release.
2. In Sunbird, open **Settings → Sunbird → Plugins** and install the file.
3. Enable **Quest Companion** if it is not enabled already.
4. Run `/quests` in any channel, or click **Open quest board** on the plugin's settings page. The result opens in a plugin page, not as a public message.

Built against `sunbird-sdk` 0.8.5 from revision `220e94fc747a22fed05198b339833e2dec00d930`. The packaged component was loaded and exercised on Windows desktop with the locally installed Sunbird prerelease build `2026.12.18.1602-94d53a138-pre.1797609764`. Phones and other desktop platforms have not been exercised here.

## Privacy and permissions

Quest Companion makes one read request when you run `/quests` or press **Refresh**. The response stays in memory so the board can redraw when you switch filters. It is not written to plugin storage, logged, or sent anywhere else. Error logs contain only a failure category and HTTP status.

Sunbird shows the requested grant on the plugin's page. The plugin declares `discord_read` only. It has no HTTP, Discord write, gateway rewrite, message sending, or native-code grant.

## Project layout

```text
sunbird-quest-companion/
├── Cargo.toml                    workspace, pinned Sunbird SDK revision
├── rust-toolchain.toml           Sunbird's pinned nightly for WebAssembly
├── quest-companion/
│   ├── Cargo.toml                the plugin crate
│   └── src/
│       ├── lib.rs                exposes the model to host tests
│       ├── model.rs              pure quest, time, sorting, and formatting logic
│       └── plugin.rs             Sunbird command, Discord read, and UI
└── .github/workflows/build.yml   release build and wasm artifact
```

The presentation and filtering logic is ordinary Rust with no host calls, so it runs under host-side unit tests. The command and page layer uses only typed `sunbird-sdk` APIs.

## Build from source

Prerequisites:

- Rust via `rustup`. The checked-in toolchain file installs the pinned nightly, `rust-src`, and the `wasm32-unknown-unknown` target.
- [Binaryen](https://github.com/WebAssembly/binaryen/releases) `wasm-opt` on `PATH`, or set `WASM_OPT` to its executable. The current build uses Binaryen version 134.a.
- A checkout of [Sunbird](https://github.com/sunbird-tools/sunbird) to build its `plugin-pack` tool, or a compatible installed `plugin-pack`.

```powershell
git clone https://github.com/Plyxen/sunbird-quest-companion.git
git clone https://github.com/sunbird-tools/sunbird.git sunbird

$env:WASM_OPT = "C:\path\to\binaryen\bin\wasm-opt.exe"
Push-Location sunbird
try {
   cargo run --release -p plugin-pack -- ..\sunbird-quest-companion\quest-companion --out ..\sunbird-quest-companion\dist
} finally {
   Pop-Location
}
```

That writes `dist/quest-companion.wasm`. Run the packager from the Sunbird checkout: the plugin repository's Cargo config selects the WebAssembly target for its own builds. `plugin-pack` shrinks the module with `wasm-opt`, wraps it as a WebAssembly component, checks its imports against the declared grant, and preserves the plugin manifest.

For the host-side logic tests, run from the directory that contains the clone so the plugin's WebAssembly Cargo config does not apply:

```powershell
cargo +nightly-2026-11-20 test --manifest-path sunbird-quest-companion\Cargo.toml --target x86_64-pc-windows-msvc -p quest-companion --lib
```

Use the native host triple for your machine (`x86_64-unknown-linux-gnu` on x86-64 Linux, or `aarch64-apple-darwin` on Apple silicon, for example). No host test touches Discord or Sunbird.

## Verification

- Ten host unit tests cover timestamp parsing, deadline and duration formatting, task labels and progress, status classification, view filtering and ordering, and summary text.
- `plugin-pack` built the component cleanly and reported manifest version `0.1.0` by author `Plyxen`.
- The locally installed Sunbird loaded it as enabled and supported with an empty error field, and reported only the `discord-read` permission.
- Sunbird listed `/quests` as registered by `quest-companion`.
- Triggering the board through the plugin's settings button made the real read request and rendered the returned quests. Aggregate checks confirmed that names, tasks, rewards, deadlines, progress values, and Orb quantities were populated. The temporary diagnostic counters used for that check were removed from the release build.
- The filter and Refresh controls share the tested rendering path, but were not clicked through on the live desktop session.

## Data handling notes

- Raw Discord endpoints use both `snake_case` and camelCase shapes depending on where the data comes from, so the parser accepts both for quest configuration and user status.
- `task_config_v2` is preferred when it contains tasks; legacy `task_config` is the fallback. Progress is read per task key, with the stream-seconds field as a fallback.
- The displayed task is the one with the most credited progress. If none has progress, desktop tasks are preferred, then video, activity, achievement, console, and unknown tasks.
- A quest with `completed_at` and no `claimed_at` is **Ready to claim**. A claimed quest is **Claimed**. An unfinished quest past `expires_at` is **Expired**. An accepted quest is **In progress**. Everything else is **Available**.
- Orb totals only include rewards that explicitly carry a positive `orb_quantity` or `orbQuantity`. Reward names are displayed as Discord sends them.
- Deadlines are relative to the device clock. A missing or unparseable deadline is treated as no listed deadline, not as an expired quest. Status is based on Discord's timestamps, not on a locally computed progress target.

The parser is defensive: missing optional fields fall back to readable placeholders, and server-provided text is collapsed to a single line before display.

## Scope and compatibility

This is not affiliated with Discord or Sunbird. Sunbird's plugin API is still moving with Phoenix early-access builds, so a Sunbird update can require rebuilding against a newer SDK revision. The plugin keeps the public API surface intentionally small.

It does not complete quests, accept quests for you, or claim rewards. Progress only moves when you meet the quest's requirements through Discord's normal client.

## License

The plugin source is MIT licensed. Sunbird and `sunbird-sdk` are separate projects under their own license (EUPL-1.2).
