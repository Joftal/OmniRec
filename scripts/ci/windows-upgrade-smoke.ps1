param(
    [Parameter(Mandatory)][string]$Setup,
    [Parameter(Mandatory)][string]$Stub
)
$ErrorActionPreference = "Stop"
. "$PSScriptRoot/windows-process.ps1"
$registry = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\omnirec"
if (Test-Path $registry) { throw "Upgrade test requires a user without an existing OmniRec installation" }

function Assert-InstallerRejects([string]$Program, [string[]]$Arguments) {
    try { Invoke-Installer $Program $Arguments } catch {
        if ($_.Exception.Message -match "exited with code 1$") { return }
        throw
    }
    throw "Expected installer rejection from $Program"
}

$work = New-Item -ItemType Directory -Path (Join-Path $env:RUNNER_TEMP ("upgrade-" + [guid]::NewGuid()))
$originalAppData = $env:APPDATA
try {
    $env:APPDATA = Join-Path $work "Roaming"
    $foreign = New-Item -ItemType Directory -Path (Join-Path $work "other app")
    $otherUninstaller = Join-Path $foreign "uninstall.exe"
    Copy-Item -LiteralPath $Stub -Destination $otherUninstaller
    $stubHash = (Get-FileHash $Stub).Hash
    Assert-InstallerRejects $Setup @("--silent", "--dir", $foreign.FullName)
    if ((Get-FileHash $otherUninstaller).Hash -ne $stubHash) { throw "Unrelated uninstaller changed" }

    $dir = Join-Path $work "旧 安装"
    $seed = Join-Path $work "old setup.exe"
    $oldVersion = "0.0.0-fixture.1"
    Invoke-Installer $Stub @("--pack", $Stub, $Stub, $oldVersion, $seed)
    Invoke-Installer $seed @("--silent", "--dir", $dir, "--no-shortcut")
    # Legacy REG_SZ can combine Explorer direction marks, NSIS quotes and bytes after NUL.
    $legacyLocation = [string][char]0x202A + '"' + $dir + '"' + [char]0x202C + [char]0 + "trailing"
    Set-ItemProperty $registry InstallLocation $legacyLocation
    $app = Join-Path $dir "omnirec.exe"
    $uninstall = Join-Path $dir "uninstall.exe"
    $shortcut = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\OmniRec.lnk"
    $oldUninstallerHash = (Get-FileHash $uninstall).Hash
    foreach ($path in @($uninstall, $shortcut)) {
        $lock = [IO.File]::Open($path, 'Open', 'Read', 'Read')
        try { Assert-InstallerRejects $Setup @("--silent", "--no-shortcut") } finally { $lock.Dispose() }
        if ((Get-FileHash $app).Hash -ne $stubHash -or (Get-FileHash $uninstall).Hash -ne $oldUninstallerHash -or
            (Get-ItemProperty $registry).DisplayVersion -ne $oldVersion) { throw "Incomplete upgrade rollback" }
    }
    Invoke-Installer $Setup @("--silent", "--no-shortcut")
    $entry = Get-ItemProperty $registry
    if ($entry.InstallLocation -ne $dir -or $entry.DisplayVersion -ne $env:VERSION) { throw "Lost original install location or version" }
    Assert-InstallerRejects $otherUninstaller @("--uninstall", "--silent")
    Assert-InstallerRejects $otherUninstaller @("--uninstall", "--silent", "--dir", $dir)
    $keep = Join-Path $dir "keep.txt"
    Set-Content -LiteralPath $keep -Value "user file" -NoNewline
    Invoke-Installer $uninstall @("--uninstall", "--silent")
    $deadline = [DateTime]::UtcNow.AddSeconds(30)
    while ((Test-Path $uninstall) -and [DateTime]::UtcNow -lt $deadline) { Start-Sleep -Milliseconds 200 }
    if ((Test-Path $registry) -or (Test-Path $shortcut) -or @(Get-ChildItem -Force $dir).Count -ne 1 -or
        (Get-Content -LiteralPath $keep -Raw) -ne "user file") { throw "Uninstall did not preserve only the user file" }

    $emptyDir = Join-Path $work "空 目录"
    Invoke-Installer $Setup @("--silent", "--dir", $emptyDir, "--no-shortcut")
    $emptyUninst = Join-Path $emptyDir "uninstall.exe"
    # Verify running uninstall.exe directly without --uninstall defaults to uninstall mode.
    Invoke-Installer $emptyUninst @("--silent")
    $deadline = [DateTime]::UtcNow.AddSeconds(30)
    while ((Test-Path -LiteralPath $emptyDir) -and [DateTime]::UtcNow -lt $deadline) { Start-Sleep -Milliseconds 200 }
    if ((Test-Path -LiteralPath $emptyDir) -or (Test-Path $registry) -or (Test-Path $shortcut)) {
        throw "Empty install directory was not removed after uninstall"
    }

    # Verify default uninstall preserves system %APPDATA% profile + WebView2 + Videos\omnirec,
    # while --purge-data removes owned system profile + WebView2 and still keeps recordings.
    $env:APPDATA = $originalAppData
    $roamingDir = Join-Path $originalAppData "com.omnirec.desktop"
    $localDir = Join-Path $env:LOCALAPPDATA "com.omnirec.desktop"
    $mediaDir = Join-Path $env:USERPROFILE "Videos\omnirec"
    $reuseDir = Join-Path $work "复用 目录"
    Invoke-Installer $Setup @("--silent", "--dir", $reuseDir, "--no-shortcut")
    $appProcess = Start-Process -FilePath (Join-Path $reuseDir "omnirec.exe") -PassThru
    try {
        $deadline = [DateTime]::UtcNow.AddSeconds(45)
        while (-not (Test-Path (Join-Path $localDir "thumbs")) -and [DateTime]::UtcNow -lt $deadline) {
            if ($appProcess.HasExited) { throw "Installed app exited before opening its profile" }
            Start-Sleep -Milliseconds 250
        }
        if (-not (Test-Path (Join-Path $roamingDir "omnirec.db"))) { throw "Missing system profile omnirec.db" }
        if (-not (Test-Path (Join-Path $roamingDir "secret.bin"))) { throw "Missing system profile secret.bin" }
        if (Test-Path (Join-Path $reuseDir "data")) { throw "Install dir must not create local data directory" }
    } finally {
        if (-not $appProcess.HasExited) { Stop-Process -Id $appProcess.Id -Force -ErrorAction SilentlyContinue; $appProcess.WaitForExit() }
        # WebView2 子进程可能比主进程晚退出；等待释放目录句柄，避免卸载误报残留。
        $webviewWait = [DateTime]::UtcNow.AddSeconds(15)
        $running = @()
        while ([DateTime]::UtcNow -lt $webviewWait) {
            $running = @(Get-Process -Name msedgewebview2 -ErrorAction SilentlyContinue)
            if ($running.Count -eq 0) { break }
            Start-Sleep -Milliseconds 250
        }
        if ($running.Count -gt 0) {
            $running | Stop-Process -Force -ErrorAction SilentlyContinue
            Start-Sleep -Seconds 1
        }
    }
    New-Item -ItemType Directory -Force -Path $mediaDir | Out-Null
    $sampleClip = Join-Path $mediaDir "upgrade-smoke-clip.mp4"
    Set-Content -LiteralPath $sampleClip -Value "vid" -NoNewline
    $reuseUninst = Join-Path $reuseDir "uninstall.exe"
    Invoke-Installer $reuseUninst @("--uninstall", "--silent")
    $deadline = [DateTime]::UtcNow.AddSeconds(30)
    while ((Test-Path -LiteralPath $reuseDir) -and [DateTime]::UtcNow -lt $deadline) { Start-Sleep -Milliseconds 200 }
    if ((Test-Path -LiteralPath $reuseDir) -or (Test-Path -LiteralPath (Join-Path $localDir "logs")) -or
        -not (Test-Path -LiteralPath (Join-Path $roamingDir "omnirec.db")) -or
        -not (Test-Path -LiteralPath $sampleClip)) {
        throw "Default uninstall did not clean install dir/logs while preserving system profile and recordings"
    }
    Invoke-Installer $Setup @("--silent", "--dir", $reuseDir, "--no-shortcut")
    Invoke-Installer $reuseUninst @("--uninstall", "--silent", "--purge-data")
    $deadline = [DateTime]::UtcNow.AddSeconds(30)
    while ((Test-Path -LiteralPath $reuseDir) -and [DateTime]::UtcNow -lt $deadline) { Start-Sleep -Milliseconds 200 }
    if ((Test-Path -LiteralPath $reuseDir) -or (Test-Path -LiteralPath (Join-Path $roamingDir "omnirec.db")) -or
        (Test-Path -LiteralPath (Join-Path $localDir "EBWebView")) -or
        -not (Test-Path -LiteralPath $sampleClip)) {
        throw "--purge-data uninstall did not remove owned system profile/WebView2 while keeping recordings"
    }
    Remove-Item -LiteralPath $sampleClip -Force -ErrorAction SilentlyContinue

    # Verify registry-lost OmniRec directory (with receipt) can be repaired in place and re-registered cleanly.
    $env:APPDATA = Join-Path $work "Roaming"
    $repairDir = Join-Path $work "修复 目录"
    Invoke-Installer $Setup @("--silent", "--dir", $repairDir, "--no-shortcut")
    Remove-Item -LiteralPath $registry -Recurse -Force
    Invoke-Installer $Setup @("--silent", "--dir", $repairDir, "--no-shortcut")
    if ((Get-ItemProperty $registry).InstallLocation -ne $repairDir) {
        throw "Registry-lost in-place repair did not re-register InstallLocation"
    }
    $repairUninst = Join-Path $repairDir "uninstall.exe"
    Invoke-Installer $repairUninst @("--silent")
    $deadline = [DateTime]::UtcNow.AddSeconds(30)
    while ((Test-Path -LiteralPath $repairDir) -and [DateTime]::UtcNow -lt $deadline) { Start-Sleep -Milliseconds 200 }
    if ((Test-Path $registry) -or (Test-Path -LiteralPath $repairDir)) {
        throw "Cleanup after registry-lost repair test failed"
    }
    Write-Host "upgrade smoke ok (ownership, rollback, quoted path, retry, standard system dirs, reinstall, purge-data, registry-lost repair and empty-dir cleanup)"
} finally {
    $env:APPDATA = $originalAppData
}
