# 打包酱安卓版构建脚本：不依赖 Android Studio / Gradle，直接调 aapt2 + javac + d8 + apksigner。
# 用法：
#   powershell -ExecutionPolicy Bypass -File build.ps1 -AndroidJar <...\android.jar> -BuildTools <...\build-tools\34.0.0>
# 需要 JDK 11+（javac/keytool 在 PATH 里）。

param(
    [Parameter(Mandatory = $true)][string]$AndroidJar,
    [Parameter(Mandatory = $true)][string]$BuildTools,
    [string]$Version = "0.1.1",
    [int]$VersionCode = 1,
    [string]$Manifest = "AndroidManifest.xml",
    [string]$OutName = "",
    [string]$JniLibs = ""
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$repo = Split-Path -Parent $root
$work = Join-Path $root "build"
$assets = Join-Path $root "assets"
$outDir = Join-Path $repo "dist"
if (-not $OutName) { $OutName = "pakgate-android-$Version.apk" }
$apkName = $OutName

Write-Host "==> 清理"
if (Test-Path $work) { Remove-Item -Recurse -Force $work }
New-Item -ItemType Directory -Force -Path $work, $assets, $outDir | Out-Null

Write-Host "==> 把网页版塞进 assets（单一来源：docs/index.html）"
Copy-Item (Join-Path $repo "docs\index.html") (Join-Path $assets "index.html") -Force

Write-Host "==> 塞自解压门模板（打包「不加锁」单文件门用）"
$openerTpl = Join-Path $root "opener\pakgate-opener.exe"
if (-not (Test-Path $openerTpl)) { throw "找不到自解压模板：$openerTpl" }
Copy-Item $openerTpl (Join-Path $assets "pakgate-opener.exe") -Force

Write-Host "==> 编译资源"
& (Join-Path $BuildTools "aapt2.exe") compile --dir (Join-Path $root "res") -o (Join-Path $work "res.zip")
if ($LASTEXITCODE -ne 0) { throw "aapt2 compile 失败" }

Write-Host "==> 链接资源 + 清单"
& (Join-Path $BuildTools "aapt2.exe") link `
    -o (Join-Path $work "app-unaligned.apk") `
    -I $AndroidJar `
    --manifest (Join-Path $root $Manifest) `
    -A $assets `
    --java (Join-Path $work "gen") `
    --min-sdk-version 29 `
    --target-sdk-version 34 `
    --version-code $VersionCode `
    --version-name $Version `
    (Join-Path $work "res.zip")
if ($LASTEXITCODE -ne 0) { throw "aapt2 link 失败" }

Write-Host "==> 编译 Java"
$sources = @(Get-ChildItem (Join-Path $root "src") -Recurse -Filter *.java | ForEach-Object { $_.FullName })
$rjava = Get-ChildItem (Join-Path $work "gen") -Recurse -Filter "R.java" | Select-Object -First 1
if (-not $rjava) { throw "aapt2 没有生成 R.java" }
$sources += $rjava.FullName
& javac -source 11 -target 11 -encoding UTF-8 -nowarn -classpath $AndroidJar -d (Join-Path $work "classes") @sources
if ($LASTEXITCODE -ne 0) { throw "javac 失败" }

Write-Host "==> dex"
New-Item -ItemType Directory -Force -Path (Join-Path $work "dex") | Out-Null
$classes = @(Get-ChildItem (Join-Path $work "classes") -Recurse -Filter *.class | ForEach-Object { $_.FullName })
& (Join-Path $BuildTools "d8.bat") --release --lib $AndroidJar --min-api 29 --output (Join-Path $work "dex") @classes
if ($LASTEXITCODE -ne 0) { throw "d8 失败" }

Write-Host "==> 塞进 classes.dex"
Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
$apkPath = Join-Path $work "app-unaligned.apk"
$zip = [System.IO.Compression.ZipFile]::Open($apkPath, "Update")
try {
    $entry = $zip.CreateEntry("classes.dex", [System.IO.Compression.CompressionLevel]::Optimal)
    $stream = $entry.Open()
    try {
        $bytes = [System.IO.File]::ReadAllBytes((Join-Path $work "dex\classes.dex"))
        $stream.Write($bytes, 0, $bytes.Length)
    } finally { $stream.Close() }
} finally { $zip.Dispose() }

if ($JniLibs) {
    if (-not (Test-Path $JniLibs)) { throw "找不到原生库目录：$JniLibs" }
    Write-Host "==> 塞进原生库（libpakgate_jni.so）"
    $soFiles = @(Get-ChildItem $JniLibs -Recurse -Filter "lib*.so")
    if (-not $soFiles.Count) { throw "原生库目录里没有 .so：$JniLibs" }
    $zip = [System.IO.Compression.ZipFile]::Open($apkPath, "Update")
    try {
        foreach ($so in $soFiles) {
            $abi = Split-Path -Leaf $so.DirectoryName
            $entryName = "lib/$abi/$($so.Name)"
            Write-Host "    $entryName"
            # 清单开了 extractNativeLibs=true，系统安装时会解压，所以 .so 压缩存放能把 APK 体积减半
            $entry = $zip.CreateEntry($entryName, [System.IO.Compression.CompressionLevel]::Optimal)
            $stream = $entry.Open()
            try {
                $bytes = [System.IO.File]::ReadAllBytes($so.FullName)
                $stream.Write($bytes, 0, $bytes.Length)
            } finally { $stream.Close() }
        }
    } finally { $zip.Dispose() }
}

Write-Host "==> 对齐"
& (Join-Path $BuildTools "zipalign.exe") -f -p 4 $apkPath (Join-Path $work "app-aligned.apk")
if ($LASTEXITCODE -ne 0) { throw "zipalign 失败" }

$ks = Join-Path $root "pakgate.p12"
if (-not (Test-Path $ks)) {
    Write-Host "==> 生成签名密钥（只需一次，请保管好，升级要靠它）"
    $ossl = "C:\Program Files\Git\usr\bin\openssl.exe"
    if (-not (Test-Path $ossl)) { throw "找不到 openssl：$ossl" }
    & $ossl req -x509 -newkey rsa:2048 -keyout (Join-Path $work "key.pem") `
        -out (Join-Path $work "cert.pem") -days 10000 -nodes `
        -subj "/CN=pakgate/O=pakgate/C=CN"
    if ($LASTEXITCODE -ne 0) { throw "openssl 生成密钥失败" }
    & $ossl pkcs12 -export -in (Join-Path $work "cert.pem") -inkey (Join-Path $work "key.pem") `
        -out $ks -name pakgate -passout pass:pakgate
    if ($LASTEXITCODE -ne 0) { throw "openssl 导出 p12 失败" }
}

Write-Host "==> 签名"
$final = Join-Path $outDir $apkName
& (Join-Path $BuildTools "apksigner.bat") sign --ks $ks --ks-type PKCS12 `
    --ks-key-alias pakgate --ks-pass pass:pakgate --key-pass pass:pakgate `
    --v1-signing-enabled true --v2-signing-enabled true --v3-signing-enabled true `
    --out $final (Join-Path $work "app-aligned.apk")
if ($LASTEXITCODE -ne 0) { throw "apksigner 失败" }

Write-Host "==> 校验"
& (Join-Path $BuildTools "apksigner.bat") verify --print-certs $final
& (Join-Path $BuildTools "aapt2.exe") dump badging $final | Select-String "package:|sdkVersion|targetSdkVersion|application-label"

Get-Item $final | Select-Object FullName, Length
