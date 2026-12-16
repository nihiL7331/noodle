# Noodle

Noodle is a fast, lightweight terminal (TUI) client for **Moodle**, written in Rust with [Ratatui](https://ratatui.rs/) and [Tokio](https://tokio.rs/).

It lets you browse courses, weekly sections, PDFs, slides, folders, links, pages, announcements/forums, and assignments directly from your terminal — with instant startup from disk cache, inline Kitty graphics previews, local progress tracking, and local file attachments (such as Typst/LaTeX solutions with companion PDFs).

---

### Highlights

- **Smart course & week organization** — Courses are grouped by academic year and Winter/Summer semester (using both course titles and Moodle `startdate`/`enddate` metadata), keeping only the current semester open by default. Dated courses auto-open only the current week; undated courses start neatly collapsed.
- **Fast startup & background refresh** — Loads your last-known courses and sections immediately from `${XDG_CACHE_HOME:-~/.cache}/noodle/cache.json` and refreshes in the background.
- **Downloads & inline previews** — Downloads files on demand into a customizable structured folder (`<download_dir>/<course>/<section>/...`, or directly under a per-course directory if set) and opens them via `xdg-open`, renders images inline via the **Kitty graphics protocol** (with halfblock fallback), and previews text/code/Moodle Pages directly in-place.
- **Local study workflow** — Mark individual entries or whole weeks as done (`x`), and attach your own local files (e.g. `.typ` / `.tex` solutions) to any week (`a`) with `Tab` path completion, `$EDITOR` launch (`e`), and automatic/manual companion `.pdf` linking (`Enter` / `p` / `P`).
- **Forums, announcements & assignments** — Read-only discussion threads, assignment due dates/countdowns, submission & grading status, and downloadable attachments (shown only for courses that have them).
- **Working hyperlinks** — Hyperlinks inside descriptions, pages, forum posts, and assignments render cleanly as underlined accent text and open via `g` (or a `1`–`9` link picker when multiple links are present). Moodle links are authenticated automatically; file links are marked separately in the picker, can be opened with `Enter` or downloaded with `d`, and support marking (`Space`) or downloading all files (`D`).
- **Customizable appearance** — 10 classic terminal themes (`Catppuccin Mocha`, `Tokyo Night`, `Gruvbox Dark`, `Nord`, `Dracula`, `Rosé Pine`, `Kanagawa`, `One Dark`, `Everforest`, `Solarized Dark`) with a live-preview picker on first open, per-course theme overrides, and a customizable download directory inside the `t` settings menu.
- **Offline demo & image preview** — Explore the full interface without logging in (`noodle --fake`), or test terminal image rendering with `noodle preview <image>`.

---

## Prerequisites

- **Rust 1.85+** (`cargo` / `rustc`, Rust 2024 edition)
- **An interactive terminal** — [Kitty](https://sw.kovidgoyal.net/kitty/) (or another Kitty graphics protocol terminal) is recommended for inline image previews.
- **Optional (recommended):**
  - `xdg-open` — Opens downloaded PDFs/files and web links in your default applications.
  - `$VISUAL` or `$EDITOR` — Opens local `.typ` / `.tex` / text files directly from Noodle.

---

## Setup

### 1. Build and install

```sh
cargo install --locked --path .
```

Make sure `~/.cargo/bin` (or `$CARGO_HOME/bin`) is on your `PATH`.

### 2. Try the offline demo (optional)

```sh
noodle --fake
```

### 3. Sign in to Moodle

Noodle uses the Moodle Mobile Web Services API (`webservice/rest/server.php`), supporting seamless **browser SSO** (Microsoft/Shibboleth/CAS via `admin/tool/mobile/launch.php` with automatic `noodle://` callback) as well as **username/password** (`login/token.php`):

```sh
# Seamless SSO login (registers the noodle:// desktop handler, opens your browser, and finishes automatically)
noodle auth skos.ii.uni.wroc.pl

# Manual fallback (if you prefer pasting the moodlemobile://token=... URL or raw wstoken)
noodle auth skos.ii.uni.wroc.pl --manual

# Username/password fallback for non-SSO Moodle instances (auto-detected when Moodle uses app login)
noodle auth moodle.example.edu --password

# Verify saved session
noodle status --verify

# Remove saved session
noodle logout
```

You can also just run `noodle` directly — if you aren't signed in yet, it starts the sign-in flow automatically and opens the TUI as soon as you authenticate.

### 4. Launch Noodle

```sh
noodle
```

---

## Using Noodle

### Courses sidebar

| Key / Input | Action |
| --- | --- |
| `↑` / `↓` or `k` / `j` | Move through semester groups and courses (`↑` from top focuses search bar) |
| `/` or click search bar | Search courses across all semesters/years (`Enter` selects first match, `Esc` clears) |
| `Enter` / `Space` (on semester) | Expand or collapse semester group |
| `Enter` / `→` / `l` (on course) | Focus course content pane |
| `z` / `Z` | Collapse / expand all semester groups |
| `H` | Toggle showing archived (hidden) Moodle courses |
| `u` | Show upcoming assignment deadlines across courses |
| `r` | Force refresh courses and active course |
| `t` | Open appearance, app download directory, and per-course directory settings |
| `?` | Show keybindings help overlay |
| `q` | Quit Noodle |

### Course outline & views

| Key / Input | Action |
| --- | --- |
| `↑` / `↓` or `k` / `j` | Move selection or scroll |
| `Enter` / `→` / `l` | Open file / link / page / folder / forum / assignment, or fold/unfold section (description-only sections open directly) |
| `Space` | Fold / unfold current section |
| `z` / `Z` | Collapse / expand all sections in current course |
| `i` (on section header) | Open section description reader |
| `g` | Open hyperlink(s) / manage file links in current description, page, post, or assignment (picker: `Enter` open, `d` download, `Space` mark, `a` all files, `D` download all; files are marked `[FILE]`) |
| `x` | Mark / unmark entry or entire week as done (saved locally) |
| `m` | Set weekly marks (`earned/max`, e.g. `8/10`) and auto-calculate running course total |
| `d` / `D` | Download selected file, folder, or entire week (`D` downloads all files in a folder/assignment) |
| `o` | Open file or activity URL externally via `xdg-open` |
| `a` | Attach a local file (e.g. `.typ` / `.tex`) to the current week (`Tab` autocompletes paths) |
| `c` (on local `.typ`/`.tex`) | Compile with `typst compile` / `pdflatex` and auto-link the resulting `.pdf` |
| `e` (on local file) | Edit file in `$VISUAL` / `$EDITOR` (auto-links sibling `.pdf` on return) |
| `v` (on local `.typ`/`.tex`) | Preview source file inline |
| `p` / `P` (on local file) | Open (or link) companion `.pdf` / manually change or unlink companion `.pdf` |
| `Delete` / `Backspace` | Remove a local file link from Noodle (does not delete the file on disk) |
| `Esc` / `←` / `h` | Step back one view or return to Courses sidebar |
| Mouse click / scroll | Select, fold/open, scroll panes, or click the Courses search bar |

---

## Configuration & Data Locations

Noodle follows the XDG Base Directory specification:

- **Config & themes:** `${XDG_CONFIG_HOME:-~/.config}/noodle/config.json`
- **Session token (`0600`):** `${XDG_DATA_HOME:-~/.local/share}/noodle/session.json`
- **Local done markers & attached files:** `${XDG_DATA_HOME:-~/.local/share}/noodle/state.json`
- **Disk cache:** `${XDG_CACHE_HOME:-~/.cache}/noodle/cache.json`
- **Default downloads:** `${XDG_DOWNLOAD_DIR:-~/Downloads}/noodle`

You can customize the app-wide download directory from the CLI or inside the `t` settings menu. If the app-wide directory is used, each course gets its own subdirectory (`<download_dir>/<course>/...`). You can also set a directory for a single course; that directory is used directly as the course folder instead of creating a subdirectory:

```sh
# App-wide default (courses get subdirectories)
noodle config download-dir ~/Studies/moodle
noodle config download-dir --reset

# Per-course override (used directly, no extra course subdirectory)
noodle config course-dir AiSD ~/Studies/AiSD
noodle config course-dir 123 ~/Studies/Algorithms
noodle config course-dir AiSD --reset
```

Per-course directories can also be set from the `t` settings menu for the active course.

---

## Development

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```
