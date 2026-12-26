<#
.SYNOPSIS
    Reproducible build & v2/v3 signing script for Fcitx5TvFix Xposed/Vector module (Modern Xposed API 101).

.EXAMPLE
    .\build.ps1 `
      -AndroidSdk "D:\Android\Sdk" `
      -LibXposedApiJar "D:\libs\api-101.jar" `
      -Keystore "..\Fcitx5TvFix\release.jks" `
      -KeyAlias "fcitx5tv" `
      -StorePass $env:FCITX5_STORE_PASS `
      -KeyPass $env:FCITX5_KEY_PASS
#>
param(
    [string]$AndroidSdk = $(if ($env:ANDROID_HOME) { $env:ANDROID_HOME } else { $env:ANDROID_SDK_ROOT }),
    [string]$BuildToolsVersion = "34.0.0",
    [int]$CompileSdk = 34,
    [Parameter(Mandatory = $true)]
    [string]$LibXposedApiJar,
    [Parameter(Mandatory = $true)]
    [string]$Keystore,
    [Parameter(Mandatory = $true)]
    [string]$KeyAlias,
    [Parameter(Mandatory = $true)]
    [string]$StorePass,
    [string]$KeyPass = "",
    [string]$OutApk = "Fcitx5TvFix-v1.0.1.apk"
)

$ErrorActionPreference = "Stop"
if ($PSVersionTable.PSVersion -ge [version]"7.3") {
    $PSNativeCommandUseErrorActionPreference = $true
}

function Invoke-Checked {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [Parameter(Mandatory = $true)][string[]]$Arguments
    )
    $global:LASTEXITCODE = 0
    & $FilePath @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "Command failed with exit code ${LASTEXITCODE}: $FilePath"
    }
}

if (-not $AndroidSdk -or -not (Test-Path -LiteralPath $AndroidSdk)) {
    throw "Android SDK not found. Pass -AndroidSdk or set ANDROID_HOME."
}
if (-not (Test-Path -LiteralPath $LibXposedApiJar)) {
    throw "libxposed API jar not found: $LibXposedApiJar"
}
if (-not (Test-Path -LiteralPath $Keystore)) {
    throw "Keystore not found: $Keystore"
}
if (-not $KeyPass) {
    $KeyPass = $StorePass
}

$buildToolsRoot = Join-Path $AndroidSdk "build-tools"
if (-not $BuildToolsVersion) {
    $BuildToolsVersion = "34.0.0"
}
$btDir = Join-Path $buildToolsRoot $BuildToolsVersion
if (-not (Test-Path -LiteralPath $btDir)) {
    throw "Android SDK build-tools;$BuildToolsVersion not found at $btDir. Install pinned build-tools;$BuildToolsVersion (or pass -BuildToolsVersion explicitly)."
}
$androidJar = Join-Path $AndroidSdk "platforms\android-$CompileSdk\android.jar"
if (-not (Test-Path -LiteralPath $androidJar)) {
    throw "android.jar not found: $androidJar"
}

$aapt2 = Join-Path $btDir "aapt2.exe"
$d8 = Join-Path $btDir "d8.bat"
$zipalign = Join-Path $btDir "zipalign.exe"
$apksigner = Join-Path $btDir "apksigner.bat"
foreach ($tool in @($aapt2, $d8, $zipalign, $apksigner)) {
    if (-not (Test-Path -LiteralPath $tool)) {
        throw "Required build tool missing: $tool"
    }
}

$root = $PSScriptRoot
$work = Join-Path $root "_build_tmp"
if (Test-Path -LiteralPath $work) {
    Remove-Item -LiteralPath $work -Recurse -Force
}
New-Item -ItemType Directory -Path "$work\res_flat", "$work\classes", "$work\dex", "$work\apk_stage" -Force | Out-Null

try {
    $manifestPath = Join-Path $root "AndroidManifest.xml"
    [xml]$manifestXml = Get-Content -LiteralPath $manifestPath -Raw
    $androidNs = "http://schemas.android.com/apk/res/android"
    $usesSdk = $manifestXml.manifest.'uses-sdk'
    $minSdk = if ($usesSdk) { $usesSdk.GetAttribute("minSdkVersion", $androidNs) } else { "" }
    if (-not $minSdk) {
        $minSdk = "26"
    }

    # 1. Compile resources & link manifest
    Invoke-Checked $aapt2 @("compile", "--dir", (Join-Path $root "res"), "-o", (Join-Path $work "res_flat\resources.zip"))
    $unsignedApk = Join-Path $work "unsigned.apk"
    Invoke-Checked $aapt2 @(
        "link",
        "-I", $androidJar,
        "--manifest", $manifestPath,
        "-o", $unsignedApk,
        (Join-Path $work "res_flat\resources.zip")
    )

    # 2. Compile Java source to Java 8 bytecode and desugar to DEX with D8 (minSdk from AndroidManifest.xml)
    #    Accepts either an official io.github.libxposed:api .aar or an extracted classes.jar.
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $apiClasspath = (Resolve-Path -LiteralPath $LibXposedApiJar).Path
    if ($apiClasspath.EndsWith(".aar", [System.StringComparison]::OrdinalIgnoreCase)) {
        $extractedApiJar = Join-Path $work "libxposed-api-classes.jar"
        $aarZip = [System.IO.Compression.ZipFile]::OpenRead($apiClasspath)
        try {
            $jarEntry = $aarZip.GetEntry("classes.jar")
            if (-not $jarEntry) { throw "classes.jar missing from AAR: $apiClasspath" }
            $fsOut = [System.IO.File]::Create($extractedApiJar)
            $inStream = $jarEntry.Open()
            try { $inStream.CopyTo($fsOut) } finally { $inStream.Dispose(); $fsOut.Dispose() }
        } finally {
            $aarZip.Dispose()
        }
        $apiClasspath = $extractedApiJar
    }
    $javaSrc = Join-Path $root "src\com\mitv\fcitx5tvfix\HookEntry.java"
    Invoke-Checked "javac" @("--release", "8", "-cp", "$androidJar;$apiClasspath", "-d", (Join-Path $work "classes"), $javaSrc)
    $classFiles = @(Get-ChildItem -LiteralPath (Join-Path $work "classes") -Recurse -Filter "*.class" | ForEach-Object { $_.FullName })
    if ($classFiles.Count -eq 0) { throw "javac produced no .class files" }
    Invoke-Checked $d8 (@("--min-api", $minSdk, "--lib", $androidJar, "--lib", $apiClasspath, "--output", (Join-Path $work "dex")) + $classFiles)

    # 3. Merge classes.dex and META-INF/xposed/* into unsigned APK
    $zip = [System.IO.Compression.ZipFile]::Open($unsignedApk, [System.IO.Compression.ZipArchiveMode]::Update)
    try {
        [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
            $zip, (Join-Path $work "dex\classes.dex"), "classes.dex", [System.IO.Compression.CompressionLevel]::Optimal
        ) | Out-Null
        foreach ($metaName in @("module.prop", "scope.list", "java_init.list")) {
            $metaSrc = Join-Path $root "META-INF\xposed\$metaName"
            [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
                $zip, $metaSrc, "META-INF/xposed/$metaName", [System.IO.Compression.CompressionLevel]::Optimal
            ) | Out-Null
        }
    } finally {
        $zip.Dispose()
    }

    # 4. Align and sign into a temp APK first, verify the NEW APK, then atomically move to target.
    #    Pass secrets via temporary environment variables so they never appear on the command line.
    $alignedApk = Join-Path $work "aligned.apk"
    $signedTmp = Join-Path $work "signed.apk"
    Invoke-Checked $zipalign @("-f", "-p", "4", $unsignedApk, $alignedApk)
    $outPath = if ([System.IO.Path]::IsPathRooted($OutApk)) { $OutApk } else { Join-Path $root $OutApk }
    $env:FCITX5_TMP_KS_PASS = $StorePass
    $env:FCITX5_TMP_KEY_PASS = $KeyPass
    Invoke-Checked $apksigner @(
        "sign",
        "--ks", $Keystore,
        "--ks-key-alias", $KeyAlias,
        "--ks-pass", "env:FCITX5_TMP_KS_PASS",
        "--key-pass", "env:FCITX5_TMP_KEY_PASS",
        "--v1-signing-enabled", "true",
        "--v2-signing-enabled", "true",
        "--v3-signing-enabled", "true",
        "--v4-signing-enabled", "false",
        "--out", $signedTmp,
        $alignedApk
    )
    if (-not (Test-Path -LiteralPath $signedTmp)) {
        throw "apksigner did not produce $signedTmp"
    }
    Invoke-Checked $apksigner @("verify", "--verbose", $signedTmp)
    Move-Item -LiteralPath $signedTmp -Destination $outPath -Force
    Write-Host "Built & signed: $outPath (build-tools $BuildToolsVersion)"
} finally {
    Remove-Item Env:FCITX5_TMP_KS_PASS -ErrorAction SilentlyContinue
    Remove-Item Env:FCITX5_TMP_KEY_PASS -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $work) {
        Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
    }
}
