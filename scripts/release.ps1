# pakgate 发版脚本：编译 -> 组装成品 -> 打 zip -> 算 sha256 -> gh 发布
#
# 用法：
#   .\scripts\release.ps1                       # 完整发版（需要 gh 已登录）
#   .\scripts\release.ps1 -NoPublish            # 只编译和打包，不上传
#   .\scripts\release.ps1 -NotesFile .\notes.md # 用指定文件当 release 说明
#
# 说明：
#   - 版本号从 Cargo.toml 读取，tag 自动加 v 前缀
#   - 成品目录与 zip 都放在 C:\AI\RUST\成品（可用 -OutRoot 改）
#   - 发布走 gh CLI，不需要浏览器；首次使用先 winget install GitHub.cli 并 gh auth login

param(
    [switch]$NoPublish,
    [string]$NotesFile = "",
    [string]$OutRoot = "C:\AI\RUST\成品"
)

# PowerShell 5 坑：Stop 模式下原生命令往 stderr 写东西（cargo 的 warning）会直接中止脚本，
# 这里统一用 Continue + 检查退出码，关键文件操作单独 -ErrorAction Stop
$ErrorActionPreference = "Continue"

# ---- 1. 定位仓库根目录 ----
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

# ---- 2. 读版本号 ----
$cargo = Get-Content (Join-Path $root "Cargo.toml") -Raw
if ($cargo -notmatch '(?m)^version\s*=\s*"([^"]+)"') {
    throw "Cargo.toml 里没找到 version"
}
$ver = $Matches[1]
$tag = "v$ver"
Write-Host "版本    $ver（tag: $tag）"

# ---- 3. 提醒未提交的改动 ----
$dirty = git status --porcelain 2>$null
if ($dirty) {
    Write-Warning "工作区有未提交改动，发版前建议先 commit，否则发布的内容与源码不一致"
}

# ---- 4. 编译 ----
Write-Host "编译    cargo build --release ..."
cargo build --release 2>&1 | ForEach-Object {
    if ($_ -is [System.Management.Automation.ErrorRecord]) { Write-Host $_.Exception.Message }
    else { Write-Host "$_" }
}
if ($LASTEXITCODE -ne 0) { throw "编译失败，已中止" }

# ---- 5. 组装成品目录 ----
$stage = Join-Path $OutRoot "pakgate-$ver"
New-Item -ItemType Directory -Force -Path $stage -ErrorAction Stop | Out-Null
Copy-Item (Join-Path "G:\RUST\target\pakgate\release" "pakgate.exe") $stage -Force -ErrorAction Stop
Copy-Item (Join-Path "G:\RUST\target\pakgate\release" "pakgate-opener.exe") $stage -Force -ErrorAction Stop
Copy-Item (Join-Path $root "README.md") $stage -Force -ErrorAction Stop
Copy-Item (Join-Path $root "LICENSE") $stage -Force -ErrorAction Stop
Write-Host "成品    $stage"

# ---- 6. 打 zip 并算 sha256 ----
$zip = Join-Path $OutRoot "pakgate-$ver-win64.zip"
if (Test-Path $zip) { Remove-Item $zip -Force -ErrorAction Stop }
Compress-Archive -Path (Join-Path $stage "*") -DestinationPath $zip -CompressionLevel Optimal -ErrorAction Stop
$sha = (Get-FileHash $zip -Algorithm SHA256).Hash
$size = (Get-Item $zip).Length
Write-Host "压缩包  $zip"
Write-Host "大小    $size 字节"
Write-Host "sha256  $sha"

if ($NoPublish) {
    Write-Host "已跳过发布（-NoPublish）"
    exit 0
}

# ---- 7. 检查 gh CLI ----
if (-not (Get-Command gh -ErrorAction SilentlyContinue)) {
    throw "没找到 gh CLI。先装：winget install GitHub.cli，然后 gh auth login"
}
gh auth status *> $null
if ($LASTEXITCODE -ne 0) { throw "gh 未登录，先执行 gh auth login" }

# 这个 tag 已经发过就直接停下，避免覆盖
gh release view $tag *> $null
if ($LASTEXITCODE -eq 0) {
    throw "Release $tag 已存在。要重发请先在网页上删除，或手动改版本号"
}

# ---- 8. 发布 ----
$title = "pakgate $ver · 打包酱"
if ($NotesFile) {
    if (-not (Test-Path $NotesFile)) { throw "找不到说明文件：$NotesFile" }
    gh release create $tag $zip --title $title --notes-file $NotesFile --latest 2>&1 | ForEach-Object { Write-Host $_ }
} else {
    $notes = "完整说明见 README：https://github.com/a1843090671/pakgate#readme`n`nsha256: $sha"
    gh release create $tag $zip --title $title --notes $notes --latest 2>&1 | ForEach-Object { Write-Host $_ }
}
if ($LASTEXITCODE -ne 0) { throw "gh release create 失败" }

Write-Host "发布完成 https://github.com/a1843090671/pakgate/releases/tag/$tag"
