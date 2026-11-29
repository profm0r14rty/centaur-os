# Brand

The CentaurOS identity is a centaur archer inside a hexagonal shield, with the
constellation on the flank. The mark contains no text: never add a wordmark,
tagline, or label to an asset.

## Palette

| Name | Hex | Role |
| --- | --- | --- |
| Ivory | `#F4EFE6` | Light backgrounds, text on navy |
| Silver | `#C8D3DC` | Secondary marks, subtle rules |
| Navy | `#071A26` | Primary dark surface |
| Deep navy | `#05141E` | Depth in the shield gradient |
| Glow | `#0E3248` | Inner glow and accents |

<table>
<tr>
<td align="center" style="background:#071A26;padding:1.5rem;">
<img src="brand/logo-light.svg" width="160" alt="CentaurOS mark for dark backgrounds">
</td>
<td align="center" style="background:#F4EFE6;padding:1.5rem;">
<img src="brand/logo-dark.svg" width="160" alt="CentaurOS mark for light backgrounds">
</td>
</tr>
<tr>
<td align="center"><code>logo-light.svg</code> — dark backgrounds</td>
<td align="center"><code>logo-dark.svg</code> — light backgrounds</td>
</tr>
</table>

The favicon and small icons use the bold mark. The flank constellation is the
Sagittarius teapot.

## Usage rules

- **Clear space:** keep at least 10% of the mark's height free on every side.
- **Minimum size:** 24 px for the full mark. Below 48 px use `favicon.svg`,
  `favicon.ico`, or the `icon-*` PNGs, never a scaled-down full-logo file.
- **Light and dark:** use `logo-light.svg` on dark surfaces and
  `logo-dark.svg` on light surfaces. Use `logo-icon.svg` where the square icon
  is required.
- **Never** recolour, stretch, rotate, outline, trace, redraw, or regenerate an
  asset. Never add text to the mark.
- **Avoid busy backgrounds:** place the mark on a flat navy, deep navy, ivory,
  or silver surface with enough contrast.
- Use the files in `assets/brand/` exactly as supplied. The copies under
  `docs/src/brand/` are byte-identical mirrors for the book.

## File inventory

| File | Size / format | Use |
| --- | --- | --- |
| `assets/brand/logo-light.svg` | vector | Full mark for dark backgrounds |
| `assets/brand/logo-dark.svg` | vector | Full mark for light backgrounds |
| `assets/brand/logo-icon.svg` | vector | Square icon mark |
| `assets/brand/logo-bold-light.svg` | vector | Bold mark for dark backgrounds |
| `assets/brand/favicon.svg` | vector | Favicon for browsers and docs |
| `assets/brand/favicon.ico` | ICO | Multi-size favicon fallback |
| `assets/brand/icon-16.png` | 16×16 | Browser and UI icon |
| `assets/brand/icon-32.png` | 32×32 | Browser and UI icon |
| `assets/brand/icon-48.png` | 48×48 | Desktop and shortcut icon |
| `assets/brand/icon-180.png` | 180×180 | Apple touch icon |
| `assets/brand/icon-192.png` | 192×192 | Android home-screen icon |
| `assets/brand/icon-512.png` | 512×512 | Store and maskable icon |
| `assets/brand/logo-light-1024.png` | 1024×1024 | Raster full mark, dark backgrounds |
| `assets/brand/logo-dark-1024.png` | 1024×1024 | Raster full mark, light backgrounds |
| `assets/brand/social-preview-1280x640.png` | 1280×640 | Repository and social preview |
| `assets/brand/boot-logo-320.alpha` | 320×320, 8-bit alpha | Boot splash mask |
| `assets/brand/boot-logo-320-preview.png` | 320×320 | Boot splash preview |
| `assets/brand/boot-logo-192.alpha` | 192×192, 8-bit alpha | Boot splash mask |
| `assets/brand/boot-logo-192-preview.png` | 192×192 | Boot splash preview |

The two `.alpha` files are raw row-major 8-bit alpha masks: exactly
`320 × 320 = 102400` and `192 × 192 = 36864` bytes, with no header.

`cargo xtask brand-check` verifies that every file above exists, that SVG files
are well-formed XML, that PNG dimensions match their names, that the alpha
masks have the exact byte length, and that no tracked file references the
retired brand assets.
