#!/usr/bin/env sh
# Download the standard compression corpora (Silesia, enwik8) into corpora/ (git-ignored).
# Each archive is fetched into corpora/.download and extracted into its own folder
# (corpora/silesia, corpora/enwik8). Entry names are checked before extraction so an
# archive cannot write outside its folder. Existing folders are kept unless FORCE=1.
# Then: tenfold corpus-bench corpora/silesia
set -eu

root="$(cd "$(dirname "$0")/.." && pwd)/corpora"
cache="$root/.download"
mkdir -p "$cache"

fetch() {
  name="$1"
  url="$2"
  dest="$root/$name"
  if [ -d "$dest" ] && [ "${FORCE:-0}" != 1 ]; then
    echo "$name: present, skipping (FORCE=1 to refetch)"
    return
  fi
  zip="$cache/$name.zip"
  if [ "${FORCE:-0}" = 1 ] || [ ! -f "$zip" ]; then
    echo "$name: downloading $url"
    curl -fsSL -o "$zip" "$url"
  fi
  if unzip -Z1 "$zip" | grep -Eq '(^[/\\])|(\.\.)|(:)'; then
    echo "$name: unsafe entry name in archive" >&2
    exit 1
  fi
  rm -rf "$dest"
  mkdir -p "$dest"
  unzip -q "$zip" -d "$dest"
  echo "$name: $(du -sk "$dest" | cut -f1) KiB in $dest"
}

fetch silesia 'https://sun.aei.polsl.pl//~sdeor/corpus/silesia.zip'
fetch enwik8 'http://mattmahoney.net/dc/enwik8.zip'
