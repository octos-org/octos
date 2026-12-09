#!/usr/bin/env bash
# Bundle the release binaries + canonical model catalog into one archive.
#
# Single source of truth for WHAT ships in an octos release. Previously this
# list was copy-pasted across ci.yml, release.yml and release-dispatch.yml and
# had already drifted (skill-evolve was compiled but never bundled;
# model_catalog.json was only bundled by release-dispatch).
#
# Usage: scripts/bundle-release.sh <output.tar.gz|output.zip>
#
# Every binary is REQUIRED — a missing build output fails the step. The old
# inline loops used `cp ... 2>/dev/null || true`, which shipped incomplete
# bundles silently.
set -euo pipefail

BINARIES=(
  octos
  octos-sandbox
  deep-search
  deep_crawl
  voice
  weather
  office
  smart_home
)

out="${1:?usage: bundle-release.sh <output.tar.gz|output.zip>}"
# Normalise to an absolute path — the archive is written from inside dist/.
case "$out" in
  /*) ;;
  *) out="$(pwd)/$out" ;;
esac

rm -rf dist
mkdir dist
missing=0
release_dir="${CARGO_TARGET_DIR:-target}/release"
for b in "${BINARIES[@]}"; do
  src="$release_dir/$b"
  if [ ! -f "$src" ] && [ -f "$release_dir/$b.exe" ]; then
    src="$release_dir/$b.exe"
  fi
  if [ ! -f "$src" ]; then
    echo "error: missing build output: $release_dir/$b" >&2
    missing=1
    continue
  fi
  cp "$src" dist/
done
if [ "$missing" != 0 ]; then
  echo "error: refusing to bundle an incomplete release" >&2
  exit 1
fi

# Linux bundles must start on the oldest supported distro (Ubuntu 22.04,
# glibc 2.35): a build on a newer runner silently links newer GLIBC symbols.
glibc_max="${OCTOS_GLIBC_MAX:-2.35}"
for f in dist/*; do
  if [ "$(head -c 4 "$f" | od -An -c | tr -d ' ')" = '177ELF' ]; then
    need=$(objdump -T "$f" | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -Vu | tail -1)
    if [ -n "$need" ] && [ "$(printf '%s\n%s\n' "$need" "$glibc_max" | sort -V | tail -1)" != "$glibc_max" ]; then
      echo "error: $f needs GLIBC_$need, above the GLIBC_$glibc_max baseline" >&2
      missing=1
    fi
  fi
done
if [ "$missing" != 0 ]; then
  echo "error: refusing to bundle binaries that need a newer glibc" >&2
  exit 1
fi

# Canonical model catalog (model-provisioning SSOT) ships next to the binary.
cp model_catalog.json dist/

case "$out" in
  *.tar.gz) (cd dist && tar czf "$out" *) ;;
  *.zip) (cd dist && 7z a "$out" ./*) ;;
  *) echo "error: unknown archive format: $out (want .tar.gz or .zip)" >&2; exit 1 ;;
esac

# Checksum sidecar so installers can verify the download (`sha256sum -c`
# format) — without it octoscode's auto-provision silently skips verification
# (#1929). macOS runners ship shasum instead of sha256sum; output is identical.
if command -v sha256sum >/dev/null 2>&1; then
  (cd "$(dirname "$out")" && sha256sum "$(basename "$out")" > "$(basename "$out").sha256")
else
  (cd "$(dirname "$out")" && shasum -a 256 "$(basename "$out")" > "$(basename "$out").sha256")
fi

echo "bundled $out:"
case "$out" in
  *.tar.gz) tar tzf "$out" ;;
  *.zip) 7z l "$out" ;;
esac
