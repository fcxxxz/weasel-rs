!ifndef WEASEL_UIACCESS_NSH
!define WEASEL_UIACCESS_NSH
Var UseUiAccess

; Run outside NSIS's plugin directory: System.dll is not a .NET assembly.
!macro CleanupUiAccessCertificate RECEIPT
  InitPluginsDir
  SetOutPath "$PLUGINSDIR"
  File "${PROJECT_ROOT}\scripts\sign-renderer.ps1"
  SetOutPath "$SYSDIR"
  nsExec::ExecToStack /TIMEOUT=120000 '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$PLUGINSDIR\sign-renderer.ps1" -Mode Cleanup -CertificatePath "${RECEIPT}"'
  Pop $0
  Pop $1
  SetOutPath "$INSTDIR"
  ${If} $0 != 0
    DetailPrint "UIAccess 证书清理失败（$0）：$1；证书记录：${RECEIPT}"
    MessageBox MB_OK|MB_ICONEXCLAMATION "无法移除本机 UIAccess 测试证书：$1$\r$\n证书记录：${RECEIPT}" /SD IDOK
  ${EndIf}
!macroend

Function PrepareUiAccessRenderer
  StrCpy $UseUiAccess 0
  ; UIAccess 只授予位于系统保护目录（Program Files、Windows 目录）内的程序，
  ; 其他位置即使签名也不会生效，不必为此向根证书库添加证书。
  Call InstallDirectoryIsSystemManaged
  ${If} $R8 == 0
    !insertmacro InstallLog "INFO: 安装目录不在系统保护位置，跳过 UIAccess 签名"
    Goto uiaccess_done
  ${EndIf}
  IfSilent uiaccess_silent uiaccess_ask
  uiaccess_silent:
    ; 无人值守安装不会弹窗询问：只有显式给出 /UIACCESS 才信任新的根证书。
    ${GetParameters} $R9
    ClearErrors
    ${GetOptions} $R9 "/UIACCESS" $R8
    ${IfNot} ${Errors}
      Goto sign_renderer
    ${EndIf}
    !insertmacro InstallLog "INFO: 无人值守安装未指定 /UIACCESS，使用普通 renderer"
    Goto uiaccess_done
  uiaccess_ask:
    MessageBox MB_YESNO|MB_ICONEXCLAMATION|MB_DEFBUTTON2 "是否为 renderer 创建并信任本机自签名证书？$\r$\n$\r$\n选择“是”可改善开始菜单等系统界面的候选框显示。安装器将向本机的受信任根证书库添加专用测试证书，并启用 renderer 的 UIAccess 权限（可跨权限级别访问界面）。签名后立即删除私钥，只保留公钥证书。$\r$\n$\r$\n选择“否”安装普通版本，不更改证书信任，但部分系统界面可能无法显示候选框。" /SD IDNO IDYES sign_renderer IDNO uiaccess_done
  sign_renderer:
  SetOutPath "$PLUGINSDIR"
  ClearErrors
  File "${PROJECT_ROOT}\scripts\sign-renderer.ps1"
  File /oname=renderer-uiaccess.exe "${NATIVE_RELEASE}\uiaccess\weasel-renderer.exe"
  ${If} ${Errors}
    Abort
  ${EndIf}
  SetOutPath "$SYSDIR"
  nsExec::ExecToStack '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$PLUGINSDIR\sign-renderer.ps1" -Mode Sign -RendererPath "$PLUGINSDIR\renderer-uiaccess.exe" -CertificatePath "$PLUGINSDIR\new-uiaccess.cer"'
  Pop $0
  Pop $1
  !insertmacro InstallLog "INFO: UIAccess 签名（$0）：$1"
  SetOutPath "$INSTDIR"
  ${If} $0 == 2
    MessageBox MB_OK|MB_ICONSTOP "无法确认签名私钥已删除。请按日志中的证书指纹检查本机个人证书及私钥。$\r$\n$1" /SD IDOK
  ${EndIf}
  ${If} $0 != 0
    !insertmacro CleanupUiAccessCertificate "$PLUGINSDIR\new-uiaccess.cer"
    ${If} $0 != 0
      Abort
    ${EndIf}
    MessageBox MB_OK|MB_ICONEXCLAMATION "UIAccess 签名失败，将安装普通 renderer。$\r$\n请查看安装日志。" /SD IDOK
    Goto uiaccess_done
  ${EndIf}
  ClearErrors
  CopyFiles /SILENT "$PLUGINSDIR\renderer-uiaccess.exe" "$StageRoot\weasel-renderer.exe"
  ${If} ${Errors}
    Abort
  ${EndIf}
  StrCpy $UseUiAccess 1
  uiaccess_done:
  ClearErrors
FunctionEnd

; 重新安装会签发新的 UIAccess 证书。清除本安装器此前签发、仍受信任的同类证书，
; 包括旧版本没有留下证书副本的那些；本次刚签发的证书除外。
Function RemovePreviousUiAccessTrust
  InitPluginsDir
  SetOutPath "$PLUGINSDIR"
  File "${PROJECT_ROOT}\scripts\sign-renderer.ps1"
  SetOutPath "$SYSDIR"
  ${If} $UseUiAccess == 1
    nsExec::ExecToStack /TIMEOUT=120000 '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$PLUGINSDIR\sign-renderer.ps1" -Mode CleanupOrphans -KeepCertificatePath "$PLUGINSDIR\new-uiaccess.cer"'
  ${Else}
    nsExec::ExecToStack /TIMEOUT=120000 '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$PLUGINSDIR\sign-renderer.ps1" -Mode CleanupOrphans'
  ${EndIf}
  Pop $0
  Pop $1
  SetOutPath "$INSTDIR"
  ${If} $0 != 0
    !insertmacro InstallLog "WARN: 清理旧 UIAccess 证书失败（$0）：$1"
  ${ElseIf} $1 != ""
    !insertmacro InstallLog "INFO: 已清理旧 UIAccess 证书：$1"
  ${EndIf}
FunctionEnd

; 安装时保存的公钥证书副本（weasel-uiaccess.cer）指明了本机应移除信任的证书。
Function un.RemoveUiAccessTrust
  IfFileExists "$INSTDIR\weasel-uiaccess.cer" 0 uiaccess_trust_done
  !insertmacro CleanupUiAccessCertificate "$INSTDIR\weasel-uiaccess.cer"
  Delete "$INSTDIR\weasel-uiaccess.cer"
  uiaccess_trust_done:
FunctionEnd
!endif
