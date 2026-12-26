; SpotlightRS Setup 0.1.8 (working codename — Rashed picks final name later)
; ONE file for Rashed: this Setup. Inside it: spotlight.exe (UI, normal
; user) + spotlight-svc.exe (LocalSystem index service, internal only —
; he never launches it). Install-time root/admin control per Rashed's
; order + Gemini architecture; Gemini fix §3 log dir + ACL below.
; Upgrade-safe: stops old service + closes old UI before replacing files,
; restarts service + launches UI after.
Unicode True
Name "SpotlightRS 0.1.8"
OutFile "dist\SpotlightRS-Setup.exe"
InstallDir "$PROGRAMFILES64\SpotlightRS"
InstallDirRegKey HKLM "Software\SpotlightRS" "InstallDir"
RequestExecutionLevel admin
SetCompressor /SOLID lzma
VIProductVersion "0.1.8.0"
VIAddVersionKey "ProductName" "SpotlightRS"
VIAddVersionKey "FileVersion" "0.1.8"
VIAddVersionKey "FileDescription" "SpotlightRS Setup (codename)"
VIAddVersionKey "LegalCopyright" "SpotlightRS"

!include "MUI2.nsh"
!define MUI_ICON "crates\app\assets\app.ico"
!define MUI_UNICON "crates\app\assets\app.ico"
!define MUI_ABORTWARNING
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_TEXT "SpotlightRS 0.1.8 installed. Press Alt+Space anywhere and type a file name — image, video, folder, document, app, any file. At Windows logon it starts hidden in the tray; press Alt+Space to search. First index may take a little time; the footer shows the file count when ready. If anything looks wrong, the diagnostic log is at C:\ProgramData\SpotlightRS\logs\spotlight-diag.log"
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Section "SpotlightRS" SecMain
  SetOutPath "$INSTDIR"
  ; Upgrade: stop previous service + close previous UI so files replace
  nsExec::ExecToLog 'sc.exe stop SpotlightRS'
  Sleep 1500
  nsExec::ExecToLog 'taskkill /IM spotlight.exe /F'
  nsExec::ExecToLog 'taskkill /IM spotlight-svc.exe /F'
  Sleep 800
  File "target\x86_64-pc-windows-gnu\release\spotlight.exe"
  File "target\x86_64-pc-windows-gnu\release\spotlight-svc.exe"
  File "README.md"
  ; Diagnostic log dir + Users Modify ACL (Gemini fix §3), elevated here
  ReadEnvStr $R0 "ProgramData"
  StrCmp $R0 "" 0 +2
    StrCpy $R0 "C:\ProgramData"
  CreateDirectory "$R0\SpotlightRS\logs"
  nsExec::ExecToLog 'icacls "$R0\SpotlightRS" /grant "Users:(OI)(CI)M" /T /C'
  nsExec::ExecToLog 'icacls "$R0\SpotlightRS" /grant "*S-1-5-32-545:(OI)(CI)M" /T /C'
  ; Install + start LocalSystem service (root control lives here only)
  nsExec::ExecToLog '"$INSTDIR\spotlight-svc.exe" --install'
  ; UI autostart for the installing user (normal-user process at logon).
  ; --hidden: starts in tray only, search box stays closed until
  ; Alt+Space (Gemini fix-8). Upgrade rewrites this value too.
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "SpotlightRS" '"$INSTDIR\spotlight.exe" --hidden'
  WriteRegStr HKLM "Software\SpotlightRS" "InstallDir" "$INSTDIR"
  ; ONE Start Menu entry (uninstall lives in Settings > Apps)
  CreateDirectory "$SMPROGRAMS\SpotlightRS"
  CreateShortcut "$SMPROGRAMS\SpotlightRS\SpotlightRS.lnk" "$INSTDIR\spotlight.exe" "" "$INSTDIR\spotlight.exe" 0
  Delete "$SMPROGRAMS\SpotlightRS\Uninstall SpotlightRS.lnk"
  ; Uninstaller + Settings > Apps entry
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\SpotlightRS" "DisplayName" "SpotlightRS"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\SpotlightRS" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\SpotlightRS" "DisplayIcon" "$INSTDIR\spotlight.exe,0"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\SpotlightRS" "DisplayVersion" "0.1.8"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\SpotlightRS" "Publisher" "SpotlightRS"
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\SpotlightRS" "NoModify" 1
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\SpotlightRS" "NoRepair" 1
  ; Launch UI now as normal user via explorer (not elevated like
  ; installer). No --hidden here: post-install show is the proof it works.
  Exec 'explorer.exe "$INSTDIR\spotlight.exe"'
SectionEnd

Section "Uninstall"
  nsExec::ExecToLog '"$INSTDIR\spotlight-svc.exe" --uninstall'
  nsExec::ExecToLog 'sc.exe stop SpotlightRS'
  Sleep 1500
  nsExec::ExecToLog 'sc.exe delete SpotlightRS'
  nsExec::ExecToLog 'taskkill /IM spotlight.exe /F'
  nsExec::ExecToLog 'taskkill /IM spotlight-svc.exe /F'
  Sleep 800
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "SpotlightRS"
  Delete "$SMPROGRAMS\SpotlightRS\SpotlightRS.lnk"
  Delete "$SMPROGRAMS\SpotlightRS\Uninstall SpotlightRS.lnk"
  RMDir "$SMPROGRAMS\SpotlightRS"
  Delete "$INSTDIR\spotlight.exe"
  Delete "$INSTDIR\spotlight-svc.exe"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  ; Diagnostic log in C:\ProgramData\SpotlightRS\logs is kept on purpose
  ; so a failed install can still be diagnosed; delete manually if wanted.
  DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\SpotlightRS"
  DeleteRegKey HKLM "Software\SpotlightRS"
SectionEnd
