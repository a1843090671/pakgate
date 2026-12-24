# 交叉编译安卓原生内核 libpakgate_jni.so（需要 Android NDK + rustup target add aarch64-linux-android x86_64-linux-android）
# 用法：powershell -ExecutionPolicy Bypass -File build_native.ps1 [-Ndk <NDK 目录>] [-Abis arm64-v8a,x86_64] [-Legacy]
# 默认构建 LZ4 专属版 .so（无旧格式引擎）；加 -Legacy 构建完整版 .so（含 zip/7z/rar/tar 等旧格式）
# 产物：android/jni/libs/<abi>/libpakgate_jni.so

param(
    [string]$Ndk = "",
    [string[]]$Abis = @("arm64-v8a", "armeabi-v7a"),
    [string]$OutDir = "",
    [switch]$Legacy
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
if (-not $Ndk) {
    if ($env:ANDROID_NDK_HOME) { $Ndk = $env:ANDROID_NDK_HOME }
    elseif ($env:ANDROID_NDK_ROOT) { $Ndk = $env:ANDROID_NDK_ROOT }
    else { $Ndk = Join-Path $env:TEMP "pakgate_ndk\android-ndk-r29" }
}
$bin = Join-Path $Ndk "toolchains\llvm\prebuilt\windows-x86_64\bin"
if (-not (Test-Path $bin)) { throw "找不到 NDK：$Ndk（用 -Ndk 指定，或设 ANDROID_NDK_HOME）" }
if (-not $OutDir) { $OutDir = Join-Path $root "jni\libs" }

$map = @{
    "arm64-v8a"   = @{ Triple = "aarch64-linux-android";   Prefix = "aarch64-linux-android29" }
    "armeabi-v7a" = @{ Triple = "armv7-linux-androideabi"; Prefix = "armv7a-linux-androideabi29" }
    "x86_64"      = @{ Triple = "x86_64-linux-android";    Prefix = "x86_64-linux-android29" }
}

$env:ANDROID_NDK_HOME = $Ndk
$env:ANDROID_NDK_ROOT = $Ndk

foreach ($abi in $Abis) {
    if (-not $map.ContainsKey($abi)) { throw "不支持的 ABI：$abi" }
    $m = $map[$abi]
    $triple = $m.Triple
    $upper = $triple.ToUpper().Replace("-", "_")
    $under = $triple.Replace("-", "_")
    $clang = Join-Path $bin ($m.Prefix + "-clang.cmd")
    $clangxx = Join-Path $bin ($m.Prefix + "-clang++.cmd")
    $ar = Join-Path $bin "llvm-ar.exe"

    [Environment]::SetEnvironmentVariable("CARGO_TARGET_${upper}_LINKER", $clang, "Process")
    [Environment]::SetEnvironmentVariable("CC_$triple", $clang, "Process")
    [Environment]::SetEnvironmentVariable("CXX_$triple", $clangxx, "Process")
    [Environment]::SetEnvironmentVariable("AR_$triple", $ar, "Process")
    [Environment]::SetEnvironmentVariable("CC_$under", $clang, "Process")
    [Environment]::SetEnvironmentVariable("CXX_$under", $clangxx, "Process")
    [Environment]::SetEnvironmentVariable("AR_$under", $ar, "Process")

    Write-Host "==> 编译 $abi ($triple)"
    Push-Location (Join-Path $root "jni")
    try {
        $cargoArgs = @("build", "--release", "--target", $triple)
        if ($Legacy) { $cargoArgs += @("--features", "legacy") }
        cargo @cargoArgs
        if ($LASTEXITCODE -ne 0) { throw "编译失败：$abi" }
    } finally {
        Pop-Location
    }
    $so = Join-Path "G:\RUST\target\pakgate_jni" "$triple\release\libpakgate_jni.so"
    $dst = Join-Path $OutDir $abi
    New-Item -ItemType Directory -Force -Path $dst | Out-Null
    Copy-Item $so (Join-Path $dst "libpakgate_jni.so") -Force
    Get-Item (Join-Path $dst "libpakgate_jni.so") | Select-Object FullName, Length
}
