; Shared look for every Truong app's Windows installer.
;
; Tauri includes this file (bundle > windows > nsis > installerHooks) after
; MUI2 and before it builds its pages, so these defines restyle the pages it
; already has. Nothing here changes what the installer does: fresh install,
; upgrade in place, auto-update (passive mode skips these pages) and
; uninstall run exactly as Tauri's default installer.
;
; Don't define MUI_ICON, MUI_HEADERIMAGE, MUI_HEADERIMAGE_BITMAP,
; MUI_WELCOMEFINISHPAGE_BITMAP or MUI_FINISHPAGE_* here: Tauri defines them
; from tauri.conf.json and makensis stops on a duplicate define.

; Dark header, welcome and finish pages in the apps' own colors
; (--surface-main and --text-primary from the codex-dark theme).
!define MUI_BGCOLOR "202020"
!define MUI_TEXTCOLOR "EDEDED"

; App icon on the right of the header, so page titles keep their usual place.
!define MUI_HEADERIMAGE_RIGHT

; Themed checkboxes ignore text colors, which would leave the finish page's
; "Run app" label black on the dark page. This keeps it readable.
!define MUI_FORCECLASSICCONTROLS

; Clean uninstall (see "Uninstall and app data" in desktop-shell/README.md).
; Tauri's uninstall page has a "Delete app data" checkbox, unchecked by
; default; ticked, it removes the app's identifier-named folders. Before the
; files go, the app itself runs once with --uninstall-cleanup to undo what it
; registered (login items, helpers, handlers, drivers) and, with
; --delete-data, to remove the data it keeps elsewhere, keeping the user's
; own files. Auto-updates run the uninstaller too, so these steps skip them.
; A silent uninstall (TruongLauncher) passes /DELETEAPPDATA for the checkbox.
!macro NSIS_HOOK_PREUNINSTALL
  ${If} $UpdateMode <> 1
    ClearErrors
    ${GetOptions} $CMDLINE "/DELETEAPPDATA" $R0
    ${IfNot} ${Errors}
      StrCpy $DeleteAppDataCheckboxState 1
    ${EndIf}
    !insertmacro CheckIfAppIsRunning "$INSTDIR\${MAINBINARYNAME}.exe" "${PRODUCTNAME}"
    ${If} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
      ${If} $DeleteAppDataCheckboxState = 1
        nsExec::Exec '"$INSTDIR\${MAINBINARYNAME}.exe" --uninstall-cleanup --delete-data'
      ${Else}
        nsExec::Exec '"$INSTDIR\${MAINBINARYNAME}.exe" --uninstall-cleanup'
      ${EndIf}
      Pop $R0
    ${EndIf}
  ${EndIf}
!macroend

; Tauri removes the login item's Run value; Task Manager's startup entry for
; it would otherwise stay behind.
!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $UpdateMode <> 1
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run" "${PRODUCTNAME}"
  ${EndIf}
!macroend
