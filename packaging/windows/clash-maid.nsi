; Clash Maid 的安装程序（docs/07-platform.md §10.2），由 `cargo xtask bundle --format nsis` 调用 makensis 生成。
; 默认为当前用户安装，不需要管理员权限；为所有用户安装时以管理员身份重新运行自己。xtask 传入这些符号：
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
!include nsDialogs.nsh
!include LogicLib.nsh
!include Sections.nsh
!include FileFunc.nsh
!include WinVer.nsh
!include x64.nsh
!include Win\COM.nsh
!include Win\Propkey.nsh

!define APP_NAME "Clash Maid"
!define APP_EXE "clash-maid.exe"
!define SERVICE_EXE "clash-maid-service.exe"
!define SHORTCUT "${APP_NAME}.lnk"
; 为当前用户安装时写在 HKCU，为所有用户安装时写在 HKLM 的 64 位视图
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_ID}"
; 两种方式的默认位置。$LOCALAPPDATA 要在 current 上下文中取
!define USER_DIR "$LOCALAPPDATA\Programs\clash-maid"
!define MACHINE_DIR "$PROGRAMFILES64\clash-maid"
; 应用自己写入的开机自启和 URL scheme（crates/platform/src/autostart.rs、scheme.rs）
!define RUN_KEY "Software\Microsoft\Windows\CurrentVersion\Run"
!define APPROVED_KEY "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"
; gpui 为通知登记的 AUMID
!define AUMID_KEY "Software\Classes\AppUserModelId\${APP_ID}"
!define SERVICE_KEY "SYSTEM\CurrentControlSet\Services\clash-maid-service"
; 正式版的数据目录（crates/config/src/paths.rs），要在 current 上下文中取
!define DATA_DIR "$APPDATA\clash-maid"
!define COPYRIGHT "Copyright (C) 2026 The clash-maid contributors"
!define ERROR_ELEVATION_REQUIRED 740

; VT_LPWSTR 的 PROPVARIANT：类型、保留字段和字符串指针
!if ${NSIS_PTR_SIZE} > 4
  !define PROPVARIANT_LPWSTR (&i2,&i6,p,&i8)
!else
  !define PROPVARIANT_LPWSTR (&i2,&i6,p,&i4)
!endif

Name "${APP_NAME}"
OutFile "${OUTFILE}"
; 不设 InstallDir：.onInit 中 $INSTDIR 不为空就说明命令行用 /D= 指定了位置
BrandingText "${APP_NAME} ${VERSION}"

; 1 为所有用户安装
Var AllUsers
; 1 当前进程有管理员权限
Var Elevated
; 1 命令行用 /ALLUSERS 或 /CURRENTUSER 指定了安装方式，不再询问
Var ScopeFixed
; 1 命令行用 /D= 指定了位置
Var CustomDir
; 升级时是原来的安装位置，否则为空
Var Upgrade
Var ScopeUserRadio
Var ScopeAllRadio

!define MUI_ICON "${ICON}"
!define MUI_UNICON "${ICON}"
!define MUI_WELCOMEFINISHPAGE_BITMAP "${WIZARD}"
!define MUI_WELCOMEFINISHPAGE_BITMAP_STRETCH AspectFitHeight
!define MUI_ABORTWARNING
!define MUI_COMPONENTSPAGE_NODESC
!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_FUNCTION RunApp

; 选择安装方式；升级时沿用原来的方式
Page custom ScopePage ScopeLeave
!define MUI_PAGE_CUSTOMFUNCTION_SHOW ComponentsShow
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

LangString ScopeTitle ${LANG_ENGLISH} "Choose Users"
LangString ScopeTitle ${LANG_SIMPCHINESE} "选择用户"
LangString ScopeSubtitle ${LANG_ENGLISH} "Choose who can use ${APP_NAME} on this computer."
LangString ScopeSubtitle ${LANG_SIMPCHINESE} "选择这台电脑上哪些用户可以使用 ${APP_NAME}。"
LangString ScopeUser ${LANG_ENGLISH} "Only for me"
LangString ScopeUser ${LANG_SIMPCHINESE} "仅为我安装"
LangString ScopeUserText ${LANG_ENGLISH} "Installs to your user folder. No administrator permission is needed."
LangString ScopeUserText ${LANG_SIMPCHINESE} "安装到你的用户文件夹，不需要管理员权限。"
LangString ScopeAll ${LANG_ENGLISH} "For all users of this computer"
LangString ScopeAll ${LANG_SIMPCHINESE} "为这台电脑的所有用户安装"
LangString ScopeAllText ${LANG_ENGLISH} "Installs to Program Files. This needs administrator permission."
LangString ScopeAllText ${LANG_SIMPCHINESE} "安装到 Program Files，需要管理员权限。"
LangString AdminNeeded ${LANG_ENGLISH} "Installing or removing ${APP_NAME} for all users needs administrator permission."
LangString AdminNeeded ${LANG_SIMPCHINESE} "为所有用户安装或卸载 ${APP_NAME} 需要管理员权限。"
LangString DesktopShortcut ${LANG_ENGLISH} "Desktop shortcut"
LangString DesktopShortcut ${LANG_SIMPCHINESE} "桌面快捷方式"
LangString UserData ${LANG_ENGLISH} "Delete profiles, settings and logs"
LangString UserData ${LANG_SIMPCHINESE} "删除订阅、设置和日志"
LangString Unsupported ${LANG_ENGLISH} "${APP_NAME} needs Windows 10 version 1803 or later on ${ARCH}."
LangString Unsupported ${LANG_SIMPCHINESE} "${APP_NAME} 需要 ${ARCH} 的 Windows 10 1803 或更高版本。"
LangString StillRunning ${LANG_ENGLISH} "${APP_NAME} is still running. Quit it from the tray menu, then click Retry."
LangString StillRunning ${LANG_SIMPCHINESE} "${APP_NAME} 仍在运行。请从托盘菜单退出它，然后点击“重试”。"
LangString RemoveService ${LANG_ENGLISH} "The TUN service is installed. Remove it as well? This needs administrator permission."
LangString RemoveService ${LANG_SIMPCHINESE} "已安装 TUN 服务，是否一并卸载？这需要管理员权限。"
LangString ServiceLeft ${LANG_ENGLISH} "The TUN service was not removed. To remove it later, run $\"$PROGRAMFILES64\clash-maid-service\${SERVICE_EXE} uninstall$\" as administrator."
LangString ServiceLeft ${LANG_SIMPCHINESE} "TUN 服务没有卸载。以后可以以管理员身份运行 $\"$PROGRAMFILES64\clash-maid-service\${SERVICE_EXE} uninstall$\" 卸载它。"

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
    !insertmacro CHECK_LOCKED "$INSTDIR\cores\maid-mihomo.exe"
    !insertmacro CHECK_LOCKED "$INSTDIR\cores\maid-mihomo-alpha.exe"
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
  ${IfThen} $Upgrade != "" ${|} Abort ${|}
FunctionEnd

; UAC 下没有提权的管理员也返回 User
!macro DETECT_ELEVATED
  UserInfo::GetAccountType
  Pop $0
  ${If} $0 == "Admin"
    StrCpy $Elevated 1
  ${Else}
    StrCpy $Elevated 0
  ${EndIf}
!macroend

; 以管理员身份运行 exe（带上参数）并退出当前进程；用户在 UAC 中取消时设置错误标志后返回。
; 静默运行时没有界面可以等用户确认，以 740 退出，由调用方在管理员命令行中重新运行
!macro RELAUNCH_ELEVATED exe params
  ${If} ${Silent}
    SetErrorLevel ${ERROR_ELEVATION_REQUIRED}
    Quit
  ${EndIf}
  ClearErrors
  ExecShell "runas" "${exe}" "${params}"
  ${IfNot} ${Errors}
    Quit
  ${EndIf}
!macroend

; 按 $AllUsers 设置 shell 上下文（快捷方式、SHCTX）；位置还是默认值时换成这种方式的默认位置，
; 命令行指定的位置和升级时原来的位置不变
Function ApplyScope
  SetShellVarContext current
  StrCpy $0 "${USER_DIR}"
  StrCpy $1 "${MACHINE_DIR}"
  ${If} $AllUsers = 1
    SetShellVarContext all
  ${EndIf}
  ${If} $CustomDir = 1
  ${OrIf} $Upgrade != ""
    Return
  ${EndIf}
  ${If} $INSTDIR == ""
  ${OrIf} $INSTDIR == $0
  ${OrIf} $INSTDIR == $1
    ${If} $AllUsers = 1
      StrCpy $INSTDIR $1
    ${Else}
      StrCpy $INSTDIR $0
    ${EndIf}
  ${EndIf}
FunctionEnd

Function ScopePage
  ${IfThen} $Upgrade != "" ${|} Abort ${|}
  ${IfThen} $ScopeFixed = 1 ${|} Abort ${|}
  !insertmacro MUI_HEADER_TEXT "$(ScopeTitle)" "$(ScopeSubtitle)"
  nsDialogs::Create 1018
  Pop $0
  ${NSD_CreateFirstRadioButton} 0 0 100% 12u "$(ScopeUser)"
  Pop $ScopeUserRadio
  ${NSD_CreateLabel} 12u 14u -12u 20u "$(ScopeUserText)"
  Pop $0
  ${NSD_CreateRadioButton} 0 40u 100% 12u "$(ScopeAll)"
  Pop $ScopeAllRadio
  ${NSD_CreateLabel} 12u 54u -12u 20u "$(ScopeAllText)"
  Pop $0
  ${If} $AllUsers = 1
    ${NSD_Check} $ScopeAllRadio
  ${Else}
    ${NSD_Check} $ScopeUserRadio
  ${EndIf}
  ${NSD_OnClick} $ScopeUserRadio ScopeClicked
  ${NSD_OnClick} $ScopeAllRadio ScopeClicked
  Push $ScopeAllRadio
  Call ScopeClicked
  nsDialogs::Show
FunctionEnd

; 选了所有用户、又还没有提权时，“下一步”按钮上显示 UAC 盾牌
Function ScopeClicked
  Pop $0
  ${NSD_GetState} $ScopeAllRadio $0
  GetDlgItem $1 $HWNDPARENT 1
  ${If} $0 = ${BST_CHECKED}
  ${AndIf} $Elevated = 0
    SendMessage $1 ${BCM_SETSHIELD} 0 1
  ${Else}
    SendMessage $1 ${BCM_SETSHIELD} 0 0
  ${EndIf}
FunctionEnd

Function ScopeLeave
  ${NSD_GetState} $ScopeAllRadio $0
  ${If} $0 = ${BST_CHECKED}
    StrCpy $AllUsers 1
  ${Else}
    StrCpy $AllUsers 0
  ${EndIf}
  ; 去掉盾牌，后面的页面也用这个按钮
  GetDlgItem $1 $HWNDPARENT 1
  SendMessage $1 ${BCM_SETSHIELD} 0 0
  ${If} $AllUsers = 1
  ${AndIf} $Elevated = 0
    ${If} $CustomDir = 1
      !insertmacro RELAUNCH_ELEVATED "$EXEPATH" "/ALLUSERS /D=$INSTDIR"
    ${Else}
      !insertmacro RELAUNCH_ELEVATED "$EXEPATH" "/ALLUSERS"
    ${EndIf}
    ; 用户取消了 UAC，留在这一页
    Abort
  ${EndIf}
  Call ApplyScope
FunctionEnd

; 跳过了选择方式的页面时这是第一页，返回会退出安装程序
Function ComponentsShow
  ${If} $Upgrade != ""
  ${OrIf} $ScopeFixed = 1
    GetDlgItem $0 $HWNDPARENT 3
    EnableWindow $0 0
  ${EndIf}
FunctionEnd

; 有管理员权限时交给资源管理器启动，程序才以用户的普通权限运行
Function RunApp
  ${If} $Elevated = 1
    Exec '"$WINDIR\explorer.exe" "$INSTDIR\${APP_EXE}"'
  ${Else}
    Exec '"$INSTDIR\${APP_EXE}"'
  ${EndIf}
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
  Delete "$INSTDIR\cores\mihomo.exe"
  Delete "$INSTDIR\cores\mihomo-alpha.exe"
  File "${SOURCE}\cores\maid-mihomo.exe"
  !if /FileExists "${SOURCE}\cores\maid-mihomo-alpha.exe"
    File "${SOURCE}\cores\maid-mihomo-alpha.exe"
  !else
    Delete "$INSTDIR\cores\maid-mihomo-alpha.exe"
  !endif
  SetOutPath "$INSTDIR"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  Push "$SMPROGRAMS\${SHORTCUT}"
  Call WriteShortcut

  WriteRegStr SHCTX "${UNINSTALL_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr SHCTX "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr SHCTX "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\${APP_EXE},0"
  WriteRegStr SHCTX "${UNINSTALL_KEY}" "Publisher" "The clash-maid contributors"
  WriteRegStr SHCTX "${UNINSTALL_KEY}" "URLInfoAbout" "${HOMEPAGE}"
  WriteRegStr SHCTX "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr SHCTX "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr SHCTX "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD SHCTX "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD SHCTX "${UNINSTALL_KEY}" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  WriteRegDWORD SHCTX "${UNINSTALL_KEY}" "EstimatedSize" $0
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
  ; GPUI 要用 IDXGIFactory6，Windows 10 1803 起才有
  ${OrIfNot} ${AtLeastBuild} 17134
    MessageBox MB_OK|MB_ICONSTOP "$(Unsupported)" /SD IDOK
    Abort
  ${EndIf}
  SetRegView 64
  !insertmacro DETECT_ELEVATED
  ${IfThen} $INSTDIR != "" ${|} StrCpy $CustomDir 1 ${|}
  ${GetParameters} $R0
  ClearErrors
  ${GetOptions} $R0 "/ALLUSERS" $0
  ${IfNot} ${Errors}
    StrCpy $AllUsers 1
    StrCpy $ScopeFixed 1
  ${EndIf}
  ClearErrors
  ${GetOptions} $R0 "/CURRENTUSER" $0
  ${IfNot} ${Errors}
    StrCpy $AllUsers 0
    StrCpy $ScopeFixed 1
  ${EndIf}

  ; 已经安装过时沿用原来的方式和位置。没有指定方式时先找当前用户的安装
  ${If} $ScopeFixed = 1
    ${If} $AllUsers = 1
      ReadRegStr $Upgrade HKLM "${UNINSTALL_KEY}" "InstallLocation"
    ${Else}
      ReadRegStr $Upgrade HKCU "${UNINSTALL_KEY}" "InstallLocation"
    ${EndIf}
  ${Else}
    ReadRegStr $Upgrade HKCU "${UNINSTALL_KEY}" "InstallLocation"
    ${If} $Upgrade == ""
      ReadRegStr $Upgrade HKLM "${UNINSTALL_KEY}" "InstallLocation"
      ${IfThen} $Upgrade != "" ${|} StrCpy $AllUsers 1 ${|}
    ${EndIf}
  ${EndIf}
  ${If} $Upgrade != ""
  ${AndIf} $CustomDir <> 1
    StrCpy $INSTDIR $Upgrade
  ${EndIf}

  ; 指定了为所有用户安装，或者要升级的是为所有用户的安装
  ${If} $AllUsers = 1
  ${AndIf} $Elevated = 0
    ${If} $CustomDir = 1
      !insertmacro RELAUNCH_ELEVATED "$EXEPATH" "/ALLUSERS /D=$INSTDIR"
    ${Else}
      !insertmacro RELAUNCH_ELEVATED "$EXEPATH" "/ALLUSERS"
    ${EndIf}
    MessageBox MB_OK|MB_ICONSTOP "$(AdminNeeded)"
    Quit
  ${EndIf}
  Call ApplyScope

  ; 升级时，用户删掉的桌面快捷方式不再建回来
  ${If} $Upgrade != ""
  ${AndIfNot} ${FileExists} "$DESKTOP\${SHORTCUT}"
    !insertmacro UnselectSection ${SecDesktop}
  ${EndIf}
FunctionEnd

; 卸载程序就在安装目录中，HKLM 中登记的是这个目录时就是为所有用户安装的
Function un.onInit
  SetRegView 64
  ReadRegStr $0 HKLM "${UNINSTALL_KEY}" "InstallLocation"
  ${If} $0 == $INSTDIR
    StrCpy $AllUsers 1
    !insertmacro DETECT_ELEVATED
    ${If} $Elevated = 0
      ; 现在运行的是临时目录中的副本，要重新运行安装目录中的卸载程序
      !insertmacro RELAUNCH_ELEVATED "$INSTDIR\uninstall.exe" ""
      MessageBox MB_OK|MB_ICONSTOP "$(AdminNeeded)"
      Quit
    ${EndIf}
    SetShellVarContext all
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
  !insertmacro REMOVE_SCHEME "clash-maid"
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
  Delete "$INSTDIR\cores\maid-mihomo.exe"
  Delete "$INSTDIR\cores\maid-mihomo-alpha.exe"
  Delete "$INSTDIR\cores\mihomo.exe"
  Delete "$INSTDIR\cores\mihomo-alpha.exe"
  RMDir "$INSTDIR\cores"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  DeleteRegKey SHCTX "${UNINSTALL_KEY}"
SectionEnd

; 默认保留。只删除运行卸载程序的用户的数据；环境变量 CLASH_MAID_DATA_DIR 指定的目录和便携版的数据不归这里管
Section /o "un.$(UserData)" UnSecData
  SetShellVarContext current
  RMDir /r "${DATA_DIR}"
SectionEnd
