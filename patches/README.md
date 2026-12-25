# Native Patch Manager

Build Zed from this checkout and run **patch manager: open** from the Command
Palette. The page opens as a Workspace tab. It uses the current local worktree;
**Source Checkout…** selects another local checkout containing this registry.

Search and filter the registry, open **Details**, and use **Validate** or
**View Diff** before changing source. Diff previews use Zed's existing
`MultiDiffView` and read-only buffers backed by temporary before/after snapshots.
The snapshots live until the diff tab closes.

**Register Patch** opens a native form with a local `.patch` picker, ID, name,
description, category and optional activation. Validation checks metadata, text
patch format, allowed paths and compatibility with the checkout. Registration
copies the patch into this directory and atomically updates `manifest.json`.
Registration and Enable never apply source changes. This registry manages local
patches; it has no remote catalog or upstream update provider.

**Enabled** means eligible to apply. **Applied** means Git detects the complete
patch in the source checkout. Neither means the running editor contains that
change. Apply and Revert require confirmation, saved buffers, and a subsequent
build and restart. A rebuild requirement is retained after Revert as well.
Runtime build provenance is unverified; the manager does not claim runtime
activation or run builds automatically. Conflicts disable source operations.
Removing a registration requires confirmation and retains both source changes
and the patch file, allowing it to be registered again. It also allows cleaning
up registrations whose patch files are missing or invalid.

The page refreshes when opened, refocused, after an operation, and with
**Refresh** / **Validate**. CLI operations use the same service and manifest.
Operations run on GPUI's background executor; Git and filesystem work are not
performed in rendering or UI event handlers. The service serializes operations
across processes with a Git-directory lock and persists manifests atomically.

## CLI

```sh
cargo run -p patch_manager --bin zed-patch -- . list
cargo run -p patch_manager --bin zed-patch -- . validate
cargo run -p patch_manager --bin zed-patch -- . enable diagnostic-copy-with-code
cargo run -p patch_manager --bin zed-patch -- . apply diagnostic-copy-with-code --confirm-source-change
cargo run -p patch_manager --bin zed-patch -- . revert diagnostic-copy-with-code --confirm-source-change
cargo run -p patch_manager --bin zed-patch -- . disable diagnostic-copy-with-code
cargo run -p patch_manager --bin zed-patch -- . remove diagnostic-copy-with-code --confirm-source-change
cargo run -p patch_manager --bin zed-patch -- . register /path/example.patch /path/metadata.json
cargo run -p patch_manager --bin zed-patch -- . regenerate diagnostic-copy-with-code --base <upstream-commit>
```

Registration metadata uses the same `Patch` schema as the manifest. `source`,
`sha256`, `enabled`, and `rebuild_required` are optional; registration generates
source and hash and resets the rebuild marker. For example:

```json
{
  "id": "example",
  "name": "Example patch",
  "description": "Describe the source change",
  "category": "Other"
}
```

Source patches are limited to UTF-8 text, 10 MiB, and safe checkout-relative
paths. Git metadata, the registry, symlinks, submodules and binary patches are
excluded. A stored SHA-256 detects changed patch content. Apply never uses
`--reject`, `--3way`, reset, checkout or stash. External editors and Git commands
do not honor this service's lock; Git rechecks application against current disk
contents and refuses conflicts. Save and review the checkout before applying.

## Regenerating patches

A registration may record a `base` Git revision. The patch is then expected to
equal `git diff <base>` of its files in the current checkout, so source edits
made after registration can be captured without hand-writing a new `.patch`:

```sh
cargo run -p patch_manager --bin zed-patch -- . regenerate native-background-settings --base <upstream-commit>
cargo run -p patch_manager --bin zed-patch -- . regenerate native-background-settings --add crates/editor/src/element.rs
```

In a checkout that already has the patches in `main`, `git diff main` is empty,
so use the upstream commit that was merged last as the base, and regenerate with
the new commit after merging upstream again.

`--base` is stored for later runs; `--add` includes files the patch did not
touch before. Regeneration never changes source files: the new patch must
reverse-apply to the checkout, and new files must be tracked with `git add`.
`Cargo.lock` is left out because it collects changes from every patch and
Cargo rewrites it on the next build. Files changed by another registered patch
are refused, since one diff cannot attribute them to the right patch.

A patch with a base that is applied or conflicting is compared with the
checkout on every validation. When they differ it is reported as **Outdated**
in the page (with an **Outdated** filter and a **Regenerate Patch** button)
and `zed-patch validate` fails, so a stale registry is noticed before it is
shared.

## Core integration

`patch_manager` owns manifest management, validation, state inference, snapshots
and Git operations. Its `zed-patch` binary and the native page share this API.
The page is initialized with `extensions_ui` and reuses Workspace actions/items,
GPUI controls, theme tokens and UI input fields. Registration is a separate UI
module. No extension runtime changes, browser, WebView or server are involved.

The former `wayland-ime-preedit-cursor` patch is no longer registered. Its fix is
part of GPUI, which moved to https://github.com/zed-industries/gpui, so its files
no longer exist in this checkout.

## Verification

```sh
cargo test -p patch_manager
cargo test -p extensions_ui patch_manager_tab_opens_reuses_closes_and_reopens
cargo check -p extensions_ui --tests
```

Service tests use isolated Git repositories, including a complete validate,
preview, revert and reapply cycle for the built-in patch. The GPUI test covers
action dispatch, tab reuse, closure, reopening and an unavailable-checkout error.
Validation completed: fifteen service tests, the GPUI tab lifecycle test, CLI operation flows, UI compilation checks,
service Clippy checks, and formatting checks passed.

Interactive verification is still needed for platform file pickers, light/dark
appearance, narrow windows, font scaling, confirmation dialogs and live Wayland
IME input.

## Copy Diagnostic with Code

The `diagnostic-copy-with-code` patch changes the **Copy Diagnostic** button in
hover popovers, inline diagnostic blocks and the diagnostics panel. Instead of
the message alone it copies, ready to paste into an issue or a chat:

````text
error: mismatched types (rustc E0308)
--> src/main.rs:2:18

```rust
2 |     let x: u32 = "a";
```
````

The block contains the lines the diagnostic covers (at most 30, with a note
for the rest). The code fence grows when the code itself contains backticks.
Diagnostics without a buffer fall back to the message alone.

## Background settings

Run **background: open settings** to open the Background page. It is grouped as:

- **Image** — **Show Background**, **Image File** (PNG, JPEG, or WebP),
  **Remove Image**, and **Preview**, which renders a real Editor with the same
  image cache and settings. Choosing an image turns the background on;
  removing it turns it off.
- **Coverage** — **Apply Background To** (see below).
- **Image Adjustments** — Fit, Position, Image Opacity, Blur and Darken.
- **Readability** — Theme Tint, Gutter & Tab Opacity and AI Message Opacity.
- **Reset** — restores every background setting to its default.

Sliders have numeric inputs for precise values. Settings are saved to the
user's settings file automatically.

The `native-background-settings` registration tracks the source patch separately
from the runtime Show Background switch. Reverting or applying source requires
a rebuild and restart; changing background settings does not.

**Update Patch** accepts a replacement local `.patch` for a compatible, unapplied
registration. Revert the old version before updating. The replacement is checked
against the checkout, hashed, and persisted without applying source changes.
The CLI equivalent is `zed-patch <checkout> update <id> <replacement.patch>`.

Background range is controlled by **Apply Background To**:

- **Window** uses one continuous image across the Zed client area.
- **Editor** shows the image only behind editors.
- **Custom** expands switches for Editor, Side Panels (Files/Git/Outline),
  AI Assistant, Terminal, and Window Bars (title/tab/toolbar/status) directly
  beneath the selector.

Custom selections are retained when switching modes. Areas that are not selected
keep their theme backgrounds. Images are rendered once at the window root;
selected regions reveal that same image rather than independently scaling copies.
Menus, selection highlights, and semantic backgrounds keep their theme colors.
