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
    [string]$BuildToolsVersion = "",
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
    [string]$OutApk = "Fcitx5TvFix-v1.0.0.apk"
)

$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $true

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
    $latestBt = Get-ChildItem -LiteralPath $buildToolsRoot -Directory | Sort-Object Name -Descending | Select-Object -First 1
    if (-not $latestBt) { throw "No build-tools found under $buildToolsRoot" }
    $BuildToolsVersion = $latestBt.Name
}
$btDir = Join-Path $buildToolsRoot $BuildToolsVersion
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
    # 1. Compile resources & link manifest
    & $aapt2 compile --dir (Join-Path $root "res") -o (Join-Path $work "res_flat\resources.zip")
    $unsignedApk = Join-Path $work "unsigned.apk"
    & $aapt2 link `
        -I $androidJar `
        --manifest (Join-Path $root "AndroidManifest.xml") `
        -o $unsignedApk `
        (Join-Path $work "res_flat\resources.zip")

    # 2. Compile Java source to Java 8 bytecode and desugar to DEX with D8 (minSdk 26)
    $javaSrc = Join-Path $root "src\com\mitv\fcitx5tvfix\HookEntry.java"
    & javac --release 8 -cp "$androidJar;$LibXposedApiJar" -d (Join-Path $work "classes") $javaSrc
    $classFiles = @(Get-ChildItem -LiteralPath (Join-Path $work "classes") -Recurse -Filter "*.class" | ForEach-Object { $_.FullName })
    & $d8 --min-api 26 --lib $androidJar --lib $LibXposedApiJar --output (Join-Path $work "dex") @classFiles

    # 3. Merge classes.dex and META-INF/xposed/* into unsigned APK
    Add-Type -AssemblyName System.IO.Compression.FileSystem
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

    # 4. Align and sign with APK Signature Scheme v1+v2+v3 (required by Android 11+/14)
    $alignedApk = Join-Path $work "aligned.apk"
    & $zipalign -f -p 4 $unsignedApk $alignedApk
    $outPath = if ([System.IO.Path]::IsPathRooted($OutApk)) { $OutApk } else { Join-Path $root $OutApk }
    & $apksigner sign `
        --ks $Keystore `
        --ks-key-alias $KeyAlias `
        --ks-pass "pass:$StorePass" `
        --key-pass "pass:$KeyPass" `
        --v1-signing-enabled true `
        --v2-signing-enabled true `
        --v3-signing-enabled true `
        --v4-signing-enabled false `
        --out $outPath `
        $alignedApk
    & $apksigner verify --verbose $outPath
    Write-Host "Built & signed: $outPath"
} finally {
    if (Test-Path -LiteralPath $work) {
        Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
    }
}
