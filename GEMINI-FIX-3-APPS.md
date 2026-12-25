# Gemini fix-3 — applications must come in results (v0.1.3)

Rashed: "result ki application ase nah" — applications are not coming
in results. v0.1.2 apps were only Start Menu/Desktop .lnk (KIND_APP
+40). No AppsFolder/UWP/App Paths/.url.

Gemini design, implemented literally:

- Dedicated AppIndex segment published FIRST (<1s target) before
  USN/walk: Shell AppsFolder via
  SHGetKnownFolderItem(FOLDERID_AppsFolder) on a dedicated STA thread
  (CoInitializeEx APARTMENTTHREADED, never MTA on UI/icon thread),
  BindToHandler BHID_EnumItems, IEnumShellItems,
  SIGDN_NORMALDISPLAY + SIGDN_DESKTOPABSOLUTEPARSING, IShellItem2
  GetProperty PKEY_AppUserModel_ID
  {9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3,5}, PROPVARIANT VT_LPWSTR
  extract + PropVariantClear, CoTaskMemFree display names. windows
  features: Win32_System_Com, Win32_System_Com_StructuredStorage,
  Win32_UI_Shell, Win32_UI_Shell_PropertiesSystem, Win32_Foundation,
  Win32_UI_WindowsAndMessaging.
- Merge Start Menu/Desktop .lnk + .url (+10 boost, Shortcut/Web kind)
  + App Paths registry HKLM+HKCU
  SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths (secondary
  resolver, no duplicate row). Portable .exe stays file kind unless
  AppsFolder/StartMenu/Desktop/AppPaths.
- Canonical dedupe: aumid_lower if present else resolved target exe
  path lower else normalized name+kind (strip (x64)/shortcut noise,
  collapse ws). Winner AppsFolder > .lnk > App Paths > raw exe;
  suppress duplicates in top results (same app once). KIND_APP +40,
  App badge, app rank #1 for exact/prefix name.
- Launch Enter: aumid/UWP => ShellExecuteExW
  shell:AppsFolder\<aumid> SW_SHOWNORMAL SEE_MASK_FLAG_NO_UI; Win32
  path => ShellExecuteExW path. Ctrl+Enter: real path => explorer
  /select; pure UWP => open shell:AppsFolder, no silent fail/error
  dialog.
- Icons: IShellItemImageFactory GetImage 32px DPI-scaled
  SIIGBF_RESIZETOFIT|SIIGBF_ICONONLY on STA thread,
  HBITMAP->premultiplied BGRA, DeleteObject every branch, LRU cache
  512 by canonical key, never in search loop, generic fallback on
  E_FAIL/E_NOINTERFACE. Keep existing shell icon path for files.
- Cache apps separately (apps cache file version+timestamp+entries),
  refresh: watch Start Menu dirs ReadDirectoryChangesW +
  periodic/wake diff ~30s or on show/focus, re-enumerate AppsFolder
  if AUMID set/count changed, swap snapshot. Log
  [APP] apps_folder=A lnk=B app_paths=C url=D deduped=E
  elapsed_ms=M; footer/diagnostics apps=N within ~1s.
- Do NOT scan WindowsApps directly.
