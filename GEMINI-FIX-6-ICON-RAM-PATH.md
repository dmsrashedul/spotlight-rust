# Gemini fix-6 — app icons + RAM + full-path search (v0.1.6)

Rashed PC bugs on v0.1.5: app icons don't work, RAM high again,
full-path search No results
(`C:\ProgramData\SpotlightRS\logs\spotlight-diag.log`, Ready
1,641,886 walk, apps=138). Gemini instruction, implemented literally:

## A. App icons
- Cache extracted icon UNCONDITIONALLY; gate only row invalidate on
  generation/visibility.
- Negative cache TTL 300s, cap 1024, clear on app refresh/devicechange.
- Failure log `[ICON_ERR] source/kind/key/hr/stage/parsing/fallback`.
- Fallback chain: primary IShellItemImageFactory (enumerated item if
  held else SHCreateItemFromParsingName; UWP `shell:AppsFolder\AUMID`,
  Win32 target exe, .lnk target<->lnk both ways) ->
  SHGetFileInfoW SYSICONINDEX + SHGetImageList SHIL_EXTRALARGE 48
  IImageList::GetIcon -> tile.
- Prefetch visible app rows, deduped. RAII HBITMAP/HDC/HICON,
  scratch buffer reuse.

## B. RAM
- Audit+fix retained generations at Ready (UI/search/worker Arc
  clones, active_gens=1 proof).
- Persistent search pool or cap 2-4 threads, 256-512KB stack, no
  fanout <50k/hidden.
- Icon churn stopped by negative cache; tiles only active DPI set.
- GetProcessMemoryInfo log `[MEM_AUDIT]
  tag/ws_mb/priv_mb/entry/names/dir/icon/active_gens` at Ready +
  after compaction. Cap WS <=130MB at 1.64M after 10s idle.
- Measure synthetic 1.64M RSS again + itemized.

## C. Path mode
- Query contains `\`, `/` or `:` (strip quotes) -> normalize
  separators + case.
- Direct disk hit GetFileAttributesW full drive/UNC path rank #1 even
  unindexed/excluded; Enter open, Ctrl+Enter reveal.
- Index match right-to-left DirNode chain (last segment name,
  ancestors reverse); folder-prefix trailing separator -> children
  top-K; segment token match.
- Candidate cap 500 / 15ms; NO 1.64M full-path materialization.
- Plain name search unchanged, millisecond.
