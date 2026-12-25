pub const UPDATE_READY_FILE_ENV: &str = "MIKVM_UPDATE_READY_FILE";

pub const APPLY_UPDATE_SCRIPT: &str = "\u{FEFF}param(\r\n\
    [int]$OldPid,\r\n\
    [string]$StagingDir,\r\n\
    [string]$InstallDir,\r\n\
    [string]$TargetExe,\r\n\
    [string]$TempRoot,\r\n\
    [string]$LogPath,\r\n\
    [int]$MaxRetries = 24,\r\n\
    [int]$RetryDelayMs = 250,\r\n\
    [int]$LaunchReadyTimeoutMs = 8000,\r\n\
    [switch]$NoLaunch\r\n\
)\r\n\
$ErrorActionPreference = 'Stop'\r\n\
function Write-UpdLog([string]$msg) {\r\n\
    if (-not $LogPath) { return }\r\n\
    try {\r\n\
        $ts = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss.fff')\r\n\
        $utf8 = [System.Text.UTF8Encoding]::new($false)\r\n\
        [System.IO.File]::AppendAllText($LogPath, \"[$ts] [UPDATER] $msg`r`n\", $utf8)\r\n\
    } catch {}\r\n\
}\r\n\
if ($OldPid -gt 0) {\r\n\
    try {\r\n\
        $proc = Get-Process -Id $OldPid -ErrorAction SilentlyContinue\r\n\
        if ($proc) {\r\n\
            $proc.WaitForExit(15000) | Out-Null\r\n\
        }\r\n\
    } catch {}\r\n\
}\r\n\
if ($RetryDelayMs -gt 0) { Start-Sleep -Milliseconds $RetryDelayMs }\r\n\
$stagedExe = Join-Path $StagingDir 'MiKVM.exe'\r\n\
$bakExe = \"$TargetExe.upd.bak\"\r\n\
$backedUpExe = $false\r\n\
$swappedExe = $false\r\n\
$copiedAll = $false\r\n\
$auxBackups = @{}\r\n\
$createdFiles = New-Object System.Collections.Generic.List[string]\r\n\
$createdFileSet = @{}\r\n\
$createdDirs = New-Object System.Collections.Generic.List[string]\r\n\
$createdDirSet = @{}\r\n\
$lastErr = ''\r\n\
function Start-TargetApp([string]$exe, [string]$workDir, [string]$readyFilePath = '') {\r\n\
    $psi = New-Object System.Diagnostics.ProcessStartInfo\r\n\
    $psi.FileName = $exe\r\n\
    $psi.WorkingDirectory = $workDir\r\n\
    $psi.UseShellExecute = $false\r\n\
    if ($readyFilePath) {\r\n\
        $psi.EnvironmentVariables['MIKVM_UPDATE_READY_FILE'] = $readyFilePath\r\n\
    } else {\r\n\
        $psi.EnvironmentVariables.Remove('MIKVM_UPDATE_READY_FILE')\r\n\
    }\r\n\
    return [System.Diagnostics.Process]::Start($psi)\r\n\
}\r\n\
function Invoke-UpdateRollback {\r\n\
    foreach ($f in $createdFiles) {\r\n\
        try {\r\n\
            if (Test-Path -LiteralPath $f -PathType Leaf) {\r\n\
                Remove-Item -LiteralPath $f -Force -ErrorAction SilentlyContinue\r\n\
            }\r\n\
        } catch {\r\n\
            Write-UpdLog \"Rollback delete created file failed ($f): $($_.Exception.Message)\"\r\n\
        }\r\n\
    }\r\n\
    for ($di = $createdDirs.Count - 1; $di -ge 0; $di--) {\r\n\
        $d = $createdDirs[$di]\r\n\
        try {\r\n\
            if ((Test-Path -LiteralPath $d -PathType Container) -and ((Get-ChildItem -LiteralPath $d -Force | Measure-Object).Count -eq 0)) {\r\n\
                Remove-Item -LiteralPath $d -Force -ErrorAction SilentlyContinue\r\n\
            }\r\n\
        } catch {\r\n\
            Write-UpdLog \"Rollback delete created dir failed ($d): $($_.Exception.Message)\"\r\n\
        }\r\n\
    }\r\n\
    foreach ($kv in $auxBackups.GetEnumerator()) {\r\n\
        try {\r\n\
            if (Test-Path -LiteralPath $kv.Value) {\r\n\
                if (Test-Path -LiteralPath $kv.Key) {\r\n\
                    Remove-Item -LiteralPath $kv.Key -Force -ErrorAction SilentlyContinue\r\n\
                }\r\n\
                Move-Item -LiteralPath $kv.Value -Destination $kv.Key -Force\r\n\
            }\r\n\
        } catch {\r\n\
            Write-UpdLog \"Rollback aux failed ($($kv.Key)): $($_.Exception.Message)\"\r\n\
        }\r\n\
    }\r\n\
    if ($backedUpExe -and (Test-Path -LiteralPath $bakExe)) {\r\n\
        try {\r\n\
            if (Test-Path -LiteralPath $TargetExe) {\r\n\
                Remove-Item -LiteralPath $TargetExe -Force -ErrorAction SilentlyContinue\r\n\
            }\r\n\
            Move-Item -LiteralPath $bakExe -Destination $TargetExe -Force\r\n\
            Write-UpdLog \"Rolled back MiKVM.exe from $bakExe\"\r\n\
        } catch {\r\n\
            Write-UpdLog \"Rollback MiKVM.exe failed: $($_.Exception.Message)\"\r\n\
        }\r\n\
    }\r\n\
}\r\n\
function Remove-UpdateBackups {\r\n\
    if (Test-Path -LiteralPath $bakExe) {\r\n\
        Remove-Item -LiteralPath $bakExe -Force -ErrorAction SilentlyContinue\r\n\
    }\r\n\
    foreach ($auxBak in $auxBackups.Values) {\r\n\
        if (Test-Path -LiteralPath $auxBak) {\r\n\
            Remove-Item -LiteralPath $auxBak -Force -ErrorAction SilentlyContinue\r\n\
        }\r\n\
    }\r\n\
}\r\n\
$stagingFiles = New-Object System.Collections.Generic.List[object]\r\n\
$initialExistingFiles = @{}\r\n\
$initialCreatedFiles = @{}\r\n\
$initialMissingDirSet = @{}\r\n\
$snapshotReady = $false\r\n\
try {\r\n\
    if (Test-Path -LiteralPath $StagingDir -PathType Container) {\r\n\
        $rootPrefix = (Get-Item -LiteralPath $StagingDir).FullName.TrimEnd('\\', '/')\r\n\
        $prefixWithSep = \"$rootPrefix\\\"\r\n\
        Get-ChildItem -LiteralPath $rootPrefix -Recurse -File -Force | ForEach-Object {\r\n\
            if (-not $_.FullName.StartsWith($prefixWithSep, [System.StringComparison]::OrdinalIgnoreCase)) {\r\n\
                throw \"Unexpected staging file path outside root: $($_.FullName)\"\r\n\
            }\r\n\
            $rel = $_.FullName.Substring($prefixWithSep.Length)\r\n\
            if ($rel -ieq 'MiKVM.exe') { return }\r\n\
            $dest = Join-Path $InstallDir $rel\r\n\
            $parent = Split-Path -Parent $dest\r\n\
            if ($parent -and -not (Test-Path -LiteralPath $parent)) {\r\n\
                $curDir = $parent\r\n\
                while ($curDir -and -not (Test-Path -LiteralPath $curDir)) {\r\n\
                    $initialMissingDirSet[$curDir] = $true\r\n\
                    $nextDir = Split-Path -Parent $curDir\r\n\
                    if (-not $nextDir -or $nextDir -eq $curDir) { break }\r\n\
                    $curDir = $nextDir\r\n\
                }\r\n\
            }\r\n\
            if (Test-Path -LiteralPath $dest -PathType Leaf) {\r\n\
                $initialExistingFiles[$dest] = $true\r\n\
            } elseif (-not (Test-Path -LiteralPath $dest)) {\r\n\
                $initialCreatedFiles[$dest] = $true\r\n\
            }\r\n\
            $stagingFiles.Add(@{ Src = $_.FullName; Dest = $dest; Parent = $parent })\r\n\
        }\r\n\
    }\r\n\
    $snapshotReady = $true\r\n\
} catch {\r\n\
    $lastErr = $_.Exception.Message\r\n\
}\r\n\
if ($snapshotReady) {\r\n\
for ($i = 0; $i -lt $MaxRetries; $i++) {\r\n\
    try {\r\n\
        if (-not $backedUpExe) {\r\n\
            if (Test-Path -LiteralPath $TargetExe) {\r\n\
                if (Test-Path -LiteralPath $bakExe) {\r\n\
                    Remove-Item -LiteralPath $bakExe -Force -ErrorAction SilentlyContinue\r\n\
                }\r\n\
                Move-Item -LiteralPath $TargetExe -Destination $bakExe -Force\r\n\
                $backedUpExe = $true\r\n\
            }\r\n\
        }\r\n\
        if (-not $swappedExe) {\r\n\
            [System.IO.File]::Copy($stagedExe, $TargetExe, $true)\r\n\
            $swappedExe = $true\r\n\
        }\r\n\
        foreach ($entry in $stagingFiles) {\r\n\
            $dest = $entry.Dest\r\n\
            $parent = $entry.Parent\r\n\
            if ($parent -and -not (Test-Path -LiteralPath $parent)) {\r\n\
                $toCreate = New-Object System.Collections.Generic.List[string]\r\n\
                $curDir = $parent\r\n\
                while ($curDir -and -not (Test-Path -LiteralPath $curDir)) {\r\n\
                    $toCreate.Add($curDir)\r\n\
                    $nextDir = Split-Path -Parent $curDir\r\n\
                    if (-not $nextDir -or $nextDir -eq $curDir) { break }\r\n\
                    $curDir = $nextDir\r\n\
                }\r\n\
                for ($ci = $toCreate.Count - 1; $ci -ge 0; $ci--) {\r\n\
                    $dirItem = $toCreate[$ci]\r\n\
                    if ($initialMissingDirSet.ContainsKey($dirItem) -and (-not $createdDirSet.ContainsKey($dirItem))) {\r\n\
                        $createdDirSet[$dirItem] = $true\r\n\
                        $createdDirs.Add($dirItem)\r\n\
                    }\r\n\
                }\r\n\
                New-Item -ItemType Directory -Path $parent -Force | Out-Null\r\n\
            }\r\n\
            if ($initialExistingFiles.ContainsKey($dest) -and (-not $initialCreatedFiles.ContainsKey($dest)) -and (-not $createdFileSet.ContainsKey($dest)) -and (-not $createdFiles.Contains($dest)) -and (-not $auxBackups.ContainsKey($dest))) {\r\n\
                if (Test-Path -LiteralPath $dest -PathType Leaf) {\r\n\
                    $auxBak = \"$dest.upd.bak\"\r\n\
                    [System.IO.File]::Copy($dest, $auxBak, $true)\r\n\
                    $auxBackups[$dest] = $auxBak\r\n\
                }\r\n\
            } elseif ($initialCreatedFiles.ContainsKey($dest) -and (-not $createdFileSet.ContainsKey($dest))) {\r\n\
                $createdFileSet[$dest] = $true\r\n\
                $createdFiles.Add($dest)\r\n\
            }\r\n\
            [System.IO.File]::Copy($entry.Src, $dest, $true)\r\n\
        }\r\n\
        $copiedAll = $true\r\n\
        break\r\n\
    } catch {\r\n\
        $lastErr = $_.Exception.Message\r\n\
        if ($RetryDelayMs -gt 0) { Start-Sleep -Milliseconds $RetryDelayMs }\r\n\
    }\r\n\
}\r\n\
}\r\n\
if ($copiedAll) {\r\n\
    if ($NoLaunch) {\r\n\
        Remove-UpdateBackups\r\n\
    } else {\r\n\
        $launchOk = $false\r\n\
        $readyFile = Join-Path $TempRoot 'launch_ready.txt'\r\n\
        if (Test-Path -LiteralPath $readyFile) {\r\n\
            Remove-Item -LiteralPath $readyFile -Force -ErrorAction SilentlyContinue\r\n\
        }\r\n\
        if (Test-Path -LiteralPath $TargetExe) {\r\n\
            try {\r\n\
                $procNew = Start-TargetApp $TargetExe $InstallDir $readyFile\r\n\
                if ($procNew) {\r\n\
                    $expectedPrefix = \"READY pid=$($procNew.Id) \"\r\n\
                    $sw = [System.Diagnostics.Stopwatch]::StartNew()\r\n\
                    while ($sw.ElapsedMilliseconds -lt $LaunchReadyTimeoutMs) {\r\n\
                        if ($procNew.HasExited) {\r\n\
                            Write-UpdLog \"New MiKVM.exe exited before signaling ready (code=$($procNew.ExitCode)); rolling back\"\r\n\
                            break\r\n\
                        }\r\n\
                        if (Test-Path -LiteralPath $readyFile -PathType Leaf) {\r\n\
                            try {\r\n\
                                $readyText = [System.IO.File]::ReadAllText($readyFile)\r\n\
                                if ($readyText.StartsWith($expectedPrefix, [System.StringComparison]::Ordinal)) {\r\n\
                                    Start-Sleep -Milliseconds 150\r\n\
                                    if (-not $procNew.HasExited) {\r\n\
                                        $launchOk = $true\r\n\
                                    } else {\r\n\
                                        Write-UpdLog \"New MiKVM.exe exited immediately after ready signal (code=$($procNew.ExitCode)); rolling back\"\r\n\
                                    }\r\n\
                                    break\r\n\
                                }\r\n\
                            } catch {}\r\n\
                        }\r\n\
                        Start-Sleep -Milliseconds 50\r\n\
                    }\r\n\
                    if (-not $launchOk -and (-not $procNew.HasExited)) {\r\n\
                        Write-UpdLog \"New MiKVM.exe did not signal ready within ${LaunchReadyTimeoutMs}ms; terminating and rolling back\"\r\n\
                        try {\r\n\
                            $procNew.Kill()\r\n\
                            $procNew.WaitForExit(3000) | Out-Null\r\n\
                        } catch {\r\n\
                            Write-UpdLog \"Failed to terminate unresponsive new MiKVM.exe: $($_.Exception.Message)\"\r\n\
                        }\r\n\
                    }\r\n\
                }\r\n\
            } catch {\r\n\
                Write-UpdLog \"New MiKVM.exe launch failed ($($_.Exception.Message)); rolling back\"\r\n\
            }\r\n\
        } else {\r\n\
            Write-UpdLog \"TargetExe missing after copy: $TargetExe\"\r\n\
        }\r\n\
        if ($launchOk) {\r\n\
            Remove-UpdateBackups\r\n\
        } else {\r\n\
            Invoke-UpdateRollback\r\n\
            if (Test-Path -LiteralPath $TargetExe) {\r\n\
                try {\r\n\
                    Start-TargetApp $TargetExe $InstallDir | Out-Null\r\n\
                } catch {\r\n\
                    Write-UpdLog \"Relaunch after rollback failed: $($_.Exception.Message)\"\r\n\
                }\r\n\
            }\r\n\
        }\r\n\
        Start-Sleep -Seconds 1\r\n\
    }\r\n\
} else {\r\n\
    Write-UpdLog \"Update failed after retries (backedUpExe=$backedUpExe swappedExe=$swappedExe): $lastErr\"\r\n\
    Invoke-UpdateRollback\r\n\
    if (-not $NoLaunch) {\r\n\
        if (Test-Path -LiteralPath $TargetExe) {\r\n\
            try {\r\n\
                Start-TargetApp $TargetExe $InstallDir | Out-Null\r\n\
            } catch {\r\n\
                Write-UpdLog \"Relaunch failed: $($_.Exception.Message)\"\r\n\
            }\r\n\
        } else {\r\n\
            Write-UpdLog \"TargetExe missing after rollback: $TargetExe\"\r\n\
        }\r\n\
        Start-Sleep -Seconds 1\r\n\
    }\r\n\
}\r\n\
try {\r\n\
    Remove-Item -LiteralPath $TempRoot -Recurse -Force -ErrorAction SilentlyContinue\r\n\
} catch {}\r\n";
