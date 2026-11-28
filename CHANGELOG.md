# Changelog

## 1.2.0

**2026-11-28**

### Added

- Responsive thumbnail variants via `[thumbnail] widths`, with optional AVIF
  output and JPEG fallbacks.
- Optional `[site]` metadata for title, description, language, canonical URLs,
  and Open Graph previews.
- EXIF captions, image alt text, and newest-first capture-date ordering.
- Self-hosted display font, favicon, and reduced external dependencies.
- Page headings, document language, and accessible lightbox controls.

### Changed

- Replace the Tailwind CSS based example theme with dependency-free custom CSS.
- Keep gallery thumbnails bright on touch devices and dim them only on
  hover-capable pointers.
- Fill wide screens with a two-column grid instead of fixed-width cards.
- Preserve photo aspect ratios in the gallery; collections remain cropped.
- Use a normal-width body face for descriptions.
- Escape template values and percent-encode URL paths.
- Update dependencies.

### Fixed

- Load PhotoSwipe on root pages by using valid relative module specifiers.
- `splat new` now writes the theme template, so the generated gallery is ready
  to build.

## 1.1.0

**2026-01-19**

### Changed

- Also accept `.jpeg` as a valid file extension for JPEG files.
- Update dependencies.

### Fixed

- Properly add top and bottom margins.


## 1.0.0

**2025-01-05**

- Initial release.
