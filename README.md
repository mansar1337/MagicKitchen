# MagicKitchen

Android .img kitchen — unpack, pack, and modify system images.

## Design: Minimal AMOLED

- **Background**: #000000 (true AMOLED black)
- **Surface**: #0D0D0D–#121212
- **Text**: #F5F5F5 (primary), #8A8A8A (secondary)
- **Accent**: #4F8CFF (single accent color)
- **Progress bar**: Fixed bottom, 4-5px height, accent color, plus a stage label when a task reports stages
- **Typography**: System font (SF Pro / Inter / Roboto), 2-3 sizes
- **Components**: Flat buttons, no shadows, 8-12px radius, thin borders

## Features

- Create and manage projects
- Import .img files
- Select multiple images in the Images view and unpack them in parallel, with a separate cancellable task for each image
- Detect image format (sparse, ext4, erofs, raw, Android Super)
- Unpack images to directories (`vendor.img` → `vendor/`); ext4 and the built-in EROFS reader run in Rust, copy files in parallel and reuse buffers without temporary copies of the image data (on Linux EROFS full unpack prefers `erofsfuse` when available and falls back to the built-in LZ4 reader)
- Pack directories back to images (ext4, Android sparse, EROFS)
- Unpack partitions from `super.img` and build Super images with A-only, A/B or Virtual A/B layouts (Tools → Super → Super Pack)
- Inspect a Super image's metadata, partition table and raw `lpdump` output (Tools → Super → Super info dumper)
- Restore owners, permissions, capabilities and SELinux labels from `config/`
- Browse unpacked sections in the Explorer and edit text files in place
- Open any file or APK entry from the Explorer's right-click menu in a full-window HEX editor with nibble/ASCII editing, selection, undo/redo, offset jump, hex/text search, and save/revert
- Open an `.apk` in the Explorer and edit its classes in the Dex editor: disassemble to smali, search classes and code, edit with highlighting and find, then rebuild the apk
- Unpack, edit and pack standalone `.arsc` resource tables, and edit the resource table inside an `.apk`
- Open `AndroidManifest.xml` and `res/**/*.xml` inside an `.apk` in the text editor with XML highlighting and rebuild them together with smali and resource-table edits
- Search partitions in `payload.bin` before extracting; the built-in Rust unpacker parses the manifest and supports full-OTA REPLACE, REPLACE_BZ, REPLACE_XZ, REPLACE_ZSTD, ZERO and DISCARD operations, unpacking selected partitions in parallel, each with its own task and progress in the Tasks dock; optionally delete the source `payload.bin` after a successful unpack
- Extract selected files straight from an image, without unpacking it all
- Check split-CIL SELinux policies with `secilc`, `checkfc` and `checkseapp`, and auto-fix unresolved/redeclared CIL forms, invalid context lines and stale `precompiled_sepolicy` (Tools → SELinux Checker)
- Plugin library (Plugins view): modular self-describing zip plugins (bundled examples include **ColorOS 16/17 Hals**, **ColorOS 17 Engineer Hal**, **Flyme AUX Hal** and the **Flyme 12.7 Debloat** cleanup preset) can be dropped into the resources folder or added from disk, applied to unpacked sections with merged `fs_config`/`file_contexts` metadata or backup-backed file deletions, and removed to restore the project
- Long-running unpack/pack, APK/dex/resource-table build, plugin apply/remove and SELinux check/fix operations stay tracked in the bottom-right **Tasks** dock; the Dex editor, resource-table editor and SELinux windows can also be sent to the background and restored when ready
- Running tasks can be cancelled from the Tasks dock: child tools are stopped, partial output is removed, and payload partition tasks stop independently
- Unpacked sections can be deleted from the project's section list; the folder, its `config/` sidecars and the section's plugin state are removed
- Minimal AMOLED UI

### Unpack / pack layout

Unpacking `vendor.img` creates a `vendor/` directory next to it. Metadata
extracted from the image lands in `config/vendor_fs_config` and
`config/vendor_file_contexts`, and packing reads them back, so the
unpack → edit → pack cycle does not lose uid/gid/mode/capabilities or
SELinux labels.

Packing shells out to the usual tools, which have to be on `PATH`:

| Format | Tools | Notes |
| --- | --- | --- |
| ext4 | `mkfs.ext4`, `debugfs` (e2fsprogs) | `mkfs.ext4 -d` fills the image, `debugfs` applies `fs_config` |
| sparse | same as ext4 | ext4 image converted to Android Sparse by the built-in writer |
| erofs | `mkfs.erofs` (erofs-utils) | built from a tar, the only way to set owners and xattrs without root |

### Super images

Android Super (`super.img`) is detected whether raw or Android Sparse:
opening it shows the logical partition table (size, group, attributes)
and **Extract all** / **Extract selected** write the chosen partitions as
`<name>.img` next to the Super image. The extracted metadata (Super size,
layout, group, partition type, sparse flag and partitions) is saved to
`config/super.json` in the project.

**Tools → Super → Super Pack** builds a Super image from `.img` files in
the project root. Choose the layout (`A-only`, `A/B` or `Virtual A/B`),
partition attributes (`readonly` or `none`), group name (presets plus a
custom value) and Super size, select the partition images, and toggle
Sparse output. Under A/B and Virtual A/B layouts, files without a slot
suffix go to slot A (`_a`); a `_b` suffix places the image in slot B.
When `config/super.json` exists, its values and partition selection
prefill the dialog.

**Tools → Super → Super info dumper** reads a Super image from the project
(or an `.img` file chosen on disk) and shows the parsed metadata, logical
partition table and the raw `lpdump` output in plain text and JSON, with a
button to copy the dump.

Super handling shells out to `lpdump`, `lpunpack` and `lpmake`
(android-tools / liblp on `PATH`). Sparse Super inputs are expanded to a
temporary raw file when the tools require it, and raw partition images
are wrapped in temporary Sparse containers for `lpmake`.

### Searching and extracting single files

Opening a `payload.bin` shows a partition list with a search box: filtering
narrows the list, and "Select all" acts on the whole manifest, so a search
never silently drops a previously picked partition. Extracting several
partitions runs them concurrently on a worker pool sized to the CPU cores,
and every selected partition gets its own task in the Tasks dock with
independent progress and error reporting; the progress bar shows the
combined progress of the whole extraction.

The `payload.bin` reader and unpacker are built into the app (no external
payload dumper): it parses the header and protobuf manifest itself and
unpacks full OTA payloads. Incremental/differential operations such as
`SOURCE_COPY` and `BSDIFF` need the old partition images and are rejected
with a clear error.

Opening an ext4/erofs/sparse image adds "Extract files": the contents are
listed straight from the image (nothing is unpacked first), a second search
box filters paths, and the checked ones are written to the chosen folder.
Directories can be checked too — a checked directory pulls in its whole
subtree. Paths from the request that are not in the image are reported back
instead of failing quietly.

Selective extraction does **not** touch the section's own
`config/<image>_fs_config`: that file describes the whole tree, and
overwriting it with a handful of entries would lose the metadata of every
other file. The extracted subset gets its own sidecars in
`<output>/config/<folder>_fs_config`.

For a sparse image the container is expanded into a temporary ext4 first, so
listing or a selective extraction costs one full write of the raw image.

### Plugins

The **Plugins** view manages overlays for unpacked sections. A plugin is a
zip archive with section folders at its root (`odm/...`, `vendor/...`) and
optional metadata sidecars named `<section>_fs_config` and
`<section>_file_contexts` (either at the archive root or under `config/`).
The sidecars may use image-root paths (`odm/bin/...`) or section-relative
paths (`bin/...`); the section prefix is stripped when merging. An optional
`plugin.json` at the root supplies `id`, `name`, `description`, `version`
and `author`; without it the file name and detected sections are used.
It can also list paths to delete in a `delete` array, written relative to
the project (`product/custom`, `system/system/app/AppCenter`); they are
moved to the plugin backup on apply and restored on removal, and their
entries are filtered out of the section sidecars while the plugin is
active.

The library lives in `<kitchen>/plugins/` (`*.zip` plus a runtime
`plugins.json` registry used for imported archives and dismissed examples).
Bundled plugins are standalone, self-describing zip archives in
`src-tauri/resources/plugins/`, each carrying its own `plugin.json`
metadata (plus any `delete` paths). They are discovered automatically:
`build.rs` discovers and watches every `*.zip` in that folder and
`tauri.conf.json` bundles the folder with a glob, so adding or removing a
bundled plugin is just dropping a self-contained zip into
`src-tauri/resources/plugins/` — no code or registry changes are needed.
On first use the archives are copied into the project kitchen library and
marked as bundled; in a source checkout the same folder is used as the
seed. **Add plugin** imports any zip from disk, and zips dropped into the
library folder by hand are discovered automatically.

Pick a project (defaults to the open project) and apply a plugin only when
its target section folders are already unpacked. Files are added or replaced
and the plugin's metadata is merged into the project's
`config/<section>_fs_config` and `config/<section>_file_contexts`; existing
entries stay intact. Before touching anything the archive is checked for
absolute paths, `..`, symlinks and duplicate entries, and the project is
checked so one plugin cannot silently overwrite another applied plugin's
files. Backups of replaced files and the original sidecars, plus an install
manifest, are kept in `<project>/config/.plugins/`. **Remove from project**
restores replaced files, deletes added files and rebuilds the sidecars from
the base layer and any remaining plugins, so applying and removing several
plugins in any order keeps each plugin's metadata separate. A plugin that
is applied to any project cannot be deleted from the library until it is
removed from that project. Apply/remove/import actions also appear in the
Tasks dock.

### Explorer

The Explorer walks the unpacked folders of the current project — the files
are already on disk, so listing a folder and editing a file cost nothing
(reading the same listing out of a 2 GB image would mean unpacking it
first). Pick a section in the header, walk folders with the breadcrumbs,
filter the current folder with the search box, and click a text file to
open it. File rows highlight smoothly under the cursor, and opening a
folder slides the new list in (forward from the right, back from the
left); the image file tree and resource table folders animate the same
way.

The editor takes over the whole window rather than sharing it with the
file list: props are read line by line, and half the width is not much
help for that. It appears with a short fade-and-rise, and `Esc` (or the
× in its header) gives the Explorer back, asking first about unsaved
changes.

Lines are numbered in a column of their own, so the gutter scrolls with
the text instead of pushing it aside; the line the caret is on is marked
in both the gutter and the text, and the header shows `Ln`/`Col`. The
active line is placed from the geometry of the number itself, not from a
computed `line-height`: a rounded line height drifts a fraction of a pixel
per line and ends up several lines off by the four hundredth line. Line
count comes from a counter rather than `split`, and numbers are built
once per file and only appended to — repainting them on every keystroke
would be work for nothing. The gutter is capped at 50 000 lines so a
pathological file can't lock the tab.

The editor covers what an Android image is mostly made of: `txt`, `xml`,
`prop`, plus `conf`, `cfg`, `ini`, `rc`, `json`, `sh`, `smali`, `gradle`
and friends. A file without an extension (`init.rc`, `hosts`) is judged by
its contents, so it opens too. `Tab` indents instead of leaving the field,
`Ctrl+S` saves.

`prop` files get syntax highlighting — comments, section headers and the
`key=value` split are painted — and so do `.json` ones (keys, strings,
numbers, booleans) and `.xml` ones (tags, attributes, strings, comments,
entities and CDATA). Since a `textarea` cannot hold markup, the
text is drawn by a `<pre>` underneath it while the textarea keeps the
caret and the selection; both share one CSS rule, so they stay aligned
character for character, and the layer follows the scroll. Files over
256 KiB are left unhighlighted, because repainting them on every keystroke
costs more than the colors are worth.

`Ctrl+F` opens a find bar over the text: `Enter` and `Shift+Enter` walk
the matches, the current one is selected and its line is brought on
screen, and `Esc` closes the bar. Matches are case-insensitive and
counted over the whole file up front, so stepping to the next one costs
nothing. Token colors and search hits are cut from the same line into
non-overlapping pieces — one HTML layer cannot carry two markups, and
nesting them would only fight over the background.

Saving rewrites the file **in place**, keeping the mode and owner the
unpacking gave it — a temporary file with a rename would silently reset
them to the umask, and `sh` would stop being executable. Everything the
editor refuses to open is still one click away from the system app.

Binary files, non-UTF-8 text and anything over 4 MiB are not editable
here: a truncated read saved back would eat the tail of the file. Binary
is decided by the extension, by a signature (zip, ELF, dex, PNG, gzip,
zstd, …) and, for files without an extension, by how much printable text
is in the first kilobytes — a zip starts with printable bytes and has no
NULs, so "valid utf-8" alone used to open an apk in the text editor.

Right-click a file row (or press `ContextMenu` / `Shift+F10`) and choose
**Open in HEX editor** to edit the raw bytes instead. This works for files
on disk, symlinks, standalone `.arsc` files, and entries inside an `.apk`.
The HEX editor takes over the window like the text editor and shows 16
bytes per row with offset, hex and ASCII columns; rows are virtualized so
even multi-megabyte files scroll smoothly. Click a byte to edit its high
or low nibble, click the ASCII column to edit characters, drag or
`Shift`-click to select, and use arrows, `PageUp`/`PageDown`,
`Home`/`End`, `Ctrl+A` and `Tab` (switch hex/ASCII) to navigate. `Ctrl+Z`
and `Ctrl+Y` undo/redo, `Ctrl+G` jumps to a hex offset, and `Ctrl+F`
focuses the find bar (`Enter` / `Shift+Enter` cycle matches in hex or text
mode). `Ctrl+S` saves, `Esc` closes, and unsaved changes are confirmed
before closing or leaving the project.

Disk files are rewritten in place, preserving their mode and owner.
Archive entries are rewritten with a safe zip rewrite that raw-copies all
other entries and keeps the archive comment and permissions, so the rest
of the apk is untouched. The HEX editor accepts files up to 16 MiB; bytes
travel over IPC as base64 to keep the JSON payload compact.

### Apk and smali

The Explorer lists `.apk` files of the project next to the unpacked
sections, and an apk found *inside* a section (`vendor/overlay/*.apk`)
opens the same way when clicked in the file list. An apk is a zip, so its contents are read straight from the
archive — no decoding to show a file list. Clicking a root `.dex` file
opens a **Load dex files** dialog with that dex checked, and the **Edit dex**
button in the Explorer toolbar opens the same dialog for the selected apk or
its decoded smali folder with every dex checked. Check only the dex files to
load, then press **Load selected**; the **Dex editor** shows tabs for the
chosen dex files. Already decoded dex files are reused, so edits survive a
second open.

The Dex editor takes over the window:

- **Dex tabs** along the top switch between the loaded dex files
  (`classes.dex`, `classes2.dex` and so on); a dot marks a dex with
  edited classes.
- **Classes sidebar** lists every class of the current dex and has three
  modes over the same input box:
  - **Classes** filters the class list by class name, package or path.
  - **Names** searches class and method names across the whole dex and
    shows matching `.class` and `.method` declarations; clicking a result
    opens the class (for a method, right on its declaration line).
  - **Code** searches every smali line (instructions, fields, strings)
    and shows the matches with line numbers; clicking a match opens the
    class at that line.
  Switching modes keeps the current query, and the names search is
  case-insensitive and ranks exact and prefix matches first.
- **Smali editor** has syntax highlighting, numbered lines, a find bar
  (`Ctrl+F`), `Ctrl+S` to save the class, and a **Jump to method** list
  that moves the caret to a `.method` declaration.
- Edits are kept per class in memory while moving between classes and
  dex tabs, with unsaved changes marked in the header and sidebar.
  **Save class** writes the smali file; **Build apk** saves any remaining
  dirty classes, runs APKEditor to rebuild the apk and replaces the
  original. While APKEditor runs, its build stages (framework, resource
  encoding, dex compilation, table refresh, writing and signing) drive a
  progress bar and percentage in the loading overlay. Saved-but-not-yet-built
  classes are marked as edited again from the on-disk smali baseline when
  the apk is reopened.

Decoding and assembling is done by [APKEditor] 1.4.9, not by a
disassembler written here. The jar is bundled with the app
(`tools/APKEditor.jar` → the resource dir), so editing smali works right
after installation. External dependencies are pinned in
`dependencies.json` (source repository, release URL and SHA-256); run
`node scripts/fetch-dependencies.mjs` to restore or verify them (add
`--force` to re-download), and `src-tauri/build.rs` refuses to build if
the jar is missing. The lookup order lets a newer jar replace the bundled
one without a rebuild:

| Where the jar is looked up | |
| --- | --- |
| `MAGICKITCHEN_APKEDITOR` | environment variable |
| `apkeditor.json` in the kitchen folder | written by the **Choose APKEditor.jar** button |
| `APKEditor.jar` in the resource dir | the bundled jar |
| `tools/APKEditor.jar` | when running from the sources |

The button appears in the tool setup dialog when no jar is found, so a
jar in an arbitrary place is a one-time pick rather than a permanent
export. `java` has to be on `PATH` — the jar is what needs the JRE, not
the app.

APKEditor is GPL-3.0, so distributing this app means distributing the jar
under the same terms; keeping it as a *resource* (a separate file next to
the binary) rather than linking it in keeps that obligation simple.

`resources.arsc` is the binary Android resource table and cannot be read
as text. Clicking `resources.arsc` inside an `.apk`, or opening a standalone
`.arsc` from a section or from the project-root source in the Explorer,
decodes the table on demand and opens a resource explorer over it:
packages, resource types and named entries. An apk decodes into
`<project>/.apk/<encoded apk path>/resources/resources.arsc.json`; a
standalone file uses
`<project>/.arsc/<encoded .arsc path>/resources/resources.arsc.json`.
Hidden work folders stay out of packed images.

Select an entry to inspect or edit its `value`/`values` JSON. The entry
name can be renamed — the same ID is updated in every configuration of the
type — **Add entry** creates a resource in the selected type with the next
free ID, and **Delete** removes the resource (and its flag) from all
configurations. **Save table** writes the working JSON. **Build apk**
rebuilds the apk for an apk table, and **Pack .arsc** rebuilds the
standalone file in place; both save pending edits first, show APKEditor
build stages and a progress strip in the editor footer, and replace the
target through a temporary file, so a failed build cannot leave a
half-written archive or table. **Reset table** extracts a fresh table from
the target if the working JSON was damaged, without touching other decoded
files. Entry IDs, type specs and the rest of the table structure stay
protected outside those explicit add/delete/rename operations, because
APKEditor requires them to rebuild the table. Apks are decoded in JSON
mode for exactly this reason: `Build apk` then rebuilds the table from the
edited JSON instead of discarding it. Table JSON is read and written
separately from the 4 MiB text editor, since real resource tables are
larger. Standalone `.arsc` files can be imported into the project root and
appear in the Explorer source list; one in a section packs back into that
section's image with the rest of the section.

The decoded tree goes to
`<project>/.apk/<relative apk path with / replaced by __>/` — always in the
project root, never next to the apk. Sections are packed as they are, so
a decode folder inside `vendor/` would end up in the image; the whole path
is encoded in the folder name because `vendor/app.apk` and
`system/app.apk` are different apks.
Each dex lands in `smali/<dex name without .dex>/` (`classes.dex` →
`smali/classes`), which is where the Explorer shows it as
`classes.dex (smali)`. Smali files stay
ordinary text files for the Explorer editor (line numbers, search, save
in place), while the Dex editor adds class navigation, code search and
rebuild on top. Change markers come from a baseline snapshot stored in
`<project>/.apk/.dex-baseline/`, taken after each decode and build.

XML entries of the apk — `AndroidManifest.xml` and `res/**/*.xml` — open
in the same text editor when clicked in the Explorer. They are binary
Android XML in the archive, so the first open decodes the apk in XML mode
into a separate working folder,
`<project>/.apk/<encoded apk path>.xml/`; json mode and XML mode use
different layouts, so they cannot share one directory. The XML folder
keeps raw dex under `dex/` (decoded with `-dex -no-cache`, no smali
disassembly) and text XML under `AndroidManifest.xml`,
`resources/package_N/res/...` with obfuscated names matched through
`path-map.json`, and `root/...` for entries outside resource packages.
Edits are saved in place and marked modified against a baseline in
`<project>/.apk/.xml-baseline/`; **Reset XML** restores only the current
entry from the apk and marks it clean without touching other XML edits.

**Build apk** in the Explorer toolbar (while an apk or its smali tree is
open) also applies XML edits. When XML entries were changed, it first
builds the JSON-mode working tree (smali and resource table) into an
intermediate apk, decodes that apk fresh in XML mode, overlays only the
modified XML files, and then builds the final apk in XML mode. Untouched
dex stays raw dex from the original apk, and XML edits remain overlaid on
later builds instead of being discarded after one rebuild. Build stages
from APKEditor update the bottom progress bar as they happen. The build
goes to a temporary file that only then replaces the archive, so a failed
build cannot leave a half-written apk behind; smali errors are shown as
APKEditor reported them, without the Java stack trace.

```bash
# The round-trip check needs a real apk and the jar. The apk is copied to
# a temporary folder first, so the original is never touched.
MAGICKITCHEN_APK_FIXTURE=~/apks/BTmono.apk \
MAGICKITCHEN_APKEDITOR=~/APKEditor.jar cargo test --test apk
```

### SELinux Checker

Tools → SELinux Checker validates the split-CIL policy of the unpacked
sections of the current project the same way Android `init` does. Pick the
partitions to inspect and press **Check**; the check runs off the UI
thread and reports progress:

- discovers `plat_sepolicy.cil`, `plat_pub_versioned.cil`, vendor/odm
  policy, mappings, context files, `*_seapp_contexts`,
  `mac_permissions.xml` and `precompiled_sepolicy` + `.sha256` sidecars;
- runs `secilc` with init's flags and CIL order (`-m -M true -G -N -c
  <ver>`); the optional strict mode reruns it without `-N` to report
  neverallow violations;
- validates `file_contexts`, `property_contexts`, `service_contexts`,
  `hwservice_contexts` and `vndservice_contexts` with `checkfc`, and
  `seapp_contexts` with `checkseapp`;
- flags stale/unpaired precompiled policy hashes.

The result window shows the status, an issues table (code, file:line,
message, fixable) and the expandable raw tool log. **Fix SELinux**
builds a preview plan first: unresolved or re-declared CIL forms are
commented out with `;FIXED; `, invalid context lines with
`# FIXED(invalid ctx) `, and stale `precompiled_sepolicy`/sidecars are
deleted. Macro bodies and neverallow/syntax/missing-mapping errors are not
auto-fixed. CRLF files keep their line endings and every text edit keeps
line numbers stable. Applying writes a per-partition backup under
`<project>/.selinux_backups/<timestamp>/<partition>/<relative path>` and
then re-checks automatically.

Settings (the Settings button in the checker window) persist in
`<kitchen>/selinux_checker.json`: strict neverallow, allowing edits to
`plat_sepolicy.cil`, the (currently informational) image-label check, and
the tool folder. If the folder is empty, `SELINUX_CHECKER_TOOLS` and then
`PATH` are used. Missing tools are reported as issues, never as a crash.

Out of scope in this version: legacy monolithic Android 8/9 policies
(reported as unsupported) and the file-label check inside images. The
standalone crate lives in `selinux_checker/` and has its own tests and
golden tool output under `selinux_checker/tests/fixtures/golden/`.

```bash
cd selinux_checker
SELINUX_CHECKER_TOOLS=/path/to/tools cargo test -- --test-threads=1
```

### Tests

```bash
cd src-tauri
cargo test --lib

# End-to-end check against a real section. Point MAGICKITCHEN_FIXTURE at a
# project folder that has, for the same name, a directory, an <name>.img
# and config/<name>_fs_config + config/<name>_file_contexts.
MAGICKITCHEN_FIXTURE=../Magic_dsfsdf cargo test --test roundtrip -- --test-threads=1
```


## Development

### Prerequisites

- [Rust](https://rustup.rs/)
- [Node.js](https://nodejs.org/) (v16+)
- [Tauri CLI](https://v2.tauri.app/start/prerequisites/)
- Java 11+ — for editing apk contents (smali, resource table, XML); the
  editor jar itself ships with the app (see *Apk and smali*)
- Tools for packing: `mkfs.ext4`, `debugfs`, `mkfs.erofs`; for Super: `lpdump`, `lpunpack`, `lpmake`

### Setup

```bash
# Install frontend dependencies
cd frontend
npm install
cd ..

# Verify or restore external tools (APKEditor.jar) from pinned releases
node scripts/fetch-dependencies.mjs

# Run development server
cargo tauri dev

# Build for production
cargo tauri build
```

### Project Structure

```
MagicKitchen/
├── src-tauri/           # Rust backend
│   ├── src/
│   │   ├── lib.rs       # Tauri app entry
│   │   ├── commands.rs  # Tauri commands
│   │   ├── error.rs     # Error handling
│   │   ├── formats/     # Image format parsers
│   │   ├── fs/          # Filesystem operations
│   │   ├── plugins.rs   # Plugin library, apply/restore
│   │   └── utils/       # Utilities
│   ├── resources/
│   │   └── plugins/     # Bundled self-describing plugin archives (*.zip)
│   ├── Cargo.toml
│   └── tauri.conf.json
├── selinux_checker/     # Standalone split-SELinux policy checker crate
├── frontend/            # Web frontend (Vite + vanilla JS)
│   ├── src/
│   │   ├── main.js      # App logic
│   │   └── styles.css   # AMOLED theme
│   ├── index.html
│   └── package.json
└── README.md
```

## Usage

1. **Create Project**: Click "New Project" in the sidebar
2. **Import Images**: Use "Import Images" button in Images view
3. **Unpack**: Click on an image, then "Unpack"
4. **Pack**: Edit the unpacked folder, then use the pack button next to it
   in the "Unpacked sections" list

## License

MIT

## Links

- [APKEditor](https://github.com/REAndroid/APKEditor) — disassembles and
  assembles the contents of an apk (dex, resources and XML)
