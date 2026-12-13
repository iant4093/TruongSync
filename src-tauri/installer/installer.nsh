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
