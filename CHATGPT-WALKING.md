# ChatGPT research — file walking + input-active (condensed decisions)

Source: ChatGPT chat in Rashed's Chrome,
https://chatgpt.com/c/6b2e7675-f370-83ec-89f8-fb9de9db0e26
(researched 2026-12-25 evening Dhaka, after Gemini architecture +
GEMINI-FIX-1.md + GEMINI-FIX-2.md). Rashed's rule: plan/research from
Gemini+ChatGPT, code per their instruction, no own architecture.
This file is the condensed decision list the v0.1.2 code follows.

## Walking

1. `FindFirstFileExW` + `FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH`
   + `FindNextFileW`; metadata only from `WIN32_FIND_DATAW` (no per-file
   stat), extended-length `\\?\` paths where needed, reparse-point entry
   indexed but target never traversed, per-directory errors counted +
   logged, never fatal, cancellation checked between batches.
2. One bounded rayon pool, directory-level tasks, bounded crossbeam
   channel (backpressure), single index writer. Priority root order:
   user Start Menu, all-users Start Menu, `%LOCALAPPDATA%\Programs`,
   ProgramFiles, ProgramFiles(x86), Desktop, Downloads, Documents,
   then remaining fixed drives. Covered-root pruning: bulk walk never
   rescans priority subtrees (dedupe by scheduling, not only hash).
3. Conservative workers: do not use all cores; cap `min(cores, 8)`,
   log chosen count (HDD-friendly).
4. Parent-dir table + name arena; no per-entry full-path String, no
   lowercase full-path per entry in hot path; dedupe scheduling-based
   or collision-verified.
5. Default exclusions ONLY: `$Recycle.Bin`, `System Volume
   Information`, `Windows\WinSxS`, `WindowsApps` subtree. Never exclude
   AppData / ProgramData / hidden / node_modules / .git / target by
   default — any file must be findable (Rashed requirement).
6. Immutable segments, never clone the whole arena to publish: writer
   seals segment chunks (priority segment immediate; bulk 25k–50k),
   snapshot = `Vec<Arc<Segment>>` + total + generation, search merges
   top-K across segments, compaction into one index at Ready, cache
   saved from the compacted index. Service pipe flushes batches of
   25k records / 250 ms; UI publishes incremental segments from pipe.
7. Cache: second launch instant, atomic temp+replace, journal identity
   validated, full rebuild only on identity/journal/checkpoint
   mismatch or corruption. `ReadDirectoryChangesW` overflow
   (`ERROR_NOTIFY_ENUM_DIR`) => mark dirty + re-enumerate subtree,
   never trust lost events.
8. Footer states: Loading cache / Indexing apps / Indexing user files
   / Indexing drives / Reconciling / Ready N files / Partial (roots
   inaccessible) / Degraded (journal unavailable). Never Ready before
   complete, never Ready 0. Diag log T0..T7 timings (window, cache,
   first app result, first bulk segment, scan complete, reconcile,
   cache commit) with real measured ms.

## Input active (stage 1)

- Explicit input state {focused, window_active, caret_visible};
  custom-drawn caret in the same double buffer (no native caret),
  accent blue `#3478F6`, 2px logical scaled, height from font metrics
  ~27–30px at 100% for the 26px font, blink via `SetTimer` using
  `GetCaretBlinkTime` (fallback 500ms, 0/infinite = always visible),
  invalidate only caret rect.
- Caret x = text_x (56 logical) + measured query width via
  `GetTextExtentPoint32W` with the actual font (never char-count
  estimate); empty query caret at text start, placeholder visible
  after caret; long query scrolls horizontally so end+caret stay
  visible; clip to input rect; no surrogate split.
- Active styling: 1.5px accent border when active/focused, 1px neutral
  inactive; magnifier accent when active, muted `#5F6672` inactive;
  placeholder medium-light gray, query dark.
- Messages: WM_SETFOCUS / WM_KILLFOCUS / WM_ACTIVATE /
  WM_ACTIVATEAPP / WM_LBUTTONDOWN (click input => SetFocus+caret),
  WM_SETCURSOR I-beam over input rect, WM_TIMER caret, WM_DPICHANGED
  recalc. Result-row click never steals input focus. Alt+Tab away
  hides caret, back returns active. Typing resets caret visible +
  blink phase.
