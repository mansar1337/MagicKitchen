# Repository Guidelines

MagicKitchen is a Tauri 2 desktop app for unpacking, editing, and repacking Android images (ext4, sparse, EROFS, payload.bin, ARCS) and APKs. Rust backend, vanilla TypeScript frontend, Vite.

## Where things are

- `src-tauri/` is the real app. `src/lib.rs` wires the Tauri builder and registers every command; `src/commands.rs` implements the command API; `formats/` detects/parses images; `fs/` extracts, packs, browses, and edits APKs; `payload/` handles `payload.bin`; `utils/` is shared helpers.
- `src-tauri/src/main.rs` only calls `magickitchen_lib::run()`. The package is `magickitchen`, but the library crate is `magickitchen_lib` (tests import that name).
- `frontend/` is vanilla TypeScript, not a framework: `index.html` holds markup, `src/main.ts` behavior, `src/styles.css` the AMOLED theme. Vite only transpiles TypeScript; there is no `tsconfig.json`, typecheck, linter, or frontend test suite.
- New Tauri commands need the `#[tauri::command]` in `commands.rs` and registration in `generate_handler!` in `lib.rs`. Plugin APIs (dialog/fs/shell) also need entries in `src-tauri/capabilities/default.json`.

## Commands

- Install frontend deps: `cd frontend && npm install` (Node 18+; Vite 5 requires it).
- Run the app from the repo root: `cargo tauri dev` (starts Vite on strict port 5173). The Tauri CLI is the global `cargo tauri` subcommand; there is no npm `tauri` script.
- Package: `cargo tauri build`.
- Frontend only: `cd frontend && npm run dev` / `npm run build` (`build` does not typecheck).
- Format: `cargo fmt --manifest-path src-tauri/Cargo.toml`.
- Lint: `cargo clippy --manifest-path src-tauri/Cargo.toml`.
- Unit tests: `cd src-tauri && cargo test --lib`.
- Full suite: `cd src-tauri && cargo test`.
- Single integration suite: from `src-tauri`, `cargo test --test apk` or `cargo test --test roundtrip`.

**Use `src-tauri/Cargo.toml` for Rust work.** The root `Cargo.toml`/`Cargo.lock` are stale leftovers pointing at nonexistent `src/main.rs`/`src/lib.rs`, so `cargo check`/`cargo test` at the repo root fail. `cargo tauri ...` from the root is the exception because the Tauri CLI targets `src-tauri`.

## Runtime layout

- Kitchen dir: `MAGICKITCHEN_HOME` if set; otherwise the nearest directory containing both `src-tauri/` and `frontend/` (searching up from the executable and current dir), falling back to the executable/current dir. Projects are `<kitchen>/Magic_<name>`; `<kitchen>/projects.json` tracks moved projects, and `<kitchen>/apkeditor.json` remembers a user-picked jar.
- `vendor.img` unpacks to `vendor/` alongside `config/vendor_fs_config` and `config/vendor_file_contexts`. Packing reads those back to restore uid/gid/mode/caps/SELinux. Selective extraction writes its own `fs_config`/`file_contexts` sidecars under `<output>/config/`; do not overwrite the section-wide file with them.
- APK decode trees live at `<project>/.apk/<relative apk path with / replaced by __>` (for example `vendor/app.apk` → `<project>/.apk/vendor__app.apk/`), never next to the APK, because sections are packed as-is. Smali goes under `smali/<dex stem>/`.
- APKEditor lookup: `MAGICKITCHEN_APKEDITOR`, then `<kitchen>/apkeditor.json`, then the bundled resource, then `tools/APKEditor.jar` in a source checkout. `java` must be on `PATH`. The jar is a pinned external dependency in `dependencies.json` (REAndroid/APKEditor V1.4.9) and is restored/verified by `node scripts/fetch-dependencies.mjs`; `src-tauri/build.rs` fails the build if `tools/APKEditor.jar` is missing.
- `payload.bin` bypasses the normal unpack path; use `list_payload_partitions`/`extract_payload`. Detection is by file magic, not extension.
- `detect_format` covers payload, ARCS, sparse, ext4, and EROFS, with raw as the fallback. `supported_formats()` also lists squashfs/fat/ntfs/iso9660/udf, which have no parser or unpack path.

## External tools and tests

- Packing ext4/sparse needs `mkfs.ext4`; `debugfs` is optional, but without it fs_config/file_contexts are not applied and ownership/modes/SELinux are lost. Packing EROFS needs `mkfs.erofs`; EROFS unpacking uses the built-in reader (or `erofsfuse` when available). Unit tests that exercise these tools skip when the tools are missing. APK smali/resource editing needs Java 11+.
- Round-trip fixture: `MAGICKITCHEN_FIXTURE` points at a project with `<section>/`, `<section>.img`, `config/<section>_fs_config`, and `config/<section>_file_contexts`. Run `cd src-tauri && MAGICKITCHEN_FIXTURE=... cargo test --test roundtrip -- --test-threads=1`; the test writes temporary images and sidecars into the fixture.
- APK fixture: `MAGICKITCHEN_APK_FIXTURE` points at a real `.apk` (copied to temp first); `MAGICKITCHEN_APKEDITOR` optionally overrides the jar. Run `cd src-tauri && cargo test --test apk`.
- Integration tests skip and still report `ok` when their env vars are absent. A green integration run with no fixtures does not exercise the real round trip; use `-- --nocapture` to see the skip messages.

## Conventions

- Keep filesystem work in Rust commands; the frontend calls them through `invoke` and renders the results. `npm run dev` alone uses a browser fallback that returns `null` for backend calls, so verify behavior with `cargo tauri dev`.
- Preserve the vanilla TS + single stylesheet structure; no component framework or CSS modules.
- No CI, pre-commit, frontend linter, or frontend test command is configured.
