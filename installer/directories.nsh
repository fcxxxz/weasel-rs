; 安装目录与数据目录的识别、校验和权限处理。安装器与卸载器共用同一套路径检查。
; 用到的变量在 weasel-rs.nsi 中声明。
!include nsDialogs.nsh

!ifndef WEASEL_DIRECTORIES_NSH
!define WEASEL_DIRECTORIES_NSH

!macro WEASEL_DIRECTORY_FUNCTIONS UN
  ; 去掉路径两端的引号和结尾的反斜杠（磁盘根目录除外）。输入输出都是 $R9。
  Function ${UN}NormalizeDirectory
    StrLen $R7 $R9
    ${If} $R7 > 1
      StrCpy $R6 $R9 1
      StrCpy $R5 $R9 1 -1
      ${If} $R6 == '"'
      ${AndIf} $R5 == '"'
        StrCpy $R9 $R9 -1
        StrCpy $R9 $R9 "" 1
      ${EndIf}
    ${EndIf}
    StrLen $R7 $R9
    ${If} $R7 > 3
      StrCpy $R6 $R9 1 -1
      ${If} $R6 == '\'
        StrCpy $R9 $R9 -1
      ${EndIf}
    ${EndIf}
  FunctionEnd

  ; 路径必须是本地磁盘上的绝对路径：盘符、冒号、反斜杠，至少 4 个字符（即不是磁盘
  ; 根目录），且不含会破坏命令行的字符。结果写入 $R8（1 = 合法）。
  Function ${UN}DirectoryIsWellFormed
    StrCpy $R8 0
    StrLen $R7 $R9
    ${If} $R7 < 4
      Return
    ${EndIf}
    StrCpy $R6 $R9 1
    ${If} $R6 S>= "A"
    ${AndIf} $R6 S<= "Z"
      Goto wellformed_letter
    ${EndIf}
    ${If} $R6 S>= "a"
    ${AndIf} $R6 S<= "z"
      Goto wellformed_letter
    ${EndIf}
    Return
    wellformed_letter:
    StrCpy $R6 $R9 1 1
    ${If} $R6 != ":"
      Return
    ${EndIf}
    StrCpy $R6 $R9 1 2
    ${If} $R6 != '\'
      Return
    ${EndIf}
    StrCpy $R5 0
    wellformed_scan:
      StrCpy $R6 $R9 1 $R5
      StrCmp $R6 "" wellformed_valid
      StrCmp $R6 '"' wellformed_invalid
      StrCmp $R6 '*' wellformed_invalid
      StrCmp $R6 '?' wellformed_invalid
      StrCmp $R6 '<' wellformed_invalid
      StrCmp $R6 '>' wellformed_invalid
      StrCmp $R6 '|' wellformed_invalid
      IntOp $R5 $R5 + 1
      Goto wellformed_scan
    wellformed_invalid:
      Return
    wellformed_valid:
      StrCpy $R8 1
  FunctionEnd

  ; 系统目录和用户配置目录不能作为安装目录或数据目录。结果写入 $R8（1 = 受保护）。
  Function ${UN}DirectoryIsProtected
    StrCpy $R8 0
    ${If} $R9 == "$WINDIR"
    ${OrIf} $R9 == "$WINDIR\System32"
    ${OrIf} $R9 == "$WINDIR\SysWOW64"
    ${OrIf} $R9 == "$SYSDIR"
    ${OrIf} $R9 == "$PROGRAMFILES64"
    ${OrIf} $R9 == "$PROGRAMFILES32"
    ${OrIf} $R9 == "$APPDATA"
    ${OrIf} $R9 == "$LOCALAPPDATA"
    ${OrIf} $R9 == "$PROFILE"
    ${OrIf} $R9 == "$DESKTOP"
    ${OrIf} $R9 == "$TEMP"
    ${OrIf} $R9 == "$STARTMENU"
    ${OrIf} $R9 == "$SMPROGRAMS"
    ${OrIf} $R9 == "$SMSTARTUP"
    ${OrIf} $R9 == "$COMMONDESKTOP"
      StrCpy $R8 1
    ${EndIf}
  FunctionEnd
!macroend

!insertmacro WEASEL_DIRECTORY_FUNCTIONS ""
!insertmacro WEASEL_DIRECTORY_FUNCTIONS "un."

; 系统保护的安装位置：Program Files 与 Windows 目录。只有这里的程序才能获得
; UIAccess。检查 $INSTDIR，结果写入 $R8（1 = 受系统保护）。
Function InstallDirectoryIsSystemManaged
  StrCpy $R8 0
  StrLen $R7 "$PROGRAMFILES64\"
  StrCpy $R6 $INSTDIR $R7
  StrCmp $R6 "$PROGRAMFILES64\" system_managed
  StrLen $R7 "$PROGRAMFILES32\"
  StrCpy $R6 $INSTDIR $R7
  StrCmp $R6 "$PROGRAMFILES32\" system_managed
  StrLen $R7 "$WINDIR\"
  StrCpy $R6 $INSTDIR $R7
  StrCmp $R6 "$WINDIR\" system_managed
  Return
  system_managed:
    StrCpy $R8 1
FunctionEnd

; 校验 $INSTDIR。合法时 $R8 = 1；否则 $R8 = 0，$DirectoryProblem 为问题编号：
; 1 = 不是有效的绝对路径，2 = 系统或用户目录，3 = 不是空目录。
Function CheckInstallDirectory
  StrCpy $R9 $INSTDIR
  Call NormalizeDirectory
  StrCpy $INSTDIR $R9
  StrCpy $DirectoryProblem 1
  Call DirectoryIsWellFormed
  ${If} $R8 == 0
    Goto install_directory_verdict
  ${EndIf}
  StrCpy $DirectoryProblem 2
  Call DirectoryIsProtected
  ${If} $R8 == 1
    Goto install_directory_verdict
  ${EndIf}
  ; 系统保护目录之外的目录会被收紧权限，所以它必须是空的，不能放有用户自己的文件。
  Call InstallDirectoryIsSystemManaged
  StrCpy $DirectoryProblem 0
  ${If} $R8 == 0
  ${AndIf} $INSTDIR != $InstalledDir
    ; “浏览”中新建的空文件夹已经存在，不能仅用通配符判断是否为空。
    IfFileExists "$INSTDIR" 0 install_directory_verdict
    StrCpy $DirectoryProblem 3
    ClearErrors
    ${GetFileAttributes} "$INSTDIR" "REPARSE_POINT" $R7
    IfErrors install_directory_verdict
    StrCmp $R7 1 install_directory_verdict
    StrCpy $R6 $INSTDIR
    System::Call 'shlwapi::PathIsDirectoryEmptyW(w R6) i.R7'
    StrCmp $R7 1 0 install_directory_verdict
    StrCpy $DirectoryProblem 0
  ${EndIf}
  install_directory_verdict:
    ; 各检查函数都借用 $R8，合法与否只由问题编号决定。
    ${If} $DirectoryProblem == 0
      StrCpy $R8 1
    ${Else}
      StrCpy $R8 0
    ${EndIf}
FunctionEnd

Function ReportInstallDirectoryProblem
  ${If} $DirectoryProblem == 2
    MessageBox MB_OK|MB_ICONSTOP "$INSTDIR 是系统目录或用户目录，不能作为安装目录。请选择其他位置。" /SD IDOK
  ${ElseIf} $DirectoryProblem == 3
    MessageBox MB_OK|MB_ICONSTOP "无法使用 $INSTDIR。安装器需要更改此文件夹的写入权限，只能选择空文件夹，且不能是目录链接。$\r$\n$\r$\n请换一个空目录，或保持默认的安装位置。" /SD IDOK
  ${Else}
    MessageBox MB_OK|MB_ICONSTOP "请点“浏览”选择本地磁盘上的文件夹，不能直接选择磁盘根目录。" /SD IDOK
  ${EndIf}
FunctionEnd

; 升级必须沿用登记的安装目录，直接跳过目录页。
Function DirectoryPre
  ${If} $InstalledDir != ""
    Abort
  ${EndIf}
FunctionEnd

Function DirectoryLeave
  Call CheckInstallDirectory
  ${If} $R8 == 0
    Call ReportInstallDirectoryProblem
    Abort
  ${EndIf}
  Call InstallDirectoryIsSystemManaged
  ${If} $R8 == 0
    MessageBox MB_YESNO|MB_ICONEXCLAMATION|MB_DEFBUTTON2 "$INSTDIR 不在 Program Files 中。$\r$\n$\r$\n安装器会把这个目录的写权限收归管理员，但保护强度仍不及系统保护目录：以你的账户运行的其他程序有可能替换输入法文件。候选框也无法在开始菜单等系统界面中显示。$\r$\n$\r$\n仍要安装到这个目录吗？" /SD IDYES IDYES directory_accepted
    Abort
    directory_accepted:
  ${EndIf}
FunctionEnd

; 取得桌面外壳进程（Explorer）所属用户的 SID。安装器以管理员身份运行时，HKCU 可能
; 属于仅为提权而输入的另一个账户；通过 HKU\<SID> 才能读到正在使用桌面的用户的设置。
; System 插件调用的返回值必须指定输出变量，否则会被压入 NSIS 栈。
Function GetDesktopUserSid
  StrCpy $DesktopUserSid ""
  System::Call 'user32::GetShellWindow() p.r0'
  StrCmp $0 0 desktop_sid_done
  System::Call 'user32::GetWindowThreadProcessId(p r0, *i .r1) i.r4'
  StrCmp $1 0 desktop_sid_done
  System::Call 'kernel32::OpenProcess(i 0x1000, i 0, i r1) p.r2'
  StrCmp $2 0 desktop_sid_done
  System::Call 'kernel32::OpenProcessToken(p r2, i 8, *p .r3) i.r4'
  StrCmp $4 0 desktop_sid_close_process
  ; 512 字节：先放 TOKEN_USER，之后放 SID 字符串的副本（SID 字符串最长 184 个字符）。
  System::Alloc 512
  Pop $5
  StrCmp $5 0 desktop_sid_close_token
  ; TOKEN_USER：缓冲区开头是 SID 指针。
  System::Call 'advapi32::GetTokenInformation(p r3, i 1, p r5, i 512, *i .r6) i.r4'
  StrCmp $4 0 desktop_sid_free_buffer
  System::Call '*$5(p .r7)'
  System::Call 'advapi32::ConvertSidToStringSidW(p r7, *p .r8) i.r4'
  StrCmp $4 0 desktop_sid_free_buffer
  ; System 插件读取内存块时按声明的大小整块拷贝。ConvertSidToStringSidW 分配的字符串只有
  ; 几十个字节，按 &w1024 去读会越过它的末尾，偶尔读到未提交的页而崩溃。所以先用
  ; lstrcpyW（遇到结尾符停止）把字符串复制进自己的缓冲区，再按缓冲区的实际大小读取。
  System::Call 'kernel32::lstrcpyW(p r5, p r8) p.r4'
  StrCmp $4 0 desktop_sid_free_buffer
  System::Call '*$5(&w256 .r9)'
  StrCpy $DesktopUserSid $9
  System::Call 'kernel32::LocalFree(p r8) p.r4'
  desktop_sid_free_buffer:
    System::Free $5
  desktop_sid_close_token:
    System::Call 'kernel32::CloseHandle(p r3) i.r4'
  desktop_sid_close_process:
    System::Call 'kernel32::CloseHandle(p r2) i.r4'
  desktop_sid_done:
    ClearErrors
FunctionEnd

; 数据目录初值：桌面用户已登记的目录，否则该用户的 %APPDATA%\Weasel-RS\Rime。
; 无人值守安装可用 /DATA= 覆盖。
Function ResolveUserDataDir
  StrCpy $DesktopAppData ""
  Call GetDesktopUserSid
  ${If} $DesktopUserSid != ""
    ReadRegStr $UserDataDir HKU "$DesktopUserSid\${PRODUCT_KEY}" "UserDataDir"
    ReadRegStr $DesktopAppData HKU "$DesktopUserSid\Volatile Environment" "APPDATA"
    ${If} $DesktopAppData == ""
      ReadRegStr $DesktopAppData HKLM "SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\$DesktopUserSid" "ProfileDirectory"
      ${If} $DesktopAppData != ""
        StrCpy $DesktopAppData "$DesktopAppData\AppData\Roaming"
      ${EndIf}
    ${EndIf}
  ${EndIf}
  ${If} $DesktopAppData == ""
    ; 读不到桌面用户的配置时（例如没有交互桌面），退回安装进程所属用户的目录。
    ReadRegStr $UserDataDir HKCU "${PRODUCT_KEY}" "UserDataDir"
    SetShellVarContext current
    StrCpy $DesktopAppData "$APPDATA"
    SetShellVarContext all
  ${EndIf}
  ${If} $UserDataDir == ""
    StrCpy $UserDataDir "$DesktopAppData\Weasel-RS\Rime"
  ${EndIf}
  ${GetParameters} $R9
  ClearErrors
  ${GetOptions} $R9 "/DATA=" $R8
  ${IfNot} ${Errors}
    StrCpy $UserDataDir "$R8"
  ${EndIf}
  StrCpy $R9 $UserDataDir
  Call NormalizeDirectory
  StrCpy $UserDataDir $R9
FunctionEnd

; 校验 $UserDataDir。合法时 $R8 = 1；否则 $R8 = 0，$DirectoryProblem 为问题编号：
; 1 = 不是有效的绝对路径，2 = 系统或用户配置目录，3 = 位于安装目录内。
; 留空表示使用桌面用户的默认目录。
Function CheckDataDirectory
  ${If} $UserDataDir == ""
    StrCpy $UserDataDir "$DesktopAppData\Weasel-RS\Rime"
  ${EndIf}
  StrCpy $R9 $UserDataDir
  Call NormalizeDirectory
  StrCpy $UserDataDir $R9
  StrCpy $DirectoryProblem 1
  Call DirectoryIsWellFormed
  ${If} $R8 == 0
    Goto data_directory_verdict
  ${EndIf}
  StrCpy $DirectoryProblem 2
  Call DirectoryIsProtected
  ${If} $R8 == 1
    Goto data_directory_verdict
  ${EndIf}
  ${If} $DesktopAppData != ""
    ${GetParent} "$DesktopAppData" $R6
    ${If} $UserDataDir == $DesktopAppData
    ${OrIf} $UserDataDir == $R6
      Goto data_directory_verdict
    ${EndIf}
  ${EndIf}
  ; 安装目录只允许管理员写入，用户数据不能放在里面。
  StrCpy $DirectoryProblem 3
  StrLen $R6 "$INSTDIR\"
  StrLen $R5 $UserDataDir
  StrCpy $R9 $UserDataDir $R6
  ${If} $R5 >= $R6
  ${AndIf} $R9 == "$INSTDIR\"
    Goto data_directory_verdict
  ${EndIf}
  StrCmp $UserDataDir $INSTDIR data_directory_verdict 0
  StrCpy $DirectoryProblem 0
  data_directory_verdict:
    ; 各检查函数都借用 $R8，合法与否只由问题编号决定。
    ${If} $DirectoryProblem == 0
      StrCpy $R8 1
    ${Else}
      StrCpy $R8 0
    ${EndIf}
FunctionEnd

Function ReportDataDirectoryProblem
  ${If} $DirectoryProblem == 2
    MessageBox MB_OK|MB_ICONSTOP "$UserDataDir 是系统目录或用户配置目录，不能作为数据目录。请选择其他位置。" /SD IDOK
  ${ElseIf} $DirectoryProblem == 3
    MessageBox MB_OK|MB_ICONSTOP "数据目录不能位于安装目录（$INSTDIR）内。请选择其他位置。" /SD IDOK
  ${Else}
    MessageBox MB_OK|MB_ICONSTOP "请点“浏览”选择本地磁盘上的数据文件夹，不能直接选择磁盘根目录。" /SD IDOK
  ${EndIf}
FunctionEnd

; 无人值守安装没有向导页，目录只能来自 /D=、/DATA= 和登记，在这里统一校验。
Function ValidateSilentDirectories
  Call CheckInstallDirectory
  ${If} $R8 == 0
    MessageBox MB_OK|MB_ICONSTOP "安装目录无效（$INSTDIR）。请用 /D= 指定本地磁盘上的绝对路径：不能是磁盘根目录或系统目录；不在 Program Files 中时必须是空目录。" /SD IDOK
    SetErrorLevel 1
    Quit
  ${EndIf}
  Call CheckDataDirectory
  ${If} $R8 == 0
    MessageBox MB_OK|MB_ICONSTOP "数据目录无效（$UserDataDir）。请用 /DATA= 指定本地磁盘上的绝对路径：不能是磁盘根目录、系统目录，也不能位于安装目录内。" /SD IDOK
    SetErrorLevel 1
    Quit
  ${EndIf}
FunctionEnd

Function DataDirectoryCreate
  !insertmacro MUI_HEADER_TEXT "选择数据目录" "Rime 的用户词典和配置保存的位置"
  nsDialogs::Create 1018
  Pop $DataDialog
  ${If} $DataDialog == error
    MessageBox MB_OK|MB_ICONSTOP "无法打开数据目录选择页面，请重新运行安装程序。"
    SetErrorLevel 1
    Quit
  ${EndIf}
  ${NSD_CreateLabel} 0 0 100% 28u "这里保存当前用户的词典、输入方案和配置。保留当前目录即可，也可以点“浏览”选择其他文件夹。"
  Pop $0
  ${NSD_CreateText} 0 32u -74u 14u $UserDataDir
  Pop $DataDirEdit
  ${NSD_CreateButton} -66u 30u 66u 16u "浏览…"
  Pop $DataDirBrowse
  ${NSD_OnClick} $DataDirBrowse DataDirectoryBrowse
  ${If} $IsUpgrade == 1
    ${NSD_CreateButton} -66u 52u 66u 16u "恢复原目录"
  ${Else}
    ${NSD_CreateButton} -66u 52u 66u 16u "恢复默认"
  ${EndIf}
  Pop $0
  ${NSD_OnClick} $0 DataDirectoryReset
  ${NSD_CreateLabel} 0 78u 100% 42u "卸载会保留数据。更换目录不会自动复制原来的词典和配置。$\r$\n$\r$\n请选择程序安装目录以外、当前用户可以写入的文件夹。"
  Pop $0
  nsDialogs::Show
FunctionEnd

Function DataDirectoryReset
  Pop $0
  StrCpy $UserDataDir $InitialDataDir
  ${NSD_SetText} $DataDirEdit $UserDataDir
FunctionEnd

Function DataDirectoryBrowse
  Pop $0
  ${NSD_GetText} $DataDirEdit $0
  nsDialogs::SelectFolderDialog "选择 Rime 数据目录" $0
  Pop $0
  ${If} $0 != "error"
    StrCpy $UserDataDir $0
    ${NSD_SetText} $DataDirEdit $UserDataDir
  ${EndIf}
FunctionEnd

Function DataDirectoryLeave
  ${NSD_GetText} $DataDirEdit $UserDataDir
  Call CheckDataDirectory
  ${If} $R8 == 0
    Call ReportDataDirectoryProblem
    Abort
  ${EndIf}
  ${If} $IsUpgrade == 1
  ${AndIf} $UserDataDir != $InitialDataDir
    MessageBox MB_YESNO|MB_ICONEXCLAMATION|MB_DEFBUTTON2 "要更换数据目录吗？$\r$\n$\r$\n原目录：$InitialDataDir$\r$\n新目录：$UserDataDir$\r$\n$\r$\n原目录中的词典和配置会保留，但不会自动复制到新目录。选择“否”可返回并点“恢复原目录”。" IDYES data_directory_confirmed
    Abort
    data_directory_confirmed:
  ${EndIf}
FunctionEnd

; 安装目录不在系统保护位置时，由安装器收紧权限：所有者改为 Administrators，
; SYSTEM 和 Administrators 完全控制，普通用户只读。
Function HardenInstallDirectory
  !insertmacro InstallLog "INFO: 安装目录不在系统保护位置，正在收紧目录权限：$INSTDIR"
  SetOutPath "$SYSDIR"
  nsExec::ExecToLog '"$SYSDIR\icacls.exe" "$INSTDIR" /inheritance:r /grant:r *S-1-5-18:(OI)(CI)F *S-1-5-32-544:(OI)(CI)F *S-1-5-32-545:(OI)(CI)RX /Q'
  Pop $0
  StrCmp $0 0 0 acl_failed
  nsExec::ExecToLog '"$SYSDIR\icacls.exe" "$INSTDIR" /setowner *S-1-5-32-544 /Q'
  Pop $0
  StrCmp $0 0 0 acl_failed
  SetOutPath "$INSTDIR"
  Return
  acl_failed:
    SetOutPath "$INSTDIR"
    !insertmacro InstallLog "ERROR: 无法收紧安装目录权限（icacls 退出码 $0）"
    MessageBox MB_OK|MB_ICONSTOP "无法设置安装目录 $INSTDIR 的访问权限，安装已停止。" /SD IDOK
    SetErrorLevel 1
    Abort
FunctionEnd
!endif
