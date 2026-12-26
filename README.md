# Astro Files 3.0.5

An extremely fast, clean alternative file manager for Linux Mint.
Native Rust desktop app (egui) — not a web page, no Electron, one small binary.

Normal, familiar layout like Mint's Nemo / Windows Explorer — sidebar,
toolbar, breadcrumbs, search, list/grid, right-click menus, status bar —
with a subtle deep-space dark theme (darker neutral greys, silver accent,
faint white stars in the sidebar only — no blue, no purple) and a clean
grey light theme if you prefer.
Small icon toolbar with tooltips — no big labeled buttons, no clutter text.

![Astro Files](screenshot-astro-v2.4.png)

## Install on Mint (easiest)

1. Download `astro-files_3.0.5_amd64.deb`
2. Double-click it and click **Install** (or: `sudo apt install ./astro-files_3.0.5_amd64.deb`)
3. Open **Astro Files** from your application menu.

Alternative (no sudo): unzip `astro-files.zip`, then run `./install.sh`.
It installs the binary, menu entry, and icon into your home folder.

Runtime libraries (normally already on Mint):
`libxkbcommon-x11-0 libxcb-xkb1 libgl1 libx11-6 libc6`
If needed: `sudo apt install libxkbcommon-x11-0 libxcb-xkb1 libgl1 libx11-6`

The binary was built on Ubuntu 24.04, so it runs on current/newest Mint
releases (glibc 2.39+). On much older Mint versions, build from source:
install Rust from https://rustup.rs, then `cargo build --release`.

## What's new in 3.0.5

- Pendrives/SD cards that Mint has not mounted yet now show in the
  sidebar Devices section (e.g. "58.6 GB exfat"); click mounts and
  opens them, ⏏ ejects mounted ones. Sidebar refreshes automatically
  when a device is inserted or removed.
- Copying/moving to a USB pendrive is faster: sequential writes on
  exFAT/VFAT instead of parallel thrash, and one filesystem flush
  instead of fsync-per-file on cross-device move (measured ~3.5x on
  500 small files to Tasvir's pendrive).
- Copy/move/compress/extract speed and time-left are now stable:
  3-second rolling average blended with the overall rate, per-file
  overhead for many small files, "Calculating…" for the first second
  instead of wild jumps (10s → 100h).

## What's new in 3.0.4

- Bug-fix only release: trash partial-failure/undo, bulk-rename rollback
  data loss, archive symlink/wildcard/split-archive handling, git
  fsmonitor code execution, breadcrumb clipping, hover vs selection,
  list alignment, status-bar clutter, cut clipboard, search name: queries.
- 182 tests.

## What's new in 3.0.0

- Darker neutral-grey dark theme (silver accent, no blue/purple) and a
  cleaner grey light theme; both WCAG-checked.
- Short normal right-click menus; Compress submenu (ZIP / 7Z / TAR / TAR.GZ / TAR.XZ / TAR.ZST / TAR.BZ2).
- Search centred in the toolbar (~340px, no layout shift).
- Network + Connect to Server in the sidebar (SMB/SFTP/FTP/WebDAV via GVfs).
- Preview is a right-side drawer (Space toggles); Quick Look removed.
- Natural sort (file2 before file10).
- Single instance: opening Astro Files again opens a tab in the
  running window instead of a second window.

## What's new in 2.5.11

- Many tabs shrink further instead of pushing + off-screen; search
  clear slot no longer shifts toolbar icons.

## What's new in 2.5.10

- Crash fixes: crafted clipboard/CLI percent-escapes, non-UTF8 path
  arguments, absurd archive dates, early-boot focus.
- Toast Undo now undoes only its own operation, once.
- Dual pane: clicking main pane makes it active; pane 2 refreshes
  after operations.

## What's new in 2.5.9

- Test fixture isolation fix (parallel tests no longer collide).

## What's new in 2.5.8

- Corrupt/empty session file can no longer crash startup.

## What's new in 2.5.7

- Help dialog lists reopen-closed-tab.

## What's new in 2.5.6

- A second paste while a copy is running now waits politely instead
  of clobbering the progress UI.

## What's new in 2.5.5

- Search results in grid view show the parent folder under each name.

## What's new in 2.5.4

- Reopen closed tab (Ctrl+Shift+T).
- Dialog footers: Cancel left, primary right (Rename/New folder/file).
- Plain-English errors (no raw "os error 13").

## What's new in 2.5.3

- **Open with…** in the file menu: apps for that file type.
- **Empty Trash** from the Trash background menu (with confirm).
- Sidebar right-click: Open / Open in new tab / Copy path.

## What's new in 2.5.2

- **Dual pane safety**: Copy/Move to other pane uses exactly the
  selected files (system clipboard can no longer substitute others).
- Copy engine: current-file updates throttled (less lock contention
  on many small files); deterministic sort tie-breaks.
- Sidebar highlights the place you are inside; full path on hover.
- Preview pane scrolls; settings menu caps height on small windows;
  button radius unified.

## What's new in 2.5.1

- **Undo where you need it**: toasts for trash/move/copy show an Undo
  button; copy-paste is undoable; redo stack no longer resurrects
  stale actions; error toasts stay readable longer.
- **Rename selects the name** (not the extension), dialog fields
  focus once so Tab works.
- **Tab right-click menu**: Pin/Unpin, Close, Close other tabs;
  close × only on active/hovered tab.
- **Settings menu**: aligned check column, no blue-block rows.
- **Drag files in** from Nemo/desktop to copy them here.
- Deep breadcrumb paths collapse the middle; empty states show only
  relevant buttons; status path truncates from the left.
- 118 tests.

## What's new in 2.5.0

- **Grid view rebuilt**: borderless cells like Explorer/Nemo (fill only on
  hover, ring when selected), names wrap over two lines instead of
  truncating, calm painted document icons instead of big emoji blocks.
- **Sidebar fixed**: a folder appears once (no more Documents three
  times), sections scroll, disk meter pinned below, Trash row aligned.
- **Every dialog is movable** and Esc closes it; global shortcuts no
  longer leak through dialogs.
- **Right-click empty space** in any folder: New folder / Paste / etc.
  Clicking empty space clears the selection.
- **Drag-drop pastes the dropped files** (a stale clipboard can no
  longer win), conflict check catches broken symlinks.
- **Quick Look works with the preview pane hidden**; audio metadata
  loads for MP3/FLAC/OGG/M4A; video/audio/PDF thumbnails in list+grid.
- **Search**: fixed-width box (toolbar never jumps), honest
  "First 200 results in Home" status, filter tooltip, content search
  really cancels on Esc.
- **Keyboard**: grid arrows move by row/column, first arrow selects
  first/last item. Light-theme contrast fixed (WCAG-checked values).
- **Faster**: search index query is allocation-free, list view builds
  no per-frame rows vector, Quick Look caches archive listings.
- 117 tests.

## What's new in 2.4.4

- Compact grid truly compact: badge, name and size shrink inside the cell.
- Toolbar aligned on one centreline, duplicate icons removed.

## What's new in 2.4.3

- **Tabs rebuilt (Nemo/Explorer style)**: equal-width tabs attached to the
  toolbar, every tab a visible container, active tab merges with the
  toolbar, close × and + aligned on one row.
- **Search box**: placeholder is just "Search".
- **Full light theme**: clean blue-grey light UI (dark theme unchanged).
- **Compact rows**: name, size and badge shrink together and fit the row.
- **Settings menu redesigned**: clean sections, full-width toggle rows.
- **No instruction clutter**: shortcut text removed from menus.

## What's new in 2.4.2

- **File-already-exists dialog redesigned**: clean dark dialog, draggable
  by its title bar, clear Replace / Keep both / Skip / Cancel buttons
  (Enter = Keep both, Esc = Cancel).
- **Tab bar fixed**: tabs, close × and + button share one centred row,
  nothing clipped; active tab has a subtle accent underline.
- **Copy finishes fast**: hash-verify no longer blocks the progress box
  (it re-read every byte at 100%). Size-check during copy stays; optional
  background verify in Settings → "Verify copies in background".

## What's new in 2.4.1

- **UI/UX mastery pass**: deep-space blue-grey neutrals with one
  starlight-blue accent (no purple, no green-everywhere), tighter
  traditional density (40px rows, 38px tabs, 50px toolbar, 220px
  sidebar), consistent 6/8/12 radius family, selected-row accent edge,
  status-bar clutter removed, progress popup slides in smoothly
  (220ms ease-out) as a pure overlay.

## What's new in 2.3.0

- **Content search + filters** in the search box: `ext:pdf`,
  `size:>10mb`, `date:>2026-01-01`, `type:image`, `content:word`
  (recursive under current folder, name + text content).
- **SVG + video thumbnails, audio preview** (cover art + tags/duration)
  via rsvg-convert / ffmpeg when installed, graceful fallback otherwise.
- **7z / RAR / ISO archives** browse + extract via 7z/bsdtar when
  installed (`sudo apt install p7zip-full librsvg2-bin ffmpeg`).
- **Copy verify**: optional background hash-verify (Settings, off by default since 2.4.2); mismatches reported.
  Resume planning module included (complete vs needs-copy detection).
- **Columns (Miller) view** toggle in settings; **GVfs/network mounts**
  (SMB/SFTP/phone) merged into the sidebar.

## What's new in 2.2.0

- **Ctrl+C / Ctrl+X / Ctrl+V / Ctrl+A fixed.** Any focused widget used to
  block file shortcuts, and egui Copy/Cut/Paste events were not handled.
  Shortcuts now work whenever the file list is in use; only a real text
  field (search, address bar, dialogs) keeps them for text editing.
  Nemo clipboard interop is unchanged.
- **Copy/move progress popup.** A small overlay card (bottom-right, like
  Nemo) shows percent, progress bar, files done/total, size done/total,
  speed, time remaining, current file, and Pause/Resume + Cancel. It is
  an overlay and can never resize or shift the layout.

## What's new in 2.1.1

- Fixed the copy/paste layout collapse: the toolbar panel grew every frame while the progress bar showed, eating the sidebar and file list. Chrome panels now have pinned heights and the progress bar is paint-only, so the layout can never collapse during an operation.

## What's new in 2.1.0

- **Visibly redesigned UI** — layered deep-space slate theme (dark, not
  purple), teal-mint accent, pill tabs, taller rows with bigger file
  badges, icon-chip sidebar with Favorites + Recent sections, polished
  address bar. Traditional Nemo/Explorer layout, small icon buttons,
  no clutter.
- **Duplicate finder** — background size+SHA256 scan of the current
  folder, wasted-space total, pre-checked extra copies, move to Trash
  (undoable).
- **Batch image resize/convert** — selected images, max dimension,
  PNG/JPEG/WebP/BMP, originals kept.
- **Checksum verify** — SHA256 + MD5 with copy buttons and paste-to-compare.
- **Recent files + Favorites** pinned in the sidebar (persisted in
  `~/.config/astro-files/`).
- **Split / join large files** — `.part001`… parts + manifest with
  SHA256; join verifies integrity.
- **Secure delete** — overwrite (zeros + random) then delete, with an
  honest SSD wear-leveling note.
- **Folder sizes always visible** — computed in background, cached,
  never freezes the UI.
- **Open in VS Code** (context menu / Ctrl+Shift+O) and terminal
  (Ctrl+`).
- **PDF first-page preview** via `pdftoppm`/`mutool` when installed
  (`sudo apt install poppler-utils`), graceful fallback otherwise.
- **Undo history panel** (Ctrl+Shift+H) — see every action, undo/redo
  from the panel.

## What's new in 2.0.0

- **Fast copy engine** — parallel small-file copying, reflink
  (`FICLONE`/`copy_file_range`) for large files where the filesystem
  supports it, progress with speed/ETA, pause/cancel, and instant
  same-filesystem cut/paste (rename). Overwrite offers
  Replace / Skip / Keep both.
- **Extremely fast search** — a background name index of your home folder
  (cached in `~/.cache/astro-files/`, refreshed incrementally) answers
  as-you-type with parent paths and "open containing folder"; recursive
  search remains as fallback.
- **Archives as folders** — browse inside ZIP and tar/tar.gz, extract all
  or open a single file; create ZIP from a selection. Path-traversal
  entries are rejected.
- **Dual pane** (F3), **bulk rename** with pattern preview
  (`{name}-{n:03}`), **redo** (Ctrl+Y / Ctrl+Shift+Z), **Space preview drawer**
  overlay, **command palette** (Ctrl+P), **grouping** by type/date,
  **colour tags**, **pinned tabs + saved session**, **Git status dots**
  in repositories, **folder sizes on demand + disk-usage view**,
  **Trash restore**, **GTK bookmarks and mounts** in the sidebar,
  **default-file-manager toggle**, and a **built-in speed test**
  (`--benchmark`: 20k scan + 10k small-file copy + search index/query).
- **WebP thumbnails/preview** added (PNG/JPEG/GIF/BMP/WebP).
- **Cleaner, smoother UI** — refined spacing/typography and hover/selected
  states, aligned address bar, small icon toolbar, dark charcoal/navy
  (not purple) with subtle stars, no clutter text.
- Undo now also covers Trash (restores the items) and bulk rename.

## What's new in 1.2.0

- **Renamed to Astro Files** (was FastMint Files). Settings now live in
  `~/.config/astro-files/`; old FastMint settings are read on first run.
- **Auto-refresh** — the current folder is checked every ~1.5 seconds on a
  background thread (cheap name fingerprint, no UI freeze). New downloads,
  deletions, and renames appear automatically, preserving your selection,
  scroll position, sort, and filter. It also refreshes when the window
  regains focus, and never interrupts a rename dialog or a drag.

## What's new in 1.1.1

- **Dark, not purple** — charcoal/navy-black theme with a starlight-blue accent.
- **Aligned address bar** — breadcrumb text perfectly centered in its box,
  every toolbar control the same height.
- **Small icons only** — new folder/file, paste, terminal, hidden files,
  list/grid, preview and settings are small toolbar icons with tooltips.
- **No clutter** — sidebar branding and shortcut hint text removed.

## What's new in 1.1.0

- **Cleaner, smoother UI** — traditional file-manager layout, refined
  spacing/typography, rounded corners, hover/selected states, subtle
  deep-space dark theme + light theme, comfortable/compact density.
- **Tabs** — Ctrl+T new tab, Ctrl+W close, Ctrl+Tab switch.
- **Preview pane** (Ctrl+P) — image and text preview with file details,
  loaded asynchronously so browsing never stalls.
- **Real image thumbnails** in list and grid (PNG/JPEG/GIF/BMP),
  decoded in the background, only for visible items, cached.
- **Drag and drop** — drag files onto folders, sidebar places, breadcrumbs,
  or Trash. Hold Ctrl to copy instead of move.
- **Copy/paste with Nemo** — files copied in Astro can be pasted in
  Nemo and vice versa (uses the standard GNOME clipboard format via
  `xclip`/`wl-copy` when available; internal clipboard always works).
- **Toasts + progress** — small confirmations for copy/paste/trash/rename,
  progress bar for large copies; file operations run in the background.
- **Undo** (Ctrl+Z) for rename, move, and create.
- **Auto-refresh** — new files (e.g. downloads) appear automatically
  within ~1.5 seconds; no manual refresh or reopen needed.
- **Type-to-jump** — start typing a file name to jump to it.
- **Settings that persist** — theme, density, list/grid, hidden files,
  folders-first, preview, and sort order are remembered in
  `~/.config/astro-files/settings.txt`.
- **Faster sorting** — names are lowercased once during the scan instead of
  on every comparison; sorting 20,100 shuffled files dropped from
  ~24–47 ms to ~10 ms in testing. Selection stats and row text are cached,
  so large folders stay smooth.
- Empty-folder / no-results states, disk-usage indicator in the sidebar,
  better properties dialog, grouped right-click menus with shortcut labels,
  app icon in menu/window/taskbar.

## Features

- Sidebar: Home, Desktop, Documents, Downloads, Pictures, Music, Videos,
  Root, Trash, plus home-disk free space
- List and grid views, both virtualized (only visible rows are drawn)
- Sort by name / size / modified / type, folders-first option
- Instant filter (Ctrl+F); press Enter for recursive search of all
  subfolders (streamed results, Esc to cancel, 100,000-result cap)
- Breadcrumb navigation + editable path bar (Ctrl+L, supports `~`)
- Back / forward / up / refresh, tabs
- Copy / cut / paste, rename (F2), move to Trash (Delete),
  permanent delete with confirmation (Shift+Delete)
- New folder / new file, multi-select (Ctrl/Shift click, Ctrl+A)
- Hidden files toggle (Ctrl+H), properties, open terminal here, copy path
- Status bar shows item count, selection size, and scan time in ms

## Keyboard shortcuts

| Key | Action |
|---|---|
| Ctrl+L | Edit path |
| Ctrl+F | Filter · Enter = recursive search |
| Ctrl+T / Ctrl+W / Ctrl+Tab | New tab / close tab / next tab |
| Ctrl+P | Command palette |
| Ctrl+Shift+V | Toggle preview pane |
| Space | Quick Look |
| F3 | Dual pane |
| Ctrl+H | Show / hide hidden files |
| Ctrl+C / X / V | Copy / cut / paste |
| Ctrl+Z | Undo rename / move / create |
| Ctrl+A | Select all |
| Ctrl+Shift+N | New folder |
| F2 | Rename |
| Delete / Shift+Delete | Trash / delete permanently |
| Enter or double-click | Open |
| Backspace, Alt+Left/Right | Up, back, forward |
| F5 or Ctrl+R | Refresh |
| Esc | Cancel search / clear filter / deselect |
| Up/Down, PgUp/PgDn, Home/End | Move selection |
| Type letters | Jump to file by name |
| F1 or ? | Shortcut help |

## Command line

```
astro-files [OPTIONS] [PATH]
  -h, --help            Show help
  -V, --version         Show version
  --benchmark [DIR]     Speed test: 20k scan + 10k copy + search (plus scan DIR)
  --grid                Start in grid view
  --light               Start with the light theme
  --compact             Start with compact rows
  --no-preview          Start with the preview pane hidden
  --screenshot <FILE>   Render once, save a PPM screenshot, exit
```

Benchmark example (20,100 files, shuffled names, warm cache):
`items=20100 scan_ms≈71 sort_ms≈10 total_ms≈81`

## Limitations (honest list)

- Some previews use external tools when installed: PDF first page
  (poppler-utils), SVG (librsvg2-bin), video/audio (ffmpeg),
  7z/RAR/ISO archives (p7zip-full). Without them those files show a
  clean badge instead. Recommended: `sudo apt install poppler-utils
  librsvg2-bin ffmpeg p7zip-full`.
- Content search reads up to 2 MiB per file and skips binaries.
  The home index skips caches and a few heavy folders.
- Archives are browsable/extractable, not editable in place.
- Copy/paste interop with Nemo is native on X11; on Wayland it uses
  `wl-copy` when present.
- Undo covers rename/move/create/bulk-rename/trash, not permanent
  or secure delete.

## Build from source

```
cargo build --release
./target/release/astro-files
cargo test
```

Source: `src/main.rs` (UI) + `src/engine.rs` (copy engine) +
`src/search_index.rs` (fast search) + `src/archive.rs` (archives) +
`src/extras.rs` (bulk rename, Git, tags, session, Trash, bookmarks) +
`src/tools.rs`, `src/media.rs`, `src/media2.rs`, `src/content_search.rs`,
`src/verify.rs`, `src/clipboard_x11.rs`.
Icon in `assets/`. Every file needed to build and run is in this repo.
