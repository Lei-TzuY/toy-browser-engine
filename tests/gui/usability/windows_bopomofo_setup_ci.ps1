$ErrorActionPreference = 'Continue'
New-Item -ItemType Directory -Force -Path ci-hosted-bopomofo | Out-Null
$logFile = Join-Path (Resolve-Path ci-hosted-bopomofo) 'install_log.txt'
if (Test-Path $logFile) { Remove-Item -Force $logFile }

function Write-StepLog([string]$Text) {
    Write-Host $Text
    [System.IO.File]::AppendAllText($logFile, $Text + "`n", [System.Text.UTF8Encoding]::new($false))
}

function Invoke-Bounded([string]$Label, [scriptblock]$Script, [int]$TimeoutSec = 90) {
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

Write-StepLog "=== BEFORE Registry CTF TIP & IME files ==="
$tipReg = Test-Path 'HKLM:\SOFTWARE\Microsoft\CTF\TIP\{B115690A-EA02-48D5-A231-E3578D2FDF80}'
$imeBin = Join-Path $env:WINDIR 'System32\IME\IMETC\IMTCTIP.DLL'
$imeDict = Join-Path $env:WINDIR 'IME\IMETC\DICTS'
Write-StepLog "TIP_REGISTRY_EXISTS=$tipReg"
Write-StepLog "IMTCTIP_DLL_EXISTS=$(Test-Path $imeBin) path=$imeBin"
Write-StepLog "IMETC_DICTS_EXISTS=$(Test-Path $imeDict)"
if (Test-Path $imeDict) {
    Write-StepLog ((Get-ChildItem $imeDict -ErrorAction SilentlyContinue | Select-Object Name, Length | Out-String).Trim())
}

Invoke-Bounded "Get-WindowsCapability zh-TW" {
    try {
        Get-WindowsCapability -Online -Name 'Language.*zh-TW*' -ErrorAction Stop | Select-Object Name, State | Out-String
    } catch {
        "ERROR: $($_.Exception.Message)"
    }
} 60

Invoke-Bounded "Add-WindowsCapability Language.Basic zh-TW" {
    try {
        Add-WindowsCapability -Online -Name 'Language.Basic~~~zh-TW~0.0.1.0' -ErrorAction Stop | Out-String
    } catch {
        "ERROR: $($_.Exception.Message)"
    }
} 120

Invoke-Bounded "Install-Language zh-TW" {
    try {
        Install-Language -Language zh-TW -CopyToSettings -ErrorAction Stop | Out-String
    } catch {
        "ERROR: $($_.Exception.Message)"
    }
} 120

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
Write-StepLog "=== AFTER IMETC DICTS ==="
if (Test-Path $imeDict) {
    Write-StepLog ((Get-ChildItem $imeDict -ErrorAction SilentlyContinue | Select-Object Name, Length | Out-String).Trim())
}
exit 0
