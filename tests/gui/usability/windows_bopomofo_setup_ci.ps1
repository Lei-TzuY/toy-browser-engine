$ErrorActionPreference = 'Continue'
New-Item -ItemType Directory -Force -Path ci-hosted-bopomofo | Out-Null
$logFile = Join-Path (Resolve-Path ci-hosted-bopomofo) 'install_log.txt'
if (Test-Path $logFile) { Remove-Item -Force $logFile }

function Write-StepLog([string]$Text) {
    Write-Host $Text
    [System.IO.File]::AppendAllText($logFile, $Text + "`n", [System.Text.UTF8Encoding]::new($false))
}

function Invoke-Bounded([string]$Label, [scriptblock]$Script, [int]$TimeoutSec = 180) {
    Write-StepLog "=== $Label (timeout=${TimeoutSec}s) ==="
    $job = Start-Job -ScriptBlock $Script
    if (Wait-Job $job -Timeout $TimeoutSec) {
        $out = Receive-Job $job 2>&1 | Out-String
        if ($out.Trim()) { Write-StepLog $out.TrimEnd() }
        Write-StepLog "[$Label] state=$($job.State)"
    } else {
        Stop-Job $job -ErrorAction SilentlyContinue
        $partial = Receive-Job $job 2>&1 | Out-String
        if ($partial.Trim()) { Write-StepLog $partial.TrimEnd() }
        Write-StepLog "[$Label] TIMED_OUT_AFTER_${TimeoutSec}s"
    }
    Remove-Job $job -Force -ErrorAction SilentlyContinue
}

Write-StepLog "=== OS Version ==="
Write-StepLog ((Get-CimInstance Win32_OperatingSystem | Select-Object Caption, Version, BuildNumber, ProductType | Out-String).Trim())

Write-StepLog "=== BEFORE Get-WinUserLanguageList ==="
Write-StepLog ((Get-WinUserLanguageList | Out-String).Trim())

Write-StepLog "=== BEFORE Registry CTF TIP Bopomofo ==="
$tipReg = Test-Path 'HKLM:\SOFTWARE\Microsoft\CTF\TIP\{B115690A-EA02-48D5-A231-E3578D2FDF80}'
Write-StepLog "TIP_REGISTRY_EXISTS=$tipReg"

$imeBin = Join-Path $env:WINDIR 'System32\IME\IMETC\IMTCTIP.DLL'
Write-StepLog "IMTCTIP_DLL_EXISTS=$(Test-Path $imeBin) path=$imeBin"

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
    Write-StepLog "=== BEFORE TSF GetProfile(0404, Bopomofo) ==="
    Write-StepLog ([TsfProbe]::CheckBopomofo())
} catch {
    Write-StepLog "TsfProbe ERROR: $($_.Exception.Message)"
}

Invoke-Bounded "Get-WindowsCapability zh-TW" {
    try {
        Get-WindowsCapability -Online -Name 'Language.*zh-TW*' -ErrorAction Stop | Select-Object Name, State | Out-String
        Get-WindowsCapability -Online -Name 'Language.Fonts.Hant*' -ErrorAction Stop | Select-Object Name, State | Out-String
    } catch {
        "ERROR: $($_.Exception.Message)"
    }
} 90

Invoke-Bounded "Add-WindowsCapability Language.Basic zh-TW" {
    try {
        Add-WindowsCapability -Online -Name 'Language.Basic~~~zh-TW~0.0.1.0' -ErrorAction Stop | Out-String
    } catch {
        "ERROR: $($_.Exception.Message)"
    }
} 180

Invoke-Bounded "Install-Language zh-TW" {
    try {
        Install-Language -Language zh-TW -CopyToSettings -ErrorAction Stop | Out-String
    } catch {
        "ERROR: $($_.Exception.Message)"
    }
} 180

Write-StepLog "=== Try Set-WinUserLanguageList zh-Hant-TW + Microsoft Bopomofo ==="
try {
    $langs = Get-WinUserLanguageList
    $zh = New-WinUserLanguageList -Language 'zh-Hant-TW'
    $zh[0].InputMethodTips.Clear()
    $zh[0].InputMethodTips.Add('0404:{B115690A-EA02-48D5-A231-E3578D2FDF80}{B2F9C502-1742-11D4-9790-0080C882687E}') | Out-Null
    $merged = @($langs) + @($zh[0])
    Set-WinUserLanguageList $merged -Force -ErrorAction Stop
    Write-StepLog "Set-WinUserLanguageList succeeded"
} catch {
    Write-StepLog "Set-WinUserLanguageList ERROR: $($_.Exception.Message)"
}

Write-StepLog "=== AFTER Get-WinUserLanguageList ==="
Write-StepLog ((Get-WinUserLanguageList | Out-String).Trim())
Write-StepLog "=== AFTER Registry CTF TIP Bopomofo ==="
Write-StepLog "TIP_REGISTRY_EXISTS=$(Test-Path 'HKLM:\SOFTWARE\Microsoft\CTF\TIP\{B115690A-EA02-48D5-A231-E3578D2FDF80}')"
Write-StepLog "IMTCTIP_DLL_EXISTS=$(Test-Path $imeBin)"
try {
    Write-StepLog "=== AFTER TSF GetProfile(0404, Bopomofo) ==="
    Write-StepLog ([TsfProbe]::CheckBopomofo())
} catch {
    Write-StepLog "TsfProbe AFTER ERROR: $($_.Exception.Message)"
}
