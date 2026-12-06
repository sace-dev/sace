#!/usr/bin/env bash
# AWS Run Protocol (§4) for the fair SACE vs. Git worktrees benchmark.
#
# Usage: scripts/bench_12_pillars/run_aws_bench.sh <phase2-small|phase2-big|phase3> [extra bench args...]
#
#   phase2-small  c7id.2xlarge  (8 vCPU / 16 GB):  P8, P3B 5/10/20, sace-hammer 20/50,
#                                                  P1 x3 (both instruction modes), P3A 5/10 x3
#   phase2-big    c7id.16xlarge (64 vCPU / 128 GB): P8, P3B 5..50, sace-hammer 20/50,
#                                                  P1 x3 (both instruction modes), P3A 10/20 x3
#   phase3        remaining pillars P2,P4,P5,P6,P7,P9,P10,P11,P12 x3
#
# Steps: check the NVMe scratch mount, build release binaries (sace, sgp, sace-server, sace-hammer,
# adapters/rs), prepare the pinned offline repo caches, run the preset, then export the
# publishable report to docs/evals/ beside the raw results.json.
#
# Environment:
#   BENCH_SCRATCH    scratch directory on local NVMe (default /mnt/nvme, which must be a mount)
#   BENCH_OUT_DIR    run output directory (default $BENCH_SCRATCH/bench-12-pillars/<preset>-<UTC stamp>)
#   BENCH_CACHE_DIR  pinned repo cache (default $BENCH_SCRATCH/bench-12-pillars/repos)
#   BENCH_EVAL_DOC   publishable report path (default docs/evals/<date>-12-pillar-<preset>.md)
#   BENCH_SKIP_BUILD=1  reuse existing release binaries
#   BENCH_RUNNER=mock   smoke-test the protocol with synthetic data (skips build and repo prep)
set -euo pipefail

usage() {
    sed -n '2,10p' "$0" | sed 's/^# \{0,1\}//' >&2
}

die() {
    echo "run_aws_bench: $*" >&2
    exit 1
}



# axum's workspace examples build openssl-sys, and SACE validates axum commits with
# `cargo check` over that workspace, so missing OpenSSL headers would fail every axum
# SACE trial minutes into the run. Install them up front (root or passwordless sudo),
# otherwise stop with instructions.
ensure_openssl_dev() {
    command -v pkg-config >/dev/null 2>&1 && pkg-config --exists openssl && return 0
    local sudo=()
    if [[ "$(id -u)" -ne 0 ]]; then
        if command -v sudo >/dev/null 2>&1 && sudo -n true 2>/dev/null; then
            sudo=(sudo -n)
        else
            die "OpenSSL dev headers are missing (pkg-config --exists openssl failed) and this user cannot sudo; install them first, e.g. sudo apt-get install -y libssl-dev pkg-config (Debian/Ubuntu) or sudo dnf install -y openssl-devel pkgconf-pkg-config (Amazon Linux/Fedora)"
        fi
    fi
    echo "==> installing OpenSSL dev headers for axum (libssl-dev, pkg-config)" >&2
    if command -v apt-get >/dev/null 2>&1; then
        "${sudo[@]}" env DEBIAN_FRONTEND=noninteractive apt-get install -y libssl-dev pkg-config >&2 ||
            { "${sudo[@]}" apt-get update >&2 &&
              "${sudo[@]}" env DEBIAN_FRONTEND=noninteractive apt-get install -y libssl-dev pkg-config >&2; } ||
            die "failed to install libssl-dev pkg-config with apt-get"
    elif command -v dnf >/dev/null 2>&1; then
        "${sudo[@]}" dnf install -y openssl-devel pkgconf-pkg-config >&2 ||
            die "failed to install openssl-devel pkgconf-pkg-config with dnf"
    elif command -v yum >/dev/null 2>&1; then
        "${sudo[@]}" yum install -y openssl-devel pkgconfig >&2 ||
            die "failed to install openssl-devel pkgconfig with yum"
    else
        die "OpenSSL dev headers are missing and no supported package manager (apt-get, dnf, yum) was found; install libssl-dev and pkg-config manually"
    fi
    pkg-config --exists openssl ||
        die "OpenSSL dev headers are still missing after installation (pkg-config --exists openssl failed)"
}

PRESET="${1:-}"
case "$PRESET" in
    phase2-small | phase2-big | phase3) shift ;;
    -h | --help) usage; exit 0 ;;
    *) usage; exit 2 ;;
esac

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
RUNNER="${BENCH_RUNNER:-live}"
case "$RUNNER" in
    live | mock) ;;
    *) die "BENCH_RUNNER must be live or mock, not $RUNNER" ;;
esac

# 1. Scratch space: every trial copies repos and SACE data dirs here, so it must be local NVMe.
if [[ -n "${BENCH_SCRATCH:-}" ]]; then
    SCRATCH="$BENCH_SCRATCH"
else
    SCRATCH=/mnt/nvme
    if command -v mountpoint >/dev/null 2>&1 && ! mountpoint -q "$SCRATCH"; then
        die "$SCRATCH is not a mount point; mount the instance NVMe there or set BENCH_SCRATCH"
    fi
fi
mkdir -p "$SCRATCH" || die "cannot create scratch directory $SCRATCH"
[[ -d "$SCRATCH" && -w "$SCRATCH" ]] || die "scratch directory $SCRATCH is not writable"
if command -v findmnt >/dev/null 2>&1; then
    SOURCE="$(findmnt -no SOURCE --target "$SCRATCH" 2>/dev/null || true)"
    if [[ "$RUNNER" == live && "$SOURCE" != *nvme* && "$SOURCE" != /dev/md* ]]; then
        echo "run_aws_bench: warning: $SCRATCH is on ${SOURCE:-an unknown device}, not instance NVMe" >&2
    fi
fi

STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
OUT="${BENCH_OUT_DIR:-$SCRATCH/bench-12-pillars/$PRESET-$STAMP}"
CACHE="${BENCH_CACHE_DIR:-$SCRATCH/bench-12-pillars/repos}"
EVAL_DOC="${BENCH_EVAL_DOC:-$ROOT/docs/evals/$(date -u +%Y-%m-%d)-12-pillar-$PRESET.md}"
export TMPDIR="$SCRATCH/tmp"
mkdir -p "$OUT" "$CACHE" "$TMPDIR" "$(dirname "$EVAL_DOC")"

for tool in python3 git; do
    command -v "$tool" >/dev/null 2>&1 || die "$tool is required"
done

BENCH=(python3 "$ROOT/scripts/run_12_pillar_bench.py")
BINARIES=()
if [[ "$RUNNER" == live ]]; then
    for tool in cargo node npm; do
        command -v "$tool" >/dev/null 2>&1 || die "$tool is required for live runs"
    done
    for client in claude codex; do
        command -v "$client" >/dev/null 2>&1 || echo "run_aws_bench: warning: $client CLI not found on PATH" >&2
    done
    ensure_openssl_dev

    # 2. Release binaries.
    if [[ "${BENCH_SKIP_BUILD:-0}" != 1 ]]; then
        echo "==> building sace, sgp, sace-server, sace-hammer (release)" >&2
        (cd "$ROOT" && cargo build --release --locked -p sace-server --features hammer --bins)
        echo "==> building adapters/rs (release)" >&2
        (cd "$ROOT/adapters/rs" && cargo build --release --locked)
    fi
    SGP_BIN="$ROOT/target/release/sgp"
    SERVER_BIN="$ROOT/target/release/sace-server"
    HAMMER_BIN="$ROOT/target/release/sace-hammer"
    ADAPTER_BIN="$ROOT/adapters/rs/target/release/sace-adapter-rs"
    for binary in "$ROOT/target/release/sace" "$SGP_BIN" "$SERVER_BIN" "$HAMMER_BIN" "$ADAPTER_BIN"; do
        [[ -x "$binary" ]] || die "missing release binary $binary"
    done
    export PATH="$ROOT/target/release:$PATH"
    BINARIES=(--sace-server-bin "$SERVER_BIN" --rust-adapter-bin "$ADAPTER_BIN" --hammer-bin "$HAMMER_BIN")

    # 3. Pinned offline repo caches (network on, then verified offline).
    echo "==> preparing pinned repo caches in $CACHE" >&2
    "${BENCH[@]}" --prepare-repos --cache-dir "$CACHE"
fi

# 4. The preset. A nonzero status means some trial errored; still export what was measured.
echo "==> running preset $PRESET ($RUNNER) into $OUT" >&2
status=0
"${BENCH[@]}" --preset "$PRESET" --runner "$RUNNER" --cache-dir "$CACHE" --out-dir "$OUT" \
    --export-eval-doc "$OUT/eval.md" ${BINARIES[@]+"${BINARIES[@]}"} "$@" || status=$?

# 5. Publishable report plus raw data.
[[ -f "$OUT/results.json" ]] || die "the preset produced no results.json (exit $status)"
cp "$OUT/eval.md" "$EVAL_DOC"
cp "$OUT/results.json" "${EVAL_DOC%.md}.results.json"
echo "==> report:  $EVAL_DOC" >&2
echo "==> raw:     ${EVAL_DOC%.md}.results.json (full run in $OUT)" >&2
if [[ "$status" -ne 0 ]]; then
    echo "run_aws_bench: some trials failed (exit $status); see $OUT/report.md" >&2
fi
exit "$status"
