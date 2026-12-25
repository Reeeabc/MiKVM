<#
.SYNOPSIS
    Verifies a prebuilt Fcitx5TvFix APK against pinned file SHA-256, pinned signing certificate
    SHA-256 (v2/v3 via apksigner + v1 CMS), strict ZIP entry whitelist, exact Xposed metadata,
    and source-to-APK rebuild parity (aapt2 manifest/resources + javac/d8 classes.dex).

.EXAMPLE
    .\verify.ps1 `
      -ApkPath ".\Fcitx5TvFix-v1.0.1.apk" `
      -ExpectedApkSha256 "128a3105a2bea6a24e9d4268aa1ed34290cf4409c0593437b495b22d844517a7" `
      -ExpectedCertSha256 "d822e2ff8f62fc7c71b16e019a746b71f81b8300f7bbdb275d6a08fa37291aad"
#>
param(
    [string]$ApkPath = "",
    [Parameter(Mandatory = $true)]
    [string]$ExpectedApkSha256,
    [Parameter(Mandatory = $true)]
    [string]$ExpectedCertSha256,
    [string]$AndroidSdk = $(if ($env:ANDROID_HOME) { $env:ANDROID_HOME } else { $env:ANDROID_SDK_ROOT }),
    [string]$BuildToolsVersion = "",
    [int]$CompileSdk = 34,
    [string]$LibXposedApiJar = "",
    [string]$JavacPath = "",
    [switch]$StaticOnly
)

$ErrorActionPreference = "Stop"
if ($PSVersionTable.PSVersion -ge [version]"7.3") {
    $PSNativeCommandUseErrorActionPreference = $true
}

function Invoke-CheckedCapture {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [Parameter(Mandatory = $true)][string[]]$Arguments
    )
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $global:LASTEXITCODE = 0
        $out = & $FilePath @Arguments 2>&1
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prevEap
    }
    $text = ($out | ForEach-Object { $_.ToString() }) -join "`n"
    if ($code -ne 0) {
        throw "Command failed (exit $code): $FilePath $($Arguments -join ' ')`n$text"
    }
    return $text
}

function Get-BytesSha256Hex([byte[]]$Bytes) {
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        return (($sha.ComputeHash($Bytes) | ForEach-Object { $_.ToString("x2") }) -join "")
    } finally {
        $sha.Dispose()
    }
}

function Read-ZipEntryBytes($Zip, [string]$EntryName) {
    $entry = $Zip.GetEntry($EntryName)
    if (-not $entry) {
        throw "Required entry missing from APK: $EntryName"
    }
    $ms = New-Object System.IO.MemoryStream
    $stream = $entry.Open()
    try {
        $stream.CopyTo($ms)
        return $ms.ToArray()
    } finally {
        $stream.Dispose()
        $ms.Dispose()
    }
}

function Normalize-Aapt2Dump([string]$Text, [switch]$StripCompileSdkMeta) {
    $lines = ($Text -replace "`r`n", "`n") -split "`n"
    $filtered = foreach ($line in $lines) {
        $trimmed = $line.TrimEnd()
        if ($trimmed -match '^(?:Binary APK:|File:)') { continue }
        if ($StripCompileSdkMeta -and $trimmed -match '^\s*A:\s*(?:android:)?(?:compileSdkVersion|compileSdkVersionCodename|platformBuildVersionCode|platformBuildVersionName)\b') {
            continue
        }
        $trimmed
    }
    return ($filtered -join "`n").Trim()
}

function Normalize-DexDump([string]$Text) {
    $lines = ($Text -replace "`r`n", "`n") -split "`n"
    $blocks = @{}
    $currentClass = $null
    $currentLines = New-Object System.Collections.Generic.List[string]

    foreach ($raw in $lines) {
        $line = $raw.TrimEnd()
        if ($line -match '^\s*(?:Processing |Opened |DEX version )') { continue }
        if ($line -match '^\s*Class #\d+\s*-') { continue }
        if ($line -match "^\s*Class descriptor\s*:\s*'([^']+)'") {
            if ($currentClass) {
                $blocks[$currentClass] = ($currentLines -join "`n").Trim()
            }
            $currentClass = $Matches[1]
            $currentLines = New-Object System.Collections.Generic.List[string]
            $currentLines.Add("Class descriptor: $currentClass")
            continue
        }
        if (-not $currentClass) { continue }
        if ($line -match '^\s*[0-9a-fA-F]+:\s+[0-9a-fA-F ]+\|\s*(.*)$') {
            $line = "    " + $Matches[1]
        }
        $line = [regex]::Replace($line, '\s+//\s*(?:method|string|type|field|proto|class)@[0-9a-fA-F]+\s*$', '')
        $currentLines.Add($line.TrimEnd())
    }
    if ($currentClass) {
        $blocks[$currentClass] = ($currentLines -join "`n").Trim()
    }
    if ($blocks.Count -eq 0) {
        throw "dexdump produced no class blocks"
    }
    $sortedKeys = @($blocks.Keys | Sort-Object)
    return ($sortedKeys | ForEach-Object { $blocks[$_] }) -join "`n---`n"
}

$root = $PSScriptRoot
$expectedApkHash = $ExpectedApkSha256.Trim().ToLowerInvariant()
$expectedCertHash = $ExpectedCertSha256.Trim().ToLowerInvariant()
if ($expectedApkHash -notmatch '^[0-9a-f]{64}$') {
    throw "Invalid ExpectedApkSha256: $ExpectedApkSha256"
}
if ($expectedCertHash -notmatch '^[0-9a-f]{64}$') {
    throw "Invalid ExpectedCertSha256: $ExpectedCertSha256"
}

# 1. Parse source AndroidManifest.xml and module.prop
$manifestPath = Join-Path $root "AndroidManifest.xml"
[xml]$manifestXml = Get-Content -LiteralPath $manifestPath -Raw
$androidNs = "http://schemas.android.com/apk/res/android"
$pkgName = $manifestXml.manifest.GetAttribute("package")
$verCode = $manifestXml.manifest.GetAttribute("versionCode", $androidNs)
$verName = $manifestXml.manifest.GetAttribute("versionName", $androidNs)
$usesSdk = $manifestXml.manifest.SelectSingleNode("uses-sdk")
$minSdk = $usesSdk.GetAttribute("minSdkVersion", $androidNs)
$targetSdk = $usesSdk.GetAttribute("targetSdkVersion", $androidNs)
if (-not $pkgName -or -not $verCode -or -not $verName -or -not $minSdk -or -not $targetSdk) {
    throw "Failed to parse package/version/sdk attributes from $manifestPath"
}

if (-not $ApkPath) {
    $ApkPath = Join-Path $root "Fcitx5TvFix-v$verName.apk"
}
$resolvedApk = (Resolve-Path -LiteralPath $ApkPath).Path
$apkFileName = [System.IO.Path]::GetFileName($resolvedApk)
$expectedFileName = "Fcitx5TvFix-v$verName.apk"
if ($apkFileName -ne $expectedFileName) {
    throw "APK filename '$apkFileName' does not match AndroidManifest versionName '$verName' (expected '$expectedFileName')"
}

# 2. Verify pinned APK SHA-256
$actualApkHash = (Get-FileHash -LiteralPath $resolvedApk -Algorithm SHA256).Hash.ToLowerInvariant()
if ($actualApkHash -ne $expectedApkHash) {
    throw "APK SHA-256 mismatch for ${apkFileName}: expected $expectedApkHash, got $actualApkHash"
}
Write-Host "[OK] Pinned APK SHA-256 verified: $apkFileName ($actualApkHash)"

# 3. Verify strict APK ZIP entry whitelist, exact Xposed metadata bytes, and v1 CMS cert fingerprint
Add-Type -AssemblyName System.IO.Compression.FileSystem
$requiredEntries = @(
    "AndroidManifest.xml",
    "resources.arsc",
    "classes.dex",
    "META-INF/xposed/module.prop",
    "META-INF/xposed/scope.list",
    "META-INF/xposed/java_init.list",
    "META-INF/MANIFEST.MF"
)
$shippedDexBytes = $null
$zip = [System.IO.Compression.ZipFile]::OpenRead($resolvedApk)
try {
    $entryNames = @($zip.Entries | ForEach-Object { $_.FullName })
    foreach ($req in $requiredEntries) {
        if ($req -notin $entryNames) {
            throw "Required entry missing from APK: $req"
        }
    }
    $sfEntries = @()
    $certEntries = @()
    foreach ($name in $entryNames) {
        if ($name -in $requiredEntries) { continue }
        if ($name -match '^META-INF/([A-Za-z0-9_.-]+)\.SF$') {
            $sfEntries += $name
            continue
        }
        if ($name -match '^META-INF/([A-Za-z0-9_.-]+)\.(?:RSA|DSA|EC)$') {
            $certEntries += $name
            continue
        }
        throw "Unexpected entry inside APK (not on whitelist): $name"
    }
    if ($sfEntries.Count -ne 1 -or $certEntries.Count -ne 1) {
        throw "Expected exactly 1 .SF and 1 signature block in META-INF/, got SF=$($sfEntries.Count) CERT=$($certEntries.Count)"
    }
    $sfStem = [System.IO.Path]::GetFileNameWithoutExtension($sfEntries[0])
    $certStem = [System.IO.Path]::GetFileNameWithoutExtension($certEntries[0])
    if ($sfStem -ne $certStem) {
        throw "Mismatched v1 signature files: $($sfEntries[0]) vs $($certEntries[0])"
    }

    foreach ($metaName in @("module.prop", "scope.list", "java_init.list")) {
        $srcBytes = [System.IO.File]::ReadAllBytes((Join-Path $root "META-INF\xposed\$metaName"))
        $apkBytes = Read-ZipEntryBytes $zip "META-INF/xposed/$metaName"
        $srcHash = Get-BytesSha256Hex $srcBytes
        $apkHash = Get-BytesSha256Hex $apkBytes
        if ($srcHash -ne $apkHash) {
            throw "META-INF/xposed/$metaName inside APK differs from source ($apkHash != $srcHash)"
        }
    }
    Write-Host "[OK] Strict APK entry whitelist (9 entries) and exact Xposed metadata parity verified"

    $cmsBytes = Read-ZipEntryBytes $zip $certEntries[0]
    Add-Type -AssemblyName System.Security
    $cms = New-Object System.Security.Cryptography.Pkcs.SignedCms
    $cms.Decode($cmsBytes)
    if ($cms.Certificates.Count -ne 1) {
        throw "Expected strictly 1 certificate in $($certEntries[0]), got $($cms.Certificates.Count)"
    }
    $v1CertHash = $cms.Certificates[0].GetCertHashString("SHA256").ToLowerInvariant()
    if ($v1CertHash -ne $expectedCertHash) {
        throw "v1 CMS certificate SHA-256 mismatch: expected $expectedCertHash, got $v1CertHash"
    }
    Write-Host "[OK] v1 CMS certificate SHA-256 verified: $v1CertHash ($($cms.Certificates[0].Subject))"

    $shippedDexBytes = Read-ZipEntryBytes $zip "classes.dex"
} finally {
    $zip.Dispose()
}

if ($StaticOnly) {
    Write-Host "[OK] Static verification completed (-StaticOnly; Android SDK signature & source rebuild skipped)"
    return
}

# 4. Locate Android SDK tools & JDK
if (-not $AndroidSdk -or -not (Test-Path -LiteralPath $AndroidSdk)) {
    throw "Android SDK not found. Set ANDROID_HOME or pass -AndroidSdk."
}
$buildToolsRoot = Join-Path $AndroidSdk "build-tools"
if (-not $BuildToolsVersion) {
    if (Test-Path -LiteralPath (Join-Path $buildToolsRoot "34.0.0")) {
        $BuildToolsVersion = "34.0.0"
    } else {
        $latestBt = Get-ChildItem -LiteralPath $buildToolsRoot -Directory |
            Sort-Object {
                $parsed = $null
                if ([version]::TryParse(($_.Name -split '-')[0], [ref]$parsed)) { $parsed } else { [version]"0.0" }
            } -Descending |
            Select-Object -First 1
        if (-not $latestBt) { throw "No build-tools found under $buildToolsRoot" }
        $BuildToolsVersion = $latestBt.Name
    }
}
$btDir = Join-Path $buildToolsRoot $BuildToolsVersion

$androidJar = Join-Path $AndroidSdk "platforms\android-$CompileSdk\android.jar"
$usedFallbackSdk = $false
if (-not (Test-Path -LiteralPath $androidJar)) {
    $fallbackPlat = Get-ChildItem -LiteralPath (Join-Path $AndroidSdk "platforms") -Directory -Filter "android-*" |
        Sort-Object {
            $n = 0
            if ([int]::TryParse(($_.Name -replace '^android-', ''), [ref]$n)) { $n } else { 0 }
        } -Descending |
        Where-Object { Test-Path -LiteralPath (Join-Path $_.FullName "android.jar") } |
        Select-Object -First 1
    if (-not $fallbackPlat) { throw "No android.jar found under $AndroidSdk\platforms" }
    $androidJar = Join-Path $fallbackPlat.FullName "android.jar"
    $usedFallbackSdk = $true
}

$aapt2 = Join-Path $btDir "aapt2.exe"
$d8 = Join-Path $btDir "d8.bat"
$apksigner = Join-Path $btDir "apksigner.bat"
$dexdump = Join-Path $btDir "dexdump.exe"
foreach ($tool in @($aapt2, $d8, $apksigner, $dexdump)) {
    if (-not (Test-Path -LiteralPath $tool)) {
        throw "Required Android SDK build-tool missing: $tool"
    }
}

$prevJavaHome = $env:JAVA_HOME
$prevPath = $env:Path
if (-not $JavacPath) {
    if ($env:JAVA_HOME_17_X64 -and (Test-Path -LiteralPath (Join-Path $env:JAVA_HOME_17_X64 "bin\javac.exe"))) {
        $JavacPath = Join-Path $env:JAVA_HOME_17_X64 "bin\javac.exe"
        $env:JAVA_HOME = $env:JAVA_HOME_17_X64
        $env:Path = "$(Join-Path $env:JAVA_HOME_17_X64 'bin');$env:Path"
    } elseif ($env:JAVA_HOME -and (Test-Path -LiteralPath (Join-Path $env:JAVA_HOME "bin\javac.exe"))) {
        $JavacPath = Join-Path $env:JAVA_HOME "bin\javac.exe"
    } else {
        $JavacPath = "javac"
    }
}

$work = Join-Path $root "_verify_tmp"
if (Test-Path -LiteralPath $work) {
    Remove-Item -LiteralPath $work -Recurse -Force
}
New-Item -ItemType Directory -Path "$work\res_flat", "$work\stubs_src\io\github\libxposed\api", "$work\stubs_classes", "$work\classes", "$work\dex" -Force | Out-Null

try {
    # 5. Full cryptographic signature & certificate fingerprint verification via apksigner
    $signOut = Invoke-CheckedCapture $apksigner @("verify", "--verbose", "--print-certs", $resolvedApk)
    if ($signOut -notmatch '(?m)^Verified using v2 scheme \(APK Signature Scheme v2\): true\s*$') {
        throw "APK failed v2 signature verification:`n$signOut"
    }
    if ($signOut -notmatch '(?m)^Verified using v3 scheme \(APK Signature Scheme v3\): true\s*$') {
        throw "APK failed v3 signature verification:`n$signOut"
    }
    $signerMatches = [regex]::Matches($signOut, '(?m)^Signer #(\d+) certificate SHA-256 digest:\s*([0-9a-fA-F]{64})\s*$')
    if ($signerMatches.Count -ne 1) {
        throw "Expected strictly 1 APK signer, found $($signerMatches.Count):`n$signOut"
    }
    $apkSignerCert = $signerMatches[0].Groups[2].Value.ToLowerInvariant()
    if ($apkSignerCert -ne $expectedCertHash) {
        throw "apksigner certificate SHA-256 mismatch: expected $expectedCertHash, got $apkSignerCert"
    }
    Write-Host "[OK] apksigner v2/v3 verified with pinned cert SHA-256: $apkSignerCert (build-tools $BuildToolsVersion)"

    # 6. Verify manifest badging and source resource/manifest rebuild parity via aapt2
    $badging = Invoke-CheckedCapture $aapt2 @("dump", "badging", $resolvedApk)
    $expectedPkgLine = "package: name='$pkgName' versionCode='$verCode' versionName='$verName'"
    if (-not $badging.Contains($expectedPkgLine)) {
        throw "APK badging does not match manifest ($expectedPkgLine):`n$badging"
    }
    if (-not $badging.Contains("sdkVersion:'$minSdk'") -or -not $badging.Contains("targetSdkVersion:'$targetSdk'")) {
        throw "APK SDK levels do not match manifest (min=$minSdk target=$targetSdk):`n$badging"
    }

    Invoke-CheckedCapture $aapt2 @("compile", "--dir", (Join-Path $root "res"), "-o", (Join-Path $work "res_flat\resources.zip")) | Out-Null
    $rebuiltResApk = Join-Path $work "rebuilt_res.apk"
    Invoke-CheckedCapture $aapt2 @(
        "link",
        "-I", $androidJar,
        "--manifest", $manifestPath,
        "-o", $rebuiltResApk,
        (Join-Path $work "res_flat\resources.zip")
    ) | Out-Null

    $shippedXml = Normalize-Aapt2Dump (Invoke-CheckedCapture $aapt2 @("dump", "xmltree", "--file", "AndroidManifest.xml", $resolvedApk)) -StripCompileSdkMeta:$usedFallbackSdk
    $rebuiltXml = Normalize-Aapt2Dump (Invoke-CheckedCapture $aapt2 @("dump", "xmltree", "--file", "AndroidManifest.xml", $rebuiltResApk)) -StripCompileSdkMeta:$usedFallbackSdk
    if ($shippedXml -ne $rebuiltXml) {
        throw "Shipped AndroidManifest.xml differs from source rebuild!"
    }
    $shippedRes = Normalize-Aapt2Dump (Invoke-CheckedCapture $aapt2 @("dump", "resources", $resolvedApk))
    $rebuiltRes = Normalize-Aapt2Dump (Invoke-CheckedCapture $aapt2 @("dump", "resources", $rebuiltResApk))
    if ($shippedRes -ne $rebuiltRes) {
        throw "Shipped resources.arsc differs from source rebuild!"
    }
    Write-Host "[OK] Source AndroidManifest.xml & resources.arsc rebuild parity verified"

    # 7. Rebuild HookEntry.java -> classes.dex and verify parity against shipped classes.dex
    $apiJarPath = $LibXposedApiJar
    if (-not $apiJarPath) {
        $stubDir = Join-Path $work "stubs_src\io\github\libxposed\api"
        $utf8NoBom = [System.Text.UTF8Encoding]::new($false)
        [System.IO.File]::WriteAllText((Join-Path $stubDir "XposedInterface.java"), @"
package io.github.libxposed.api;

import java.lang.reflect.Executable;

public interface XposedInterface {
    interface Chain {
        Object getThisObject();
        Object getArg(int index);
        Object proceed() throws Throwable;
    }

    @FunctionalInterface
    interface Hooker {
        Object intercept(Chain chain) throws Throwable;
    }

    interface HookHandle {}

    interface HookBuilder {
        HookHandle intercept(Hooker hooker);
    }

    HookBuilder hook(Executable origin);
    void log(int priority, String tag, String msg);
    void log(int priority, String tag, String msg, Throwable tr);
}
"@, $utf8NoBom)
        [System.IO.File]::WriteAllText((Join-Path $stubDir "XposedModuleInterface.java"), @"
package io.github.libxposed.api;

public interface XposedModuleInterface {
    interface ModuleLoadedParam {
        String getProcessName();
    }

    interface PackageReadyParam {
        String getPackageName();
        ClassLoader getClassLoader();
    }

    default void onModuleLoaded(ModuleLoadedParam param) {}
    default void onPackageReady(PackageReadyParam param) {}
}
"@, $utf8NoBom)
        [System.IO.File]::WriteAllText((Join-Path $stubDir "XposedModule.java"), @"
package io.github.libxposed.api;

import java.lang.reflect.Executable;

public abstract class XposedModule implements XposedInterface, XposedModuleInterface {
    public XposedModule() {}

    @Override
    public HookBuilder hook(Executable origin) {
        throw new UnsupportedOperationException();
    }

    @Override
    public void log(int priority, String tag, String msg) {
        throw new UnsupportedOperationException();
    }

    @Override
    public void log(int priority, String tag, String msg, Throwable tr) {
        throw new UnsupportedOperationException();
    }
}
"@, $utf8NoBom)
        $stubFiles = @(Get-ChildItem -LiteralPath $stubDir -Filter "*.java" | ForEach-Object { $_.FullName })
        Invoke-CheckedCapture $JavacPath (@("--release", "8", "-d", (Join-Path $work "stubs_classes")) + $stubFiles) | Out-Null
        $apiJarPath = Join-Path $work "libxposed-api-101-stubs.jar"
        [System.IO.Compression.ZipFile]::CreateFromDirectory((Join-Path $work "stubs_classes"), $apiJarPath)
    }

    $javaSrc = Join-Path $root "src\com\mitv\fcitx5tvfix\HookEntry.java"
    Invoke-CheckedCapture $JavacPath @("--release", "8", "-cp", "$androidJar;$apiJarPath", "-d", (Join-Path $work "classes"), $javaSrc) | Out-Null
    $classFiles = @(Get-ChildItem -LiteralPath (Join-Path $work "classes") -Recurse -Filter "*.class" | ForEach-Object { $_.FullName })
    if ($classFiles.Count -eq 0) {
        throw "javac produced no .class files for $javaSrc"
    }
    Invoke-CheckedCapture $d8 (@("--min-api", $minSdk, "--lib", $androidJar, "--lib", $apiJarPath, "--output", (Join-Path $work "dex")) + $classFiles) | Out-Null

    $shippedDexPath = Join-Path $work "shipped_classes.dex"
    $rebuiltDexPath = Join-Path $work "dex\classes.dex"
    [System.IO.File]::WriteAllBytes($shippedDexPath, $shippedDexBytes)
    $shippedDexHash = Get-BytesSha256Hex $shippedDexBytes
    $rebuiltDexHash = (Get-FileHash -LiteralPath $rebuiltDexPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($shippedDexHash -eq $rebuiltDexHash) {
        Write-Host "[OK] Source classes.dex matched BYTE-FOR-BYTE ($rebuiltDexHash)"
    } else {
        $shippedDisasm = Normalize-DexDump (Invoke-CheckedCapture $dexdump @("-d", $shippedDexPath))
        $rebuiltDisasm = Normalize-DexDump (Invoke-CheckedCapture $dexdump @("-d", $rebuiltDexPath))
        if (-not $shippedDisasm.Contains("Class descriptor: Lcom/mitv/fcitx5tvfix/HookEntry;")) {
            throw "Shipped classes.dex is missing HookEntry class!"
        }
        if ($shippedDisasm -ne $rebuiltDisasm) {
            throw "Shipped classes.dex disassembly differs from rebuilt HookEntry.java (shipped=$shippedDexHash rebuilt=$rebuiltDexHash)!"
        }
        Write-Host "[OK] Source classes.dex normalized bytecode parity verified (shipped=$shippedDexHash rebuilt=$rebuiltDexHash)"
    }
} finally {
    $env:JAVA_HOME = $prevJavaHome
    $env:Path = $prevPath
    if (Test-Path -LiteralPath $work) {
        Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
    }
}
