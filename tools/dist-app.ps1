# Build the tenfold desktop app as one self-contained exe in dist\.
#
# - Static C runtime (+crt-static) and baseline x86-64 code, so it runs on a clean
#   Windows PC without the Visual C++ redistributable.
# - The flags apply only to this build: it uses its own target dir and an explicit
#   --target, so build scripts and the rest of the workspace build as usual.
# - Needs the x86_64-pc-windows-msvc target and the MSVC build tools.
#
# Usage: powershell -ExecutionPolicy Bypass -File tools\dist-app.ps1

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$target = 'x86_64-pc-windows-msvc'
$targetDir = Join-Path $root 'target\dist'
$dist = Join-Path $root 'dist'

$env:RUSTFLAGS = '-C target-feature=+crt-static -C target-cpu=x86-64'
& cargo build --release --locked -p tenfold-app --target $target --target-dir $targetDir
if ($LASTEXITCODE -ne 0) { throw "cargo build failed ($LASTEXITCODE)" }
Remove-Item Env:RUSTFLAGS

$built = Join-Path $targetDir "$target\release\tenfold-app.exe"
New-Item -ItemType Directory -Force $dist | Out-Null
$exe = Join-Path $dist 'tenfold-app.exe'
Copy-Item $built $exe -Force

# The C runtime must be linked in: no import of the VC++ runtime DLLs.
$text = [System.Text.Encoding]::ASCII.GetString([System.IO.File]::ReadAllBytes($exe))
foreach ($dll in 'vcruntime140.dll', 'vcruntime140_1.dll', 'msvcp140.dll', 'api-ms-win-crt-') {
    if ($text.IndexOf($dll, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
        throw "dist\tenfold-app.exe imports $($dll): the C runtime is not linked statically"
    }
}

$size = (Get-Item $exe).Length
$hash = (Get-FileHash -Algorithm SHA256 $exe).Hash.ToLowerInvariant()
'{0}' -f $exe
'size   {0:N0} bytes ({1:N1} MiB)' -f $size, ($size / 1MB)
'sha256 {0}' -f $hash
