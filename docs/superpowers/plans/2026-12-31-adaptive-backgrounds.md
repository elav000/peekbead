# Adaptive Art Mode Backgrounds Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Give flat album covers a soft backdrop without changing the blur that works well on detailed covers.

**Architecture:** Analyze a small thumbnail at slide preparation in each client using the same thresholds and test cases. Preserve each existing blur path as the default and compose the original cover over either backdrop.

**Tech Stack:** Rust image, Slint, JavaScript Canvas, Node tests.

**Spec:** [Approved design](../specs/2026-12-31-adaptive-backgrounds-design.md)

## Global Constraints

800 × 480 Pi 4, both pinned and slideshow; original cover, two-second fade and hardware brightness unchanged. No new dependencies or per-frame analysis.

## Review Focus

- Detailed grayscale photos must retain blur.
- Near-black compression noise must not create a false tint.
- A real small accent must tint the glow, not neutral lettering.
- White sleeves must not cause a bright flash.
- The gradient must be visible beyond the centered sleeve, even on resize.

---

### Task 1: Native background selection

**Files:** `native/src/cover.rs` including inline tests.

**Interfaces:** `fn palette(sample: &RgbaImage) -> Option<([u8; 3], [u8; 3])>` returns inner/outer colors or `None` for blur. `Slide::decode` keeps its existing signature.

- [ ] Add `adaptive_background` fixtures. Assert `palette(&demo).is_none()` and the same for a grayscale ramp. Check black/noisy black with neutral type gives charcoal, black with a 4% red patch gives red-biased glow, solid blue stays blue, white gives muted warm gray. Assert `fill.get_pixel(20,48) != fill.get_pixel(0,0)` for a 96-square gradient and unchanged cover pixels.
- [ ] Run `cargo test --locked -p peekbead-slint adaptive_background`, expect missing helper.
- [ ] On the existing thumbnail, find per-channel medians; require at least 80% of pixels within 24 levels per channel for a flat background. For dark medians, require at least 1% saturated accent pixels to tint charcoal. Interpolate subdued stops radially with a smooth falloff. Otherwise keep the existing 35% blur unchanged.
- [ ] Rerun native tests; verify 800 × 480 renders and unchanged demo backdrop. Commit `git add native/src/cover.rs && git commit -m 'Adapt native Art Mode backdrops to low-variation covers'`.

### Task 2: Browser parity and visual verification

**Files:** `web/art-mode.js`, `tests/art-mode.test.mjs`, `README.md`.

**Interfaces:** `backgroundPalette(rgba)` consumes thumbnail RGBA bytes and returns `[inner, outer]` or `null`. Use the same rules as Task 1.

- [ ] Mirror Task 1 fixtures and expected colors, including `assert.equal(backgroundPalette(ramp), null)`. Run `node --test tests/art-mode.test.mjs` and confirm failure before implementing.
- [ ] Sample via a canvas no larger than 96 × 96. Cache the result by decoded image in a WeakMap so resizing only redraws. Draw a centered radial gradient or the exact original blur, then the existing contained cover. Update the README slideshow description.
- [ ] Compare synthetic and demo slides in Chromium and native renders at 800 × 480. Verify identical center art, clearly shaded side margins, no tint on neutral noise and unchanged crossfade. Run `cargo fmt --all -- --check && cargo test --locked --workspace --all-targets && node --test tests/*.mjs` and require green.
- [ ] Commit `git add web/art-mode.js tests/art-mode.test.mjs README.md && git commit -m 'Match adaptive cover backgrounds in Chromium'`.
