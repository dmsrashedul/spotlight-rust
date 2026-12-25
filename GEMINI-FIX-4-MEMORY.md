# Gemini fix-4 — RAM/CPU (v0.1.4)

Rashed PC: 1,641,648 files (walk), apps=138, spotlight.exe 443MB RAM, 8.3% CPU
in Task Manager — "pura ram burner". Blue rounded border remove (done in UI),
everything else fine.

## Target
Steady 85–125MB working set at 1.64M files, hard cap 130MB, peak <=1.35x
steady, idle CPU ~0–1%, search stays millisecond, any-file coverage unchanged.

## Instruction
1. Entry 40B->16B repr(C): name_off u32, dir_id u32, mtime_sec u32,
   name_len u16, kind_and_vol u16 (kind bits0-3, volume idx bits4-15),
   static assert 16. FRN sidecar Vec<u64> only service/USN segments, never walk.
2. Delete lowers arena entirely. Search names bytes ASCII case-insensitive
   fast path (query pre-lowered once), non-ASCII/Bangla fallback
   str::to_lowercase on candidate only when query/candidate non-ASCII.
   Ranking tiers unchanged, tests incl Bangla/unicode names + camelCase.
3. Dirs parent-chain DirNode {parent u32 (MAX root), name_off u32,
   name_len u16, volume_idx u16} 12B, segment name only in arena, full path
   materialized only top rows. BuilderMaps (dir_map/frn_map/dedupe/collector)
   scoped in builder, dropped before final publish; shrink_to_fit after
   compaction only; HeapCompact after major drop; cache segment released
   once live generation published.
4. Segment lifecycle single-owner: gen0 cache -> staging builder (no clone
   gen0) -> publish gen1 atomic swap -> retire gen0/intermediates immediately
   on drop thread. Steady state 1 full generation. Log [MEM]
   drop_builder_maps bytes, [SEG] retire gen/active entry/names/dirs/total
   bytes, [IDLE] watchers/search/poll.
5. Idle CPU: watcher sleep loops -> event-driven ReadDirectoryChangesW
   wait/park; svc journal poll adaptive backoff 500-2000ms idle, no IPC when
   no deltas; search re-run only visible+non-empty query, never 8-thread
   hidden; RDCW coalesce 250-500ms; apps refresh remove 30s timer, only
   Start Menu change/WM_DEVICECHANGE/manual/show-throttled diff; pipe deltas
   batch >=250ms or >=4096, hidden UI defer. Caret: KEEP custom blue caret
   but blink timer only while visible+focused, killed hidden/unfocused.
6. Allocator default system, no jemalloc, mimalloc only if already
   cached+verified (prefer skip). Icon LRU cap 128-256.
7. Cache format version bump for packed entry/DirNode, old cache invalid ->
   rebuild cleanly, never crash/misread. Apps cache unchanged if possible.
