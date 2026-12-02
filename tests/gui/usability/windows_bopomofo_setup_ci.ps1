$ErrorActionPreference = 'Continue'
New-Item -ItemType Directory -Force -Path ci-hosted-bopomofo | Out-Null
$log = @()
$log += "=== BEFORE Get-WinUserLanguageList ==="
$log += (Get-WinUserLanguageList | Out-String)
$log += "=== BEFORE Capabilities zh-TW ==="
$log += (Get-WindowsCapability -Online -Name 'Language.*zh-TW*' -ErrorAction Continue | Select-Object Name, State | Out-String)
$log += "=== BEFORE Capabilities Hant Fonts ==="
$log += (Get-WindowsCapability -Online -Name 'Language.Fonts.Hant*' -ErrorAction Continue | Select-Object Name, State | Out-String)
$log += "=== BEFORE Registry CTF TIP Bopomofo ==="
$log += (Test-Path 'HKLM:\SOFTWARE\Microsoft\CTF\TIP\{B115690A-EA02-48D5-A231-E3578D2FDF80}').ToString()

try {
    $log += "=== Try Install-Language zh-TW ==="
    Install-Language -Language zh-TW -CopyToSettings -ErrorAction Stop | Out-String | ForEach-Object { $log += $_ }
} catch {
    $log += "Install-Language ERROR: $($_.Exception.Message)"
}

foreach ($cap in @('Language.Basic~~~zh-TW~0.0.1.0', 'Language.Fonts.Hant~~~und-HANT~0.0.1.0')) {
    try {
        $log += "=== Try Add-WindowsCapability $cap ==="
        Add-WindowsCapability -Online -Name $cap -ErrorAction Stop | Out-String | ForEach-Object { $log += $_ }
    } catch {
        $log += "Add-WindowsCapability $cap ERROR: $($_.Exception.Message)"
    }
}

try {
    $langs = Get-WinUserLanguageList
    $zh = New-WinUserLanguageList -Language 'zh-Hant-TW'
    $zh[0].InputMethodTips.Clear()
    $zh[0].InputMethodTips.Add('0404:{B115690A-EA02-48D5-A231-E3578D2FDF80}{B2F9C502-1742-11D4-9790-0080C882687E}') | Out-Null
    $merged = @($langs) + @($zh[0])
    Set-WinUserLanguageList $merged -Force -ErrorAction Stop
    $log += "Set-WinUserLanguageList zh-Hant-TW + Bopomofo succeeded"
} catch {
    $log += "Set-WinUserLanguageList ERROR: $($_.Exception.Message)"
}

$log += "=== AFTER Get-WinUserLanguageList ==="
$log += (Get-WinUserLanguageList | Out-String)
$log += "=== AFTER Registry CTF TIP Bopomofo ==="
$log += (Test-Path 'HKLM:\SOFTWARE\Microsoft\CTF\TIP\{B115690A-EA02-48D5-A231-E3578D2FDF80}').ToString()

$cs = @'
using System;
using System.Runtime.InteropServices;
public class TsfProbe {
  [StructLayout(LayoutKind.Sequential)]
  public struct TF_INPUTPROCESSORPROFILE {
    public uint dwProfileType; public ushort langid; public Guid clsid; public Guid guidProfile;
    public Guid catid; public IntPtr hklSubstitute; public uint dwCaps; public IntPtr hkl; public uint dwFlags;
  }
  [ComImport, Guid("71C6E74C-0F28-11D8-A82A-00065B84435C"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
  interface ITfInputProcessorProfileMgr {
    int RegisterProfile(ref Guid rclsid, ushort langid, ref Guid guidProfile, string pchDesc, uint cchDesc, string pchIconFile, uint cchFile, uint uIconIndex, IntPtr hklsubstitute, uint dwPreferredLayout, bool bEnabledByDefault, uint dwFlags);
    int UnregisterProfile(ref Guid rclsid, ushort langid, ref Guid guidProfile, uint dwFlags);
    int ActivateProfile(uint dwProfileType, ushort langid, ref Guid clsid, ref Guid guidProfile, IntPtr hkl, uint dwFlags);
    int DeactivateProfile(uint dwProfileType, ushort langid, ref Guid clsid, ref Guid guidProfile, IntPtr hkl, uint dwFlags);
    int GetProfile(uint dwProfileType, ushort langid, ref Guid clsid, ref Guid guidProfile, IntPtr hkl, out TF_INPUTPROCESSORPROFILE pProfile);
  }
  public static string CheckBopomofo() {
    var clsidMgr = new Guid("33C53A50-F456-4884-B049-85FD643ECFED");
    var tip = new Guid("B115690A-EA02-48D5-A231-E3578D2FDF80");
    var profile = new Guid("B2F9C502-1742-11D4-9790-0080C882687E");
    var mgrType = Type.GetTypeFromCLSID(clsidMgr);
    var mgr = (ITfInputProcessorProfileMgr)Activator.CreateInstance(mgrType);
    TF_INPUTPROCESSORPROFILE p;
    int hr = mgr.GetProfile(1, 0x0404, ref tip, ref profile, IntPtr.Zero, out p);
    return string.Format("GetProfile HR=0x{0:X8} dwCaps=0x{1:X} dwFlags=0x{2:X}", hr, p.dwCaps, p.dwFlags);
  }
}
'@
try {
    Add-Type -TypeDefinition $cs -ErrorAction Stop
    $log += "=== TSF ITfInputProcessorProfileMgr::GetProfile(0404, Bopomofo) ==="
    $log += [TsfProbe]::CheckBopomofo()
} catch {
    $log += "TsfProbe ERROR: $($_.Exception.Message)"
}

[System.IO.File]::WriteAllText((Join-Path (Resolve-Path ci-hosted-bopomofo) 'install_log.txt'), ($log -join "`n"), [System.Text.UTF8Encoding]::new($false))
Write-Output ($log -join "`n")
