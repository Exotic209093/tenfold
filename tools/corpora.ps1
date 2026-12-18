<#
.SYNOPSIS
  Download the standard compression corpora (Silesia, enwik8) into corpora/ (git-ignored).
.DESCRIPTION
  Each archive is fetched into corpora/.download and extracted into its own folder
  (corpora/silesia, corpora/enwik8). Entry names are checked before extraction so an
  archive cannot write outside its folder. Existing folders are kept unless -Force.
  Then: tenfold corpus-bench corpora/silesia
#>
param([switch]$Force)

$ErrorActionPreference = 'Stop'
$root = Join-Path (Split-Path -Parent $PSScriptRoot) 'corpora'
$cache = Join-Path $root '.download'
New-Item -ItemType Directory -Force $cache | Out-Null

$sets = @(
  @{ Name = 'silesia'; Url = 'https://sun.aei.polsl.pl//~sdeor/corpus/silesia.zip' },
  @{ Name = 'enwik8';  Url = 'http://mattmahoney.net/dc/enwik8.zip' }
)

Add-Type -AssemblyName System.IO.Compression.FileSystem

foreach ($s in $sets) {
  $dest = Join-Path $root $s.Name
  if ((Test-Path $dest) -and -not $Force) {
    Write-Host "$($s.Name): present, skipping (use -Force to refetch)"
    continue
  }
  $zip = Join-Path $cache "$($s.Name).zip"
  if ($Force -or -not (Test-Path $zip)) {
    Write-Host "$($s.Name): downloading $($s.Url)"
    Invoke-WebRequest -Uri $s.Url -OutFile $zip -UseBasicParsing
  }
  $archive = [System.IO.Compression.ZipFile]::OpenRead($zip)
  try {
    foreach ($e in $archive.Entries) {
      if ($e.FullName -match '(^[\\/])|(\.\.)|(:)') { throw "$($s.Name): unsafe entry name '$($e.FullName)'" }
    }
  } finally { $archive.Dispose() }
  if (Test-Path $dest) { Remove-Item -Recurse -Force $dest }
  Expand-Archive -Path $zip -DestinationPath $dest
  $bytes = (Get-ChildItem $dest -Recurse -File | Measure-Object Length -Sum).Sum
  Write-Host "$($s.Name): $bytes bytes in $dest"
}
