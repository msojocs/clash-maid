; Clash Master 的安装程序（docs/07-platform.md §10.2），由 `cargo xtask bundle --format nsis` 调用 makensis 生成。
; 按当前用户安装，不需要管理员权限。xtask 传入这些符号：
;   VERSION     应用版本，例如 0.2.0-alpha.1
;   VI_VERSION  四段数字的版本，例如 0.2.0.0
;   ARCH        x64 或 arm64
;   APP_ID      AUMID，也是注册表里的值名
;   HOMEPAGE    项目主页
;   SOURCE      安装目录中的文件，布局与安装后相同
;   ICON        安装程序的图标
;   WIZARD      完成页左侧的图片
;   OUTFILE     生成的安装程序

Unicode true
ManifestDPIAware true
RequestExecutionLevel user
SetCompressor /SOLID lzma

!include MUI2.nsh
!include LogicLib.nsh
!include Sections.nsh
!include FileFunc.nsh
!include WinVer.nsh
!include x64.nsh
!include Win\COM.nsh
!include Win\Propkey.nsh

!define APP_NAME "Clash Master"
!define APP_EXE "clash-master.exe"
!define SERVICE_EXE "clash-master-service.exe"
!define SHORTCUT "${APP_NAME}.lnk"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_ID}"
; 应用自己写入的开机自启和 URL scheme（crates/platform/src/autostart.rs、scheme.rs）
!define RUN_KEY "Software\Microsoft\Windows\CurrentVersion\Run"
!define APPROVED_KEY "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"
; gpui 为通知登记的 AUMID
!define AUMID_KEY "Software\Classes\AppUserModelId\${APP_ID}"
!define SERVICE_KEY "SYSTEM\CurrentControlSet\Services\clash-master-service"
; 正式版的数据目录（crates/config/src/paths.rs）
!define DATA_DIR "$APPDATA\clash-master"
!define COPYRIGHT "Copyright (C) 2026 The clash-master contributors"

; VT_LPWSTR 的 PROPVARIANT：类型、保留字段和字符串指针
!if ${NSIS_PTR_SIZE} > 4
  !define PROPVARIANT_LPWSTR (&i2,&i6,p,&i8)
!else
  !define PROPVARIANT_LPWSTR (&i2,&i6,p,&i4)
!endif

Name "${APP_NAME}"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\Programs\clash-master"
InstallDirRegKey HKCU "${UNINSTALL_KEY}" "InstallLocation"
BrandingText "${APP_NAME} ${VERSION}"

!define MUI_ICON "${ICON}"
!define MUI_UNICON "${ICON}"
!define MUI_WELCOMEFINISHPAGE_BITMAP "${WIZARD}"
!define MUI_WELCOMEFINISHPAGE_BITMAP_STRETCH AspectFitHeight
!define MUI_ABORTWARNING
!define MUI_COMPONENTSPAGE_NODESC
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"

!insertmacro MUI_PAGE_COMPONENTS
; 升级时沿用原来的位置
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipWhenUpgrading
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_COMPONENTS
!insertmacro MUI_UNPAGE_INSTFILES

; 按系统界面语言选择，其他语言用英语
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "SimpChinese"

LangString DesktopShortcut ${LANG_ENGLISH} "Desktop shortcut"
LangString DesktopShortcut ${LANG_SIMPCHINESE} "桌面快捷方式"
LangString UserData ${LANG_ENGLISH} "Delete profiles, settings and logs"
LangString UserData ${LANG_SIMPCHINESE} "删除订阅、设置和日志"
LangString Unsupported ${LANG_ENGLISH} "${APP_NAME} needs Windows 10 version 1903 or later on ${ARCH}."
LangString Unsupported ${LANG_SIMPCHINESE} "${APP_NAME} 需要 ${ARCH} 的 Windows 10 1903 或更高版本。"
LangString StillRunning ${LANG_ENGLISH} "${APP_NAME} is still running. Quit it from the tray menu, then click Retry."
LangString StillRunning ${LANG_SIMPCHINESE} "${APP_NAME} 仍在运行。请从托盘菜单退出它，然后点击“重试”。"
LangString RemoveService ${LANG_ENGLISH} "The TUN service is installed. Remove it as well? This needs administrator permission."
LangString RemoveService ${LANG_SIMPCHINESE} "已安装 TUN 服务，是否一并卸载？这需要管理员权限。"
LangString ServiceLeft ${LANG_ENGLISH} "The TUN service was not removed. To remove it later, run $\"$PROGRAMFILES64\clash-master-service\${SERVICE_EXE} uninstall$\" as administrator."
LangString ServiceLeft ${LANG_SIMPCHINESE} "TUN 服务没有卸载。以后可以以管理员身份运行 $\"$PROGRAMFILES64\clash-master-service\${SERVICE_EXE} uninstall$\" 卸载它。"

VIProductVersion ${VI_VERSION}
VIFileVersion ${VI_VERSION}
VIAddVersionKey /LANG=${LANG_ENGLISH} "ProductName" "${APP_NAME}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "FileDescription" "${APP_NAME} Setup"
VIAddVersionKey /LANG=${LANG_ENGLISH} "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "LegalCopyright" "${COPYRIGHT}, GPL-3.0-only"

; 安装和卸载之前让正在运行的程序退出（`--quit` 等到它释放单实例锁），再等文件不被占用
!macro CHECK_LOCKED path
  ${If} ${FileExists} "${path}"
    ClearErrors
    FileOpen $R2 "${path}" a
    ${If} ${Errors}
      StrCpy $R0 1
    ${Else}
      FileClose $R2
    ${EndIf}
  ${EndIf}
!macroend

!macro STOP_RUNNING un
Function ${un}StopRunning
  ${If} ${FileExists} "$INSTDIR\${APP_EXE}"
    ExecWait '"$INSTDIR\${APP_EXE}" --quit'
  ${EndIf}
  StrCpy $R1 0
  ${Do}
    StrCpy $R0 0
    !insertmacro CHECK_LOCKED "$INSTDIR\${APP_EXE}"
    !insertmacro CHECK_LOCKED "$INSTDIR\${SERVICE_EXE}"
    !insertmacro CHECK_LOCKED "$INSTDIR\cores\mihomo.exe"
    !insertmacro CHECK_LOCKED "$INSTDIR\cores\mihomo-alpha.exe"
    ${IfThen} $R0 = 0 ${|} ${ExitDo} ${|}
    IntOp $R1 $R1 + 1
    ${If} $R1 >= 20
      MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "$(StillRunning)" /SD IDCANCEL IDRETRY retry
      Abort
      retry:
      StrCpy $R1 0
    ${EndIf}
    Sleep 500
  ${Loop}
FunctionEnd
!macroend
!insertmacro STOP_RUNNING ""
!insertmacro STOP_RUNNING "un."

Function SkipWhenUpgrading
  ReadRegStr $0 HKCU "${UNINSTALL_KEY}" "InstallLocation"
  ${IfThen} $0 != "" ${|} Abort ${|}
FunctionEnd

; 快捷方式带上程序设置的 AUMID，任务栏才会把窗口和固定的图标归为一组。参数是快捷方式的路径
Function WriteShortcut
  Exch $R0
  !insertmacro ComHlpr_CreateInProcInstance ${CLSID_ShellLink} ${IID_IShellLink} r0 ""
  ${If} $0 P= 0
    CreateShortCut "$R0" "$INSTDIR\${APP_EXE}"
    Pop $R0
    Return
  ${EndIf}
  ${IShellLink::SetPath} $0 '("$INSTDIR\${APP_EXE}")'
  ${IShellLink::SetWorkingDirectory} $0 '("$INSTDIR")'
  ${IShellLink::SetIconLocation} $0 '("$INSTDIR\${APP_EXE}",0)'
  ${IUnknown::QueryInterface} $0 '("${IID_IPropertyStore}",.r1)'
  ${If} $1 P<> 0
    System::Call 'shlwapi::SHStrDupW(w "${APP_ID}",*p.r4)'
    System::Call '*${SYSSTRUCT_PROPERTYKEY}(${PKEY_AppUserModel_ID})p.r2'
    System::Call '*${PROPVARIANT_LPWSTR}(${VT_LPWSTR},,r4)p.r3'
    ${IPropertyStore::SetValue} $1 '($2,$3)'
    ${IPropertyStore::Commit} $1 ""
    ; 释放 SHStrDupW 分配的字符串
    System::Call 'ole32::PropVariantClear(p r3)'
    System::Free $3
    System::Free $2
    ${IUnknown::Release} $1 ""
  ${EndIf}
  ${IUnknown::QueryInterface} $0 '("${IID_IPersistFile}",.r1)'
  ${If} $1 P<> 0
    ${IPersistFile::Save} $1 '("$R0",1)'
    ${IUnknown::Release} $1 ""
  ${EndIf}
  ${IUnknown::Release} $0 ""
  Pop $R0
FunctionEnd

Section "${APP_NAME}" SecProgram
  SectionIn RO
  SetOutPath "$INSTDIR"
  Call StopRunning
  File "${SOURCE}\${APP_EXE}"
  File "${SOURCE}\${SERVICE_EXE}"
  File "${SOURCE}\install-kind"
  File "${SOURCE}\LICENSE.txt"
  File "${SOURCE}\LICENSE.mihomo.txt"
  File "${SOURCE}\NOTICE.txt"
  File "${SOURCE}\THIRD-PARTY-LICENSES.txt"
  SetOutPath "$INSTDIR\cores"
  File "${SOURCE}\cores\mihomo.exe"
  !if /FileExists "${SOURCE}\cores\mihomo-alpha.exe"
    File "${SOURCE}\cores\mihomo-alpha.exe"
  !else
    Delete "$INSTDIR\cores\mihomo-alpha.exe"
  !endif
  SetOutPath "$INSTDIR"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  Push "$SMPROGRAMS\${SHORTCUT}"
  Call WriteShortcut

  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\${APP_EXE},0"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "Publisher" "The clash-master contributors"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "URLInfoAbout" "${HOMEPAGE}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "EstimatedSize" $0
SectionEnd

Section "$(DesktopShortcut)" SecDesktop
  Push "$DESKTOP\${SHORTCUT}"
  Call WriteShortcut
SectionEnd

; 用到前面各节的编号，所以放在它们后面
Function .onInit
  !if ${ARCH} == arm64
    ${IfNot} ${IsNativeARM64}
  !else
    ${IfNot} ${IsNativeAMD64}
  !endif
  ; GPUI 用到系统自带的 icuuc.dll，Windows 10 1903 起才有
  ${OrIfNot} ${AtLeastBuild} 18362
    MessageBox MB_OK|MB_ICONSTOP "$(Unsupported)" /SD IDOK
    Abort
  ${EndIf}
  ; 升级时，用户删掉的桌面快捷方式不再建回来
  ReadRegStr $0 HKCU "${UNINSTALL_KEY}" "InstallLocation"
  ${If} $0 != ""
  ${AndIfNot} ${FileExists} "$DESKTOP\${SHORTCUT}"
    !insertmacro UnselectSection ${SecDesktop}
  ${EndIf}
FunctionEnd

; TUN 服务是全机共用的，删除要管理员权限，所以先问用户；静默卸载时保留
Function un.RemoveService
  ReadRegStr $0 HKLM "${SERVICE_KEY}" "ImagePath"
  ${If} $0 == ""
  ${OrIfNot} ${FileExists} "$INSTDIR\${SERVICE_EXE}"
    Return
  ${EndIf}
  MessageBox MB_YESNO|MB_ICONQUESTION "$(RemoveService)" /SD IDNO IDYES remove
  Return
  remove:
  ; 服务停止并删除自己在 Program Files 中的副本，所以用安装目录里的这份执行（docs/03-service.md §7）
  ExecShellWait "runas" "$INSTDIR\${SERVICE_EXE}" "uninstall" SW_HIDE
  ReadRegStr $0 HKLM "${SERVICE_KEY}" "ImagePath"
  ${If} $0 != ""
    MessageBox MB_OK|MB_ICONEXCLAMATION "$(ServiceLeft)" /SD IDOK
  ${EndIf}
FunctionEnd

; 只删除指向本安装的 URL scheme 登记
!macro REMOVE_SCHEME scheme
  ReadRegStr $0 HKCU "Software\Classes\${scheme}\shell\open\command" ""
  ${If} $0 == '"$INSTDIR\${APP_EXE}" "%1"'
    DeleteRegKey HKCU "Software\Classes\${scheme}"
  ${EndIf}
!macroend

Section "un.${APP_NAME}" UnSecProgram
  SectionIn RO
  Call un.StopRunning
  Call un.RemoveService

  ReadRegStr $0 HKCU "${RUN_KEY}" "${APP_ID}"
  ${If} $0 == '"$INSTDIR\${APP_EXE}" --silent'
    DeleteRegValue HKCU "${RUN_KEY}" "${APP_ID}"
    DeleteRegValue HKCU "${APPROVED_KEY}" "${APP_ID}"
  ${EndIf}
  !insertmacro REMOVE_SCHEME "clash-master"
  !insertmacro REMOVE_SCHEME "clash"
  DeleteRegKey HKCU "${AUMID_KEY}"

  Delete "$SMPROGRAMS\${SHORTCUT}"
  Delete "$DESKTOP\${SHORTCUT}"
  ; 逐个删除安装的文件，用户选的目录里可能还有别的东西
  Delete "$INSTDIR\${APP_EXE}"
  Delete "$INSTDIR\${SERVICE_EXE}"
  Delete "$INSTDIR\install-kind"
  Delete "$INSTDIR\LICENSE.txt"
  Delete "$INSTDIR\LICENSE.mihomo.txt"
  Delete "$INSTDIR\NOTICE.txt"
  Delete "$INSTDIR\THIRD-PARTY-LICENSES.txt"
  Delete "$INSTDIR\cores\mihomo.exe"
  Delete "$INSTDIR\cores\mihomo-alpha.exe"
  RMDir "$INSTDIR\cores"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
SectionEnd

; 默认保留。环境变量 CLASH_MASTER_DATA_DIR 指定的目录和便携版的数据不归这里管
Section /o "un.$(UserData)" UnSecData
  RMDir /r "${DATA_DIR}"
SectionEnd
