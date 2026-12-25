; Darmady IDE installer (per-user, tanpa admin)
; Build: makensis -DVERSION=1.0.0 installer/darmady-ide.nsi
!ifndef VERSION
  !define VERSION "1.0.0"
!endif
Unicode True
Name "Darmady IDE"
OutFile "..\\..\\Darmady_IDE_${VERSION}_x64-setup.exe"
InstallDir "$LOCALAPPDATA\\Darmady IDE"
RequestExecutionLevel user
SetCompressor /SOLID lzma
Icon "..\\src-tauri\\icons\\icon.ico"
UninstallIcon "..\\src-tauri\\icons\\icon.ico"
VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "Darmady IDE"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "CompanyName" "Darmady Boy Official"

Section "Darmady IDE" SecMain
  nsExec::ExecToLog 'taskkill /IM "Darmady IDE.exe" /F'
  nsExec::ExecToLog 'taskkill /IM "darmady-ide.exe" /F'
  Sleep 800
  SetOutPath "$INSTDIR"
  Delete "$INSTDIR\\Darmady IDE.exe"
  Delete "$INSTDIR\\WebView2Loader.dll"
  File "/oname=Darmady IDE.exe" "..\\src-tauri\\target\\x86_64-pc-windows-gnu\\release\\darmady-ide.exe"
  File "..\\src-tauri\\target\\x86_64-pc-windows-gnu\\release\\WebView2Loader.dll"
  WriteUninstaller "$INSTDIR\\uninstall.exe"
  CreateShortcut "$DESKTOP\\Darmady IDE.lnk" "$INSTDIR\\Darmady IDE.exe" "" "$INSTDIR\\Darmady IDE.exe" 0
  CreateDirectory "$SMPROGRAMS\\Darmady IDE"
  CreateShortcut "$SMPROGRAMS\\Darmady IDE\\Darmady IDE.lnk" "$INSTDIR\\Darmady IDE.exe" "" "$INSTDIR\\Darmady IDE.exe" 0
  CreateShortcut "$SMPROGRAMS\\Darmady IDE\\Uninstall.lnk" "$INSTDIR\\uninstall.exe"
  WriteRegStr HKCU "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Darmady IDE" "DisplayName" "Darmady IDE"
  WriteRegStr HKCU "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Darmady IDE" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Darmady IDE" "Publisher" "Darmady Boy Official"
  WriteRegStr HKCU "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Darmady IDE" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Darmady IDE" "UninstallString" "$INSTDIR\\uninstall.exe"
  WriteRegDWORD HKCU "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Darmady IDE" "NoModify" 1
  WriteRegDWORD HKCU "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Darmady IDE" "NoRepair" 1
SectionEnd

Section "Uninstall"
  Delete "$INSTDIR\\Darmady IDE.exe"
  Delete "$INSTDIR\\WebView2Loader.dll"
  Delete "$INSTDIR\\uninstall.exe"
  RMDir "$INSTDIR"
  Delete "$DESKTOP\\Darmady IDE.lnk"
  Delete "$SMPROGRAMS\\Darmady IDE\\Darmady IDE.lnk"
  Delete "$SMPROGRAMS\\Darmady IDE\\Uninstall.lnk"
  RMDir "$SMPROGRAMS\\Darmady IDE"
  DeleteRegKey HKCU "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Darmady IDE"
  ; settings/history di %APPDATA%\\DarmadyIDE SENGAJA tidak dihapus
SectionEnd
