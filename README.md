# Glint

A lightweight, git-aware code editor built in Rust for **reviewing code**.

Glint is a single native binary (egui + OpenGL). It starts instantly, uses little memory, and puts
git front and centre: diffs, history, branch comparison, blame and review notes are the main views,
with a simple editor for the edits you make while reviewing.

## Features

**Reviewing**
- **Changes**: staged, unstaged and untracked files. Stage, unstage, discard and commit (with amend).
- **History**: browse `git log` for any revision or range, or only for the open file. Click a commit
  to see its message and changed files.
- **Compare**: review a branch the way a pull request shows it (`base...head`, from the merge base).
  Pick `(working tree)` as head to include your uncommitted work. A progress bar tracks viewed files.
- **Diff view**: unified or side-by-side, syntax highlighted, with intra-line change highlighting.
  You can ignore whitespace, change the context size (3/10/25/all) and jump between hunks and files.
- **Viewed** checkboxes. `Alt+V` marks the current file viewed and moves on to the next unviewed one.
- **Review comments**: click a line number in any diff to leave a note. Notes are listed in the
  Review panel, can be resolved, and can be copied or exported as Markdown to paste into a PR. They are
  stored in `.git/glint-review.json`, so they never appear as changes in the repo.
- **Blame**: per-line author, date and commit. Click a commit to open it in History.

**Editing**
- Syntax highlighting (via syntect) for most languages, line numbers, find (`Ctrl+F`).
- Gutter markers for lines added, modified or deleted relative to `HEAD`.
- Quick open (`Ctrl+P`) with fuzzy matching, and repository search (`Ctrl+Shift+F`, uses `git grep`).
- Reloads files and git state automatically when the window regains focus.

**Languages**: syntect's built-in grammars (PHP, JavaScript, HTML, CSS, JSON, SQL, Markdown, YAML,
Python, Rust, Go and more) plus bundled **Vue single-file components, TypeScript/TSX, SCSS, Sass and
Laravel Blade** (see `assets/syntaxes/`). Blade covers `{{ }}`, `{!! !!}`, `{{-- --}}`, `@php`,
`@verbatim` and the standard directives; only known directives are highlighted, so Vue/Alpine
`@click` and email addresses are left alone. Inside `.vue` files, `<script lang="ts">` and `<style lang="scss">` blocks
are highlighted with the right grammar. Diffs and blame highlight the whole file first and then show
individual lines, so a changed line inside `<script>` or `<?php … ?>` is coloured correctly even out
of context. The editor highlights incrementally: a keystroke in a 1,500-line Vue file takes about 7 ms.

**Files and search**: there's no persistent index to build or keep in sync. The file list is
`git ls-files` (tracked plus untracked, minus anything gitignored, so `vendor/` and `node_modules/`
are skipped). It's loaded on a background thread when a folder opens, so the window appears
immediately and the file tree and quick open become usable before `git status` finishes. It's
refreshed on `F5` or when the window regains focus. Quick open fuzzy-matches that in-memory list.
Repository search runs `git grep` in the background. There's no symbol index, so there's no
go-to-definition. Folders that aren't git repos are walked directly, skipping `node_modules`,
`target`, `dist`, `build` and dotfiles.

On first open, Glint refreshes git's stat cache in the background. A fresh clone or a repo touched by
another tool can otherwise make every `git status` slow; this brought VS Code's from 1.4 s to 74 ms.

### Performance

`glint --bench [FOLDER]` times the indexing steps on any repo. Release build, Linux, warm disk cache:

| Repo | Files | List files | Quick open (per keystroke) | `git status` | Full refresh | `git grep` |
|---|---|---|---|---|---|---|
| koel (Laravel + Vue), plus 165k ignored vendor/node_modules files | 3,224 | 8 ms | 0.1 ms | 10 ms | 22 ms | 26–33 ms |
| laravel/framework | 3,537 | 9 ms | 0.1 ms | 11 ms | 24 ms | 36–54 ms |
| VS Code | 22,448 | 66 ms | 0.4 ms | 73 ms | 155 ms | 0.25–0.31 s |
| Linux kernel | 97,399 | 138 ms | 0.9 ms | 210 ms | 398 ms | 0.7–0.84 s |

The full refresh runs on a background thread, so the UI never waits for it. Typing in a 9,000-line C
file takes about 13 ms per frame, of which 7 ms is re-highlighting. Files over 256 KB open without
highlighting.

Glint runs your installed `git` instead of linking libgit2. Diffs, rename detection,
`.gitattributes`, hooks and config therefore behave exactly as they do in your terminal.

## Keyboard shortcuts

| Keys | Action |
|---|---|
| `Ctrl+P` | Quick open file |
| `Ctrl+O` | Open folder |
| `Ctrl+S` / `Ctrl+W` | Save / close tab |
| `Ctrl+Tab` | Next tab |
| `Ctrl+F` | Find in file |
| `Ctrl+Shift+F` | Search repository |
| `F5` | Refresh git state |
| `Alt+↓` / `Alt+↑` | Next / previous file in the diff list |
| `Alt+N` / `Alt+P` | Next / previous hunk |
| `Alt+V` | Toggle viewed, go to next unviewed file |
| `Ctrl+Enter` | Commit (Changes panel) / save comment |
| `Ctrl` `+` / `-` | Zoom UI |
| click line number | Comment on a diff line |
| double-click line | Open the file at that line |

## Install

Requires `git` on your `PATH`.

### From source

```sh
# Rust toolchain: https://rustup.rs
cargo install --path .
glint            # opens the repo you're in, or shows a folder picker
glint ~/code/my-repo
glint --bench ~/code/my-repo   # time file listing, quick open, git status, grep, highlighting
```

On Linux you need the usual windowing dev packages to build:

```sh
sudo apt install build-essential pkg-config libxkbcommon-dev libgl1-mesa-dev \
  libwayland-dev libx11-dev libxcursor-dev libxrandr-dev libxi-dev
```

### Prebuilt binaries

Every push to `main` builds Linux, Windows and macOS binaries in GitHub Actions. Download them from
the workflow run's artifacts. Pushing a `v*` tag also attaches them to a GitHub release.

## Development

```sh
cargo run -- /path/to/repo   # debug build
cargo test                   # parser unit tests
cargo build --release        # optimised binary in target/release/glint
```

Layout:

| File | Purpose |
|---|---|
| `src/git.rs` | `git` CLI wrapper and output parsers (status, log, diff, blame, grep) |
| `src/app.rs` | App state, sidebar panels, tabs, dialogs, shortcuts |
| `src/diff_view.rs` | Unified/split diff rendering, hunk navigation, comment hooks |
| `src/editor.rs` | Editor tab: highlighting, gutter, find |
| `src/blame_view.rs` | Blame tab |
| `src/review.rs` | Review comments, persistence, Markdown export |
| `src/syntax.rs` | Grammar loading, incremental highlighter, per-line highlighting for diffs |
| `src/util.rs` | Colours, language detection, fuzzy matching, intra-line diff |
| `build.rs` | Precompiles all grammars into a binary dump (loading takes 8 ms instead of 1.7 s) |

Settings (theme, split/unified, font size, recent folders) are saved by eframe in the platform's
app-data directory.

## License

MIT
