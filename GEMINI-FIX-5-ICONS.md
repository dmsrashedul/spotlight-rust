# Gemini fix-5 — result icons (v0.1.5)

Rashed circled the result-row icons on his real PC (v0.1.4, "3rd year"
query): "ei icon gula fix koro vlo lagtece nah" — the icons look bad.
Root cause: `SHGFI_SMALLICON` 16px shell icons stretched to 32px.

## Hybrid design (Gemini instruction, implemented literally)

- Apps (KIND_APP / .lnk): real icon via `IShellItemImageFactory`,
  `SIIGBF_ICONONLY | SIIGBF_RESIZETOFIT`, STA worker thread.
- Image/video extensions (png jpg jpeg webp gif bmp / mp4 mkv mov avi
  webm): async thumbnail `SIIGBF_THUMBNAILONLY | SIIGBF_RESIZETOFIT`
  (no `SIIGBF_BIGGERSIZEOK`), custom tile as instant fallback.
- Everything else: custom antialiased rounded tiles, 34x34 logical,
  radius 8, glyph in an 18px box, stroke 1.75 rounded, NO extension
  text inside the tile. Original programmatic art only — no copied
  icons, nothing downloaded.
  - Folder #4DA3FF -> #2F7CF6 gradient, folder silhouette
  - PDF #E53935, folded doc + ribbon
  - Image fallback #26A69A, mountain + sun (incl. svg, dcp, raw)
  - Video #7E57C2, play
  - Audio #EC407A, note
  - Document #2B6CB0, doc + 3 lines
  - Spreadsheet #2E7D32, grid
  - Presentation #EF6C00, slide + stand
  - Archive #8D6E63, zipper
  - Code #37474F, `</>`
  - Text #607D8B, 4 lines
  - Executable #455A64, window + dot
  - Unknown #90A4AE, folded doc
- Layout: row 54, icon 34 at x18 y10, gap 12, text x64, title/path
  tops 10/30. DPI masters 34/43/51/68, supersampled 2x then
  downsampled; never scale a single bitmap per frame.
- Selected-row style unchanged (Rashed only complained about icons).
  Thumbnail: 1px rgba(0,0,0,.08) border, rounded clip radius 8.
- STA icon worker: bounded queue, stale/off-screen requests dropped
  on query/scroll change, paint never blocks, fallback tile on
  frame 0, completion invalidates only that row.
- HBITMAP via GetDIBits top-down 32bpp, alpha 0 => 255,
  DeleteObject on every branch.
- Caches: apps by canonical key max 256; thumbnails by
  path-hash + mtime + px max 128; static tiles < 200 KB;
  total icon memory ~4 MB. Search ms and RAM cap unchanged.
- `SHGFI_SMALLICON` path removed entirely.
