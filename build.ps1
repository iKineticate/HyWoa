# HyWoA 统一编译脚本：
#   .\build.ps1          -> cargo build --release，运行目录 target\release\hywoa\
#   .\build.ps1 -Debug   -> cargo build，运行目录 target\debug\hywoa\
# 直接运行 cargo build 不会执行这里的同步步骤。
param([switch]$Debug)

$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$env:PATH = "$env:USERPROFILE\.cargo\bin;" + $env:PATH

$buildProfile = if ($Debug) { 'debug' } else { 'release' }
$targetDir = Join-Path $root 'target'
$env:CARGO_TARGET_DIR = $targetDir

Push-Location $root
try {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        Write-Error '找不到 cargo，请先安装 Rust 或把 ~/.cargo/bin 加入 PATH'
        exit 1
    }

    if ($Debug) {
        & cargo build
    }
    else {
        & cargo build --release
    }
    if ($LASTEXITCODE -ne 0) {
        Write-Error "cargo 编译失败（exit $LASTEXITCODE）"
        exit $LASTEXITCODE
    }

    $ErrorActionPreference = 'Stop'
    $profileDir = Join-Path $targetDir $buildProfile
    $exe = Join-Path $profileDir 'hywoa.exe'
    if (-not (Test-Path $exe)) {
        throw "找不到编译产物：$exe"
    }

    $outDir = Join-Path $profileDir 'hywoa'
    New-Item -ItemType Directory -Force -Path $outDir | Out-Null
    Copy-Item $exe (Join-Path $outDir 'hywoa.exe') -Force

    # 运行时 SDK 来自项目根目录的 sdk\（geniex.dll + llama_cpp）。
    $sdkSrc = Join-Path $root 'sdk'
    if (-not (Test-Path $sdkSrc)) {
        throw "找不到 SDK 源目录：$sdkSrc"
    }
    $sdkDst = Join-Path $outDir 'sdk'
    if (Test-Path $sdkDst) {
        Remove-Item $sdkDst -Recurse -Force
    }
    Copy-Item $sdkSrc $sdkDst -Recurse -Force

    # 模型需要用户手动放到 target\<profile>\hywoa\models。
    # 当前 profile 没有时，从另一个 profile 的 hywoa\models 硬链接过来，避免复制 5GB；
    # 两边都没有时只警告，不报错、不自动下载。
    $modelsDst = Join-Path $outDir 'models'
    if (-not (Test-Path $modelsDst)) {
        $otherProfile = if ($buildProfile -eq 'release') { 'debug' } else { 'release' }
        $otherModels = Join-Path $targetDir "$otherProfile\hywoa\models"
        if (Test-Path $otherModels) {
            New-Item -ItemType Directory -Force -Path $modelsDst | Out-Null
            Get-ChildItem $otherModels -File | ForEach-Object {
                $to = Join-Path $modelsDst $_.Name
                try {
                    New-Item -ItemType HardLink -Path $to -Target $_.FullName -ErrorAction Stop | Out-Null
                }
                catch {
                    Copy-Item $_.FullName $to -Force
                }
            }
        }
        else {
            Write-Warning "target\$buildProfile\hywoa\models 还没有模型；请手动把 .gguf 放到这里（不会自动下载）。"
        }
    }

    Write-Host "已编译并同步：$outDir\hywoa.exe"
}
finally {
    Pop-Location
}
