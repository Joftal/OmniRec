# Compatible with both Windows PowerShell 5.1 and PowerShell 7+.
# GUI executables need an explicit wait.
function Format-WindowsArgument([string]$Argument) {
    if ($null -eq $Argument -or $Argument.Length -eq 0) { return '""' }
    if ($Argument -notmatch '[\s"]') { return $Argument }
    $quoted = '"'
    $backslashes = 0
    foreach ($ch in $Argument.ToCharArray()) {
        if ($ch -eq '\') {
            $backslashes++
        } elseif ($ch -eq '"') {
            $quoted += ('\' * ($backslashes * 2 + 1)) + '"'
            $backslashes = 0
        } else {
            if ($backslashes -gt 0) {
                $quoted += '\' * $backslashes
                $backslashes = 0
            }
            $quoted += $ch
        }
    }
    if ($backslashes -gt 0) { $quoted += '\' * ($backslashes * 2) }
    return $quoted + '"'
}

function Invoke-Installer([string]$FilePath, [string[]]$Arguments) {
    $info = [Diagnostics.ProcessStartInfo]::new((Resolve-Path -LiteralPath $FilePath).Path)
    $info.UseShellExecute = $false
    $info.WorkingDirectory = (Get-Location).Path
    if ($info.PSObject.Properties['ArgumentList']) {
        foreach ($argValue in $Arguments) { $info.ArgumentList.Add($argValue) }
    } else {
        $info.Arguments = (@(foreach ($argValue in $Arguments) { Format-WindowsArgument $argValue }) -join ' ')
    }
    $child = [Diagnostics.Process]::Start($info)
    try {
        $child.WaitForExit()
        if ($child.ExitCode -ne 0) { throw "$FilePath exited with code $($child.ExitCode)" }
    } finally {
        $child.Dispose()
    }
}
