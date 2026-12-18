param(
    [switch]$NoBundledFont,
    # WebAssembly SIMD (128-bit) speeds up JPEG decoding and image drawing; every current
    # browser, Node.js, Bun and Deno support it. -NoSimd builds for older runtimes.
    [switch]$NoSimd
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    $args = @('build', '-p', 'fpdf-wasm', '--target', 'wasm32-unknown-unknown', '--profile', 'wasm-release')
    if ($NoBundledFont) {
        $args += '--no-default-features'
    }
    $env:RUSTFLAGS = if ($NoSimd) { '-D warnings' } else { '-D warnings -C target-feature=+simd128' }
    & cargo @args
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    $dist = Join-Path $PSScriptRoot 'dist'
    if (Test-Path $dist) {
        Remove-Item -Recurse -Force $dist
    }
    New-Item -ItemType Directory -Force -Path $dist | Out-Null

    $wasmSrc = Join-Path $root 'target\wasm32-unknown-unknown\wasm-release\fpdf_wasm.wasm'
    $wasmDst = Join-Path $dist 'fpdf_wasm.wasm'
    Copy-Item $wasmSrc $wasmDst -Force

    if (Get-Command wasm-opt -ErrorAction SilentlyContinue) {
        $features = @('--enable-bulk-memory', '--enable-sign-ext')
        if (-not $NoSimd) { $features += '--enable-simd' }
        & wasm-opt -O3 @features -o $wasmDst $wasmDst
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }

    Copy-Item (Join-Path $PSScriptRoot 'js\*') $dist -Force
    Copy-Item (Join-Path $PSScriptRoot 'README.md') (Join-Path $dist 'README.md') -Force
    Copy-Item (Join-Path $PSScriptRoot 'llms.txt') (Join-Path $dist 'llms.txt') -Force
    Copy-Item (Join-Path $root 'LICENSE') (Join-Path $dist 'LICENSE') -Force
    if (-not $NoBundledFont) {
        Copy-Item (Join-Path $PSScriptRoot 'fonts\LICENSE_LIBERATION') (Join-Path $dist 'LICENSE_LIBERATION') -Force
    }

    $size = (Get-Item $wasmDst).Length
    Write-Output ("Built {0} ({1:N0} bytes / {2:N1} KB)" -f $wasmDst, $size, ($size / 1024.0))
} finally {
    Pop-Location
}
