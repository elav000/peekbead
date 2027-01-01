# Adaptive Art Mode backgrounds

Keep the unaltered sleeve centered and fully visible. For both pinned covers and slideshows, choose the background once per image. Preserve the existing two-second fade, hardware brightness, and playback screens.

## Approaches

Always blurring is beautiful on photographs but can produce flat black or solid sidebars. Always using a gradient loses the photographic effect. The chosen adaptive approach keeps the current blur for varied artwork and makes a soft radial gradient only when one tone dominates. No added controls or texture.

## Appearance and constraints

- Predominantly black: charcoal glow fading toward near-black corners. When a small, distinct colorful accent is present, tint the glow with that color. Ignore neutral text and isolated noise.
- Predominantly white: muted warm gray, not a bright white panel. Other mostly solid covers: restrained shades of their dominant color.
- Keep the glow visible outside the sleeve at 800 × 480. Favor keeping the blur when classification is uncertain, including detailed monochrome photographs.
- Use a small sample of the decoded cover in Slint and Chromium, never per animation frame. No new dependencies, network requests, cache migration, or full-resolution pixel scans. Verify with synthetic covers and the existing demo image.
