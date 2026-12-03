# Momentrace（时迹）

Current release: **v0.2.11**.

Windows-only, local-first desktop app usage tracking. It records foreground **applications only** (never window titles, keystrokes, browser URLs, or cloud data).

## Prerequisites

- Node.js 20+
- [Rust stable](https://rustup.rs/) with the MSVC Windows target
- Microsoft C++ Build Tools / Windows SDK required by Tauri

## Run

```powershell
npm install
npm run tauri dev
```

## Build

```powershell
npm run tauri build
```

All data is stored in the user-local app-data directory under `com.local.momentrace`.

## Application library

- The Categories page defaults to applications used in the last 90 local calendar days (excluding ignored apps). Switch to All applications, Ignored, or Uncategorized as needed.
- Search matches the display name or executable across the entire library, including old and ignored applications. Results are paginated and show last use and retained total usage.
- The trash button on an application row permanently deletes **only that application's usage history**, after confirmation. Its custom name, category, ignore policy and idle-tracking setting are preserved. Other applications are unaffected.
- Deleting history also discards any pending tracking segment for that application, so old time cannot be written back. Future usage is recorded normally unless the application is ignored or tracking is paused.
- Filtering does not delete data. Automatic expiry, short-activity filtering and history aggregation are not enabled.

## Tests

```powershell
# Frontend library tests require Node.js 22.18+ (native TypeScript support).
npm test
npm run build
# Run with the Microsoft C++ Build Tools / Windows SDK environment loaded.
cargo test --lib --manifest-path src-tauri/Cargo.toml
```
