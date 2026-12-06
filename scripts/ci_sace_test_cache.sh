#!/usr/bin/env bash
# Fail-open helper to import/export SACE's portable test-cache bundle in CI (#360).
#
# Usage:
#   bash scripts/ci_sace_test_cache.sh import [bundle_path]
#   bash scripts/ci_sace_test_cache.sh export [bundle_path]
#
# Fails open so CI stays green before `sace cache import|export` is available,
# on cold caches, or on corrupt/incompatible cache artifacts.
set -euo pipefail

action="${1:-}"
bundle="${2:-.sace-ci-cache/test-cache.zst}"

emit_output() {
  if [ -n "${GITHUB_OUTPUT:-}" ]; then
    printf '%s=%s\n' "$1" "$2" >>"$GITHUB_OUTPUT"
  fi
}

find_sace_bin() {
  if [ -n "${SACE_BIN:-}" ] && [ -x "${SACE_BIN}" ]; then
    printf '%s\n' "${SACE_BIN}"
    return 0
  fi
  local candidate
  for candidate in ./target/debug/sace ./target/debug/sace.exe ./target/release/sace ./target/release/sace.exe; do
    if [ -x "$candidate" ]; then
      printf '%s\n' "$candidate"
      return 0
    fi
  done
  if command -v sace >/dev/null 2>&1; then
    command -v sace
    return 0
  fi
  return 1
}

case "$action" in
  import | export) ;;
  *)
    echo "usage: $0 <import|export> [bundle_path]" >&2
    exit 2
    ;;
esac

if [ "$action" = "import" ] && [ ! -s "$bundle" ]; then
  echo "SACE test-cache bundle not present at $bundle; skipping import."
  emit_output imported false
  exit 0
fi

sace_bin=""
if ! sace_bin="$(find_sace_bin)"; then
  echo "sace binary not found; skipping test-cache $action (fail-open)."
  emit_output "${action}ed" false
  exit 0
fi

# Probe whether this build of `sace` supports `sace cache <action>`.
help_out=""
if ! help_out="$("$sace_bin" cache "$action" --help 2>&1)"; then
  echo "sace cache $action not supported by $sace_bin; skipping (fail-open)."
  emit_output "${action}ed" false
  exit 0
fi

if [ "$action" = "import" ]; then
  case "$help_out" in
    *--file*) cmd=("$sace_bin" cache import --file "$bundle") ;;
    *--in*) cmd=("$sace_bin" cache import --in "$bundle") ;;
    *) cmd=("$sace_bin" cache import "$bundle") ;;
  esac
  if "${cmd[@]}"; then
    echo "Imported SACE test-cache bundle from $bundle."
    emit_output imported true
  else
    echo "::warning::sace cache import failed for $bundle (continuing fail-open)."
    emit_output imported false
  fi
  exit 0
fi

mkdir -p "$(dirname "$bundle")"
tmp_bundle="${bundle}.tmp.$$"
rm -f "$tmp_bundle"
case "$help_out" in
  *--out*) cmd=("$sace_bin" cache export --out "$tmp_bundle") ;;
  *--file*) cmd=("$sace_bin" cache export --file "$tmp_bundle") ;;
  *) cmd=("$sace_bin" cache export "$tmp_bundle") ;;
esac

if "${cmd[@]}" && [ -s "$tmp_bundle" ]; then
  mv -f "$tmp_bundle" "$bundle"
  echo "Exported SACE test-cache bundle to $bundle."
  emit_output exported true
else
  rm -f "$tmp_bundle"
  echo "::warning::sace cache export did not produce a non-empty bundle at $bundle (continuing fail-open)."
  emit_output exported false
fi
