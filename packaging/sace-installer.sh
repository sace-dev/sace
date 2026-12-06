#!/bin/sh
# SACE installer for macOS and Linux.
# Usage:
#   curl -fsSL https://sace.sh/install | sh
#   curl -fsSL https://sace.sh/install | sh -s -- --bin-dir "$HOME/.local/bin"
#
# Options:
#   --bin-dir <dir>        Target binary directory (overrides SACE_BIN_DIR and SACE_HOME/bin)
#   --dry-run              Verify manifest, archive, and checksum without mutating target bin dir
#   --version <tag>        Specific release tag, e.g. "v0.1.0" (overrides SACE_VERSION)
#   --base-url <url>       Override download base URL (overrides SACE_RELEASE_BASE_URL)
#   --no-modify-path       Skip updating shell profile files
#   -h, --help             Show this help text
#
# Optional environment variables:
#   SACE_BIN_DIR           Target binary directory (default: "$SACE_HOME/bin")
#   SACE_HOME              Install root (default: "$HOME/.sace"; binaries go in "$SACE_HOME/bin")
#   SACE_VERSION           Specific release tag, e.g. "v0.1.0" (default: latest release)
#   SACE_RELEASE_BASE_URL  Override download base URL (for mirrors or local testing)
#   SACE_NO_MODIFY_PATH    Set to "1" to skip updating shell profile files
#   SACE_DRY_RUN           Set to "1" to enable dry-run mode

set -eu

REPO="sace-dev/sace"
CORE_BINARIES="sace sgp sace-server sace-hammer"
REQUIRED_BINARIES="sace sace-server"

TMP_DIR=""
ACTIVE_BIN_DIR=""
STAGING_ACTIVE=0

CLI_BIN_DIR=""
CLI_VERSION=""
CLI_BASE_URL=""
DRY_RUN="${SACE_DRY_RUN:-0}"
NO_MODIFY_PATH="${SACE_NO_MODIFY_PATH:-0}"
SHOW_HELP=0

say() {
    printf 'sace-installer: %s\n' "$*"
}

err() {
    printf 'sace-installer: error: %s\n' "$*" >&2
    exit 1
}

usage() {
    cat <<'USAGE'
SACE installer for macOS and Linux

Usage:
  sace-installer.sh [options]

Options:
  --bin-dir <dir>    Target binary directory (overrides SACE_BIN_DIR and SACE_HOME/bin)
  --dry-run          Verify checksum and archive, print plan, make no changes
  --version <tag>    Install a specific release tag (e.g. v0.1.0)
  --base-url <url>   Override release download base URL
  --no-modify-path   Do not modify shell profile files
  -h, --help         Show this help message
USAGE
}

cleanup() {
    if [ "${STAGING_ACTIVE:-0}" = "1" ] && [ -n "${ACTIVE_BIN_DIR:-}" ] && [ -d "$ACTIVE_BIN_DIR" ]; then
        for leftover in "${ACTIVE_BIN_DIR}"/*."$$".new "${ACTIVE_BIN_DIR}"/.*."$$".new; do
            if [ -f "$leftover" ] && [ ! -L "$leftover" ]; then
                rm -f "$leftover" 2>/dev/null || true
            fi
        done
    fi
    if [ -n "${TMP_DIR:-}" ] && [ -d "$TMP_DIR" ]; then
        rm -rf "$TMP_DIR"
    fi
}

need_cmd() {
    command -v "$1" >/dev/null 2>&1 || err "required command '$1' was not found in PATH"
}

parse_args() {
    while [ "$#" -gt 0 ]; do
        case "$1" in
            --bin-dir)
                [ "$#" -ge 2 ] || err "--bin-dir requires a directory argument"
                CLI_BIN_DIR="$2"
                shift 2
                ;;
            --bin-dir=*)
                CLI_BIN_DIR="${1#--bin-dir=}"
                shift
                ;;
            --dry-run)
                DRY_RUN=1
                shift
                ;;
            --version)
                [ "$#" -ge 2 ] || err "--version requires a tag argument"
                CLI_VERSION="$2"
                shift 2
                ;;
            --version=*)
                CLI_VERSION="${1#--version=}"
                shift
                ;;
            --base-url)
                [ "$#" -ge 2 ] || err "--base-url requires a URL argument"
                CLI_BASE_URL="$2"
                shift 2
                ;;
            --base-url=*)
                CLI_BASE_URL="${1#--base-url=}"
                shift
                ;;
            --no-modify-path)
                NO_MODIFY_PATH=1
                shift
                ;;
            -h|--help)
                SHOW_HELP=1
                return 0
                ;;
            *)
                err "unknown argument: $1 (run with --help for usage)"
                ;;
        esac
    done
}

is_loopback_http_url() {
    ilhu_url="$1"
    case "$ilhu_url" in
        'http://127.0.0.1:'*) ilhu_rest="${ilhu_url#'http://127.0.0.1:'}" ;;
        'http://localhost:'*) ilhu_rest="${ilhu_url#'http://localhost:'}" ;;
        'http://[::1]:'*)     ilhu_rest="${ilhu_url#'http://[::1]:'}" ;;
        *) return 1 ;;
    esac
    case "$ilhu_rest" in
        */*) ilhu_port="${ilhu_rest%%/*}" ;;
        *)   ilhu_port="$ilhu_rest" ;;
    esac
    [ -n "$ilhu_port" ] || return 1
    case "$ilhu_port" in
        *[!0-9]*) return 1 ;;
    esac
    printf '%s\n' "$ilhu_url" | grep -Eq '^http://(127\.0\.0\.1|localhost|\[::1\]):[0-9]+(/|$)'
}

download() {
    dl_url="$1"
    dl_dest="$2"
    case "$dl_url" in
        file://*)
            dl_path="${dl_url#file://}"
            [ -f "$dl_path" ] || err "local release asset not found: ${dl_path}"
            cp "$dl_path" "$dl_dest"
            return 0
            ;;
    esac

    if command -v curl >/dev/null 2>&1; then
        if is_loopback_http_url "$dl_url"; then
            curl --proto '=http' -fsSL "$dl_url" -o "$dl_dest"
        else
            case "$dl_url" in
                https://*)
                    curl --proto '=https' --tlsv1.2 -fsSL "$dl_url" -o "$dl_dest"
                    ;;
                *)
                    err "refusing insecure download URL (expected https://, localhost http://, or file://): ${dl_url}"
                    ;;
            esac
        fi
    elif command -v wget >/dev/null 2>&1; then
        if is_loopback_http_url "$dl_url"; then
            wget -qO "$dl_dest" "$dl_url"
        else
            case "$dl_url" in
                https://*)
                    wget --https-only --secure-protocol=TLSv1_2 -qO "$dl_dest" "$dl_url"
                    ;;
                *)
                    err "refusing insecure download URL (expected https://, localhost http://, or file://): ${dl_url}"
                    ;;
            esac
        fi
    else
        err "either 'curl' or 'wget' is required to download SACE"
    fi
}

sha256_file() {
    sf_file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$sf_file" | awk '{print tolower($1)}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$sf_file" | awk '{print tolower($1)}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$sf_file" | awk '{print tolower($NF)}'
    else
        err "no SHA-256 tool found (expected sha256sum, shasum, or openssl)"
    fi
}

detect_target() {
    os="$(uname -s)"
    arch="$(uname -m)"

    case "$os" in
        Darwin)
            # If running under Rosetta 2 on Apple Silicon, prefer the native arm64 build.
            if [ "$arch" = "x86_64" ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = "1" ]; then
                arch="arm64"
            fi
            case "$arch" in
                arm64|aarch64) printf '%s\n' "aarch64-apple-darwin" ;;
                x86_64|amd64)  printf '%s\n' "x86_64-apple-darwin" ;;
                *) err "unsupported macOS architecture: $arch" ;;
            esac
            ;;
        Linux)
            case "$arch" in
                x86_64|amd64)  printf '%s\n' "x86_64-unknown-linux-gnu" ;;
                arm64|aarch64) printf '%s\n' "aarch64-unknown-linux-gnu" ;;
                *) err "unsupported Linux architecture: $arch" ;;
            esac
            ;;
        *)
            err "unsupported operating system: $os (on Windows, run: irm https://sace.sh/install.ps1 | iex)"
            ;;
    esac
}

validate_bin_dir() {
    vbd_raw="$1"
    [ -n "$vbd_raw" ] || err "--bin-dir must not be empty"
    vbd_trimmed="$vbd_raw"
    while [ "${vbd_trimmed%/}" != "$vbd_trimmed" ] && [ "$vbd_trimmed" != "/" ]; do
        vbd_trimmed="${vbd_trimmed%/}"
    done
    if [ "$vbd_trimmed" = "/" ]; then
        err "refusing to use filesystem root '/' as --bin-dir"
    fi
    printf '%s\n' "$vbd_trimmed"
}

resolve_bin_dir() {
    rbd_home="${SACE_HOME:-$HOME/.sace}"
    if [ -n "$CLI_BIN_DIR" ]; then
        validate_bin_dir "$CLI_BIN_DIR"
    elif [ -n "${SACE_BIN_DIR:-}" ]; then
        validate_bin_dir "$SACE_BIN_DIR"
    else
        validate_bin_dir "${rbd_home}/bin"
    fi
}

resolve_base_url() {
    if [ -n "$CLI_BASE_URL" ]; then
        printf '%s\n' "${CLI_BASE_URL%/}"
    elif [ -n "${SACE_RELEASE_BASE_URL:-}" ]; then
        printf '%s\n' "${SACE_RELEASE_BASE_URL%/}"
    elif [ -n "$CLI_VERSION" ]; then
        case "$CLI_VERSION" in
            v*) printf 'https://github.com/%s/releases/download/%s\n' "$REPO" "$CLI_VERSION" ;;
            *)  printf 'https://github.com/%s/releases/download/v%s\n' "$REPO" "$CLI_VERSION" ;;
        esac
    elif [ -n "${SACE_VERSION:-}" ]; then
        case "$SACE_VERSION" in
            v*) printf 'https://github.com/%s/releases/download/%s\n' "$REPO" "$SACE_VERSION" ;;
            *)  printf 'https://github.com/%s/releases/download/v%s\n' "$REPO" "$SACE_VERSION" ;;
        esac
    else
        printf 'https://github.com/%s/releases/latest/download\n' "$REPO"
    fi
}

validate_safe_filename() {
    vsf_name="$1"
    [ -n "$vsf_name" ] || return 1
    case "$vsf_name" in
        .*|-*|*..*|*/*|*[!A-Za-z0-9._-]*)
            return 1
            ;;
    esac
    return 0
}

parse_checksum_entry() {
    pce_sums="$1"
    pce_target="$2"
    pce_base_url="$3"

    pce_entry="$(awk -v suffix="-${pce_target}.tar.gz" '
        {
            sub(/\r$/, "")
        }
        NF >= 2 {
            file = $2
            sub(/^\*/, "", file)
            sub(/^.*\//, "", file)
            if (index(file, "sace-") == 1 && length(file) > length(suffix) &&
                substr(file, length(file) - length(suffix) + 1) == suffix) {
                print tolower($1) " " file
                exit 0
            }
        }
    ' "$pce_sums")"

    if [ -z "$pce_entry" ]; then
        err "no release archive for target '${pce_target}' found in ${pce_base_url}/SHA256SUMS.txt"
    fi

    pce_sha="$(printf '%s' "$pce_entry" | awk '{print $1}')"
    pce_name="$(printf '%s' "$pce_entry" | awk '{print $2}')"

    validate_safe_filename "$pce_name" || err "unsafe archive name in SHA256SUMS.txt: ${pce_name}"

    case "$pce_sha" in
        [0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f])
            ;;
        *)
            err "malformed SHA-256 entry in SHA256SUMS.txt for ${pce_name}"
            ;;
    esac

    printf '%s %s\n' "$pce_sha" "$pce_name"
}

validate_archive_entries() {
    vae_archive="$1"
    vae_list="$(tar -tzf "$vae_archive")" || err "failed to list archive entries in ${vae_archive}"
    [ -n "$vae_list" ] || err "release archive is empty"
    printf '%s\n' "$vae_list" | while IFS= read -r vae_entry; do
        case "$vae_entry" in
            /*|..|../*|*/..|*/../*)
                err "refusing unsafe path in archive: ${vae_entry}"
                ;;
        esac
    done
}

find_archive_binary() {
    fab_root="$1"
    fab_name="$2"
    if [ -f "${fab_root}/${fab_name}" ] && [ ! -L "${fab_root}/${fab_name}" ]; then
        printf '%s\n' "${fab_root}/${fab_name}"
        return 0
    fi
    for fab_candidate in "${fab_root}"/*/"${fab_name}"; do
        fab_parent="${fab_candidate%/*}"
        if [ -L "$fab_parent" ]; then
            continue
        fi
        if [ -f "$fab_candidate" ] && [ ! -L "$fab_candidate" ]; then
            printf '%s\n' "$fab_candidate"
            return 0
        fi
    done
    return 1
}

discover_archive_binaries() {
    dab_root="$1"
    for dab_core in $CORE_BINARIES; do
        if find_archive_binary "$dab_root" "$dab_core" >/dev/null 2>&1; then
            printf '%s\n' "$dab_core"
        fi
    done

    for dab_cand in "${dab_root}"/sace-adapter-* "${dab_root}"/*/sace-adapter-*; do
        dab_parent="${dab_cand%/*}"
        if [ -L "$dab_parent" ]; then
            continue
        fi
        if [ ! -f "$dab_cand" ] || [ -L "$dab_cand" ]; then
            continue
        fi
        dab_name="${dab_cand##*/}"
        validate_safe_filename "$dab_name" || continue
        case "$dab_name" in
            *.new|*.old|*.bak|*.tmp|*.txt|*.md|*.json|*.sha256|*.sig)
                continue
                ;;
        esac
        printf '%s\n' "$dab_name"
    done | LC_ALL=C sort -u
}

collect_sweep_targets() {
    cst_dir="$1"
    [ -d "$cst_dir" ] || return 0
    # Non-recursive scan inside target --bin-dir only.
    for cst_path in \
        "${cst_dir}/sace-mcp" \
        "${cst_dir}"/sace*.new \
        "${cst_dir}"/sace*.old \
        "${cst_dir}"/sace*.bak \
        "${cst_dir}"/sgp*.new \
        "${cst_dir}"/sgp*.old \
        "${cst_dir}"/sgp*.bak \
        "${cst_dir}"/.sace*.tmp.* \
        "${cst_dir}"/.sgp*.tmp.*; do
        if [ ! -e "$cst_path" ] && [ ! -L "$cst_path" ]; then
            continue
        fi
        if [ -d "$cst_path" ] && [ ! -L "$cst_path" ]; then
            continue
        fi
        cst_name="${cst_path##*/}"
        # Never touch user data/database files or the install manifest.
        case "$cst_name" in
            *.sace.db*|*.db|*.db.*|*.sqlite|*.sqlite.*|.sace-install.json)
                continue
                ;;
        esac
        printf '%s\n' "$cst_name"
    done | LC_ALL=C sort -u
}

json_escape() {
    printf '%s\n' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g'
}

json_array_from_file() {
    ja_file="$1"
    ja_first=1
    printf '['
    if [ -f "$ja_file" ]; then
        while IFS= read -r ja_item; do
            [ -n "$ja_item" ] || continue
            if [ "$ja_first" -eq 0 ]; then
                printf ', '
            fi
            printf '"%s"' "$(json_escape "$ja_item")"
            ja_first=0
        done < "$ja_file"
    fi
    printf ']'
}

write_install_manifest() {
    wim_dest="$1"
    wim_version="$2"
    wim_target="$3"
    wim_archive="$4"
    wim_sha="$5"
    wim_bin_dir="$6"
    wim_bins_file="$7"
    wim_cleaned_file="$8"

    wim_now="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    wim_staged="${wim_dest}.$$.new"
    wim_bins_json="$(json_array_from_file "$wim_bins_file")"
    wim_cleaned_json="$(json_array_from_file "$wim_cleaned_file")"

    {
        printf '{\n'
        printf '  "schema_version": 1,\n'
        printf '  "version": "%s",\n' "$(json_escape "$wim_version")"
        printf '  "target": "%s",\n' "$(json_escape "$wim_target")"
        printf '  "archive": "%s",\n' "$(json_escape "$wim_archive")"
        printf '  "sha256": "%s",\n' "$(json_escape "$wim_sha")"
        printf '  "bin_dir": "%s",\n' "$(json_escape "$wim_bin_dir")"
        printf '  "installed_at": "%s",\n' "$(json_escape "$wim_now")"
        printf '  "binaries": %s,\n' "$wim_bins_json"
        printf '  "cleaned": %s\n' "$wim_cleaned_json"
        printf '}\n'
    } > "$wim_staged"
    chmod 0644 "$wim_staged"
    mv -f "$wim_staged" "$wim_dest"
}

print_dry_run_plan() {
    pdr_bin_dir="$1"
    pdr_version="$2"
    pdr_archive="$3"
    pdr_bins_list="$4"
    pdr_sweep_list="$5"

    if [ -d "$pdr_bin_dir" ]; then
        pdr_bin_dir="$(cd "$pdr_bin_dir" && pwd)"
    fi
    collect_sweep_targets "$pdr_bin_dir" > "$pdr_sweep_list"
    say "[dry-run] target bin dir: ${pdr_bin_dir}"
    say "[dry-run] version: ${pdr_version} (${pdr_archive})"
    while IFS= read -r pdr_bin; do
        [ -n "$pdr_bin" ] || continue
        say "[dry-run] would install: ${pdr_bin_dir}/${pdr_bin}"
    done < "$pdr_bins_list"
    while IFS= read -r pdr_stale; do
        [ -n "$pdr_stale" ] || continue
        say "[dry-run] would remove retired/leftover file: ${pdr_bin_dir}/${pdr_stale}"
    done < "$pdr_sweep_list"
    say "[dry-run] would write manifest: ${pdr_bin_dir}/.sace-install.json"
    say "[dry-run] no files were modified"
}

install_binaries_atomic() {
    iba_bin_dir="$1"
    iba_extract_dir="$2"
    iba_bins_list="$3"
    iba_sweep_list="$4"
    iba_version="$5"
    iba_target="$6"
    iba_archive="$7"
    iba_sha="$8"

    mkdir -p "$iba_bin_dir"
    iba_bin_dir="$(cd "$iba_bin_dir" && pwd)"

    ACTIVE_BIN_DIR="$iba_bin_dir"
    STAGING_ACTIVE=1

    # Phase 1: Stage every binary to a sibling .new file before swapping.
    while IFS= read -r iba_bin; do
        [ -n "$iba_bin" ] || continue
        iba_src="$(find_archive_binary "$iba_extract_dir" "$iba_bin")" \
            || err "binary '${iba_bin}' missing during staging"
        iba_staged="${iba_bin_dir}/${iba_bin}.$$.new"
        cp "$iba_src" "$iba_staged"
        chmod 0755 "$iba_staged"
    done < "$iba_bins_list"

    # Phase 2: Atomically rename staged binaries into place.
    iba_installed=0
    while IFS= read -r iba_bin; do
        [ -n "$iba_bin" ] || continue
        iba_staged="${iba_bin_dir}/${iba_bin}.$$.new"
        mv -f "$iba_staged" "${iba_bin_dir}/${iba_bin}"
        iba_installed=$((iba_installed + 1))
    done < "$iba_bins_list"

    # Phase 3: Sweep retired/leftover SACE files strictly inside bin_dir.
    collect_sweep_targets "$iba_bin_dir" > "$iba_sweep_list"
    iba_swept=0
    while IFS= read -r iba_stale; do
        [ -n "$iba_stale" ] || continue
        rm -f "${iba_bin_dir}/${iba_stale}"
        say "removed retired/leftover file: ${iba_stale}"
        iba_swept=$((iba_swept + 1))
    done < "$iba_sweep_list"

    # Phase 4: Atomically stamp install metadata manifest.
    write_install_manifest \
        "${iba_bin_dir}/.sace-install.json" \
        "$iba_version" \
        "$iba_target" \
        "$iba_archive" \
        "$iba_sha" \
        "$iba_bin_dir" \
        "$iba_bins_list" \
        "$iba_sweep_list"

    STAGING_ACTIVE=0
    INSTALLED_BIN_DIR="$iba_bin_dir"
    INSTALLED_COUNT="$iba_installed"
    SWEPT_COUNT="$iba_swept"
}

add_to_path_posix() {
    profile="$1"
    atp_bin_dir="$2"
    line="export PATH=\"${atp_bin_dir}:\$PATH\""
    if [ -f "$profile" ] && grep -F "$atp_bin_dir" "$profile" >/dev/null 2>&1; then
        return 0
    fi
    mkdir -p "$(dirname "$profile")"
    {
        printf '\n# Added by SACE installer\n'
        printf '%s\n' "$line"
    } >> "$profile"
    say "added ${atp_bin_dir} to ${profile}"
}

add_to_path_fish() {
    fish_cfg="$1"
    atf_bin_dir="$2"
    if [ -f "$fish_cfg" ] && grep -F "$atf_bin_dir" "$fish_cfg" >/dev/null 2>&1; then
        return 0
    fi
    mkdir -p "$(dirname "$fish_cfg")"
    {
        printf '\n# Added by SACE installer\n'
        printf 'fish_add_path "%s"\n' "$atf_bin_dir"
    } >> "$fish_cfg"
    say "added ${atf_bin_dir} to ${fish_cfg}"
}

configure_path() {
    cp_bin_dir="$1"
    cp_no_modify="$2"
    if [ "$cp_no_modify" = "1" ]; then
        return 0
    fi
    case ":${PATH:-}:" in
        *":${cp_bin_dir}:"*) return 0 ;;
    esac

    shell_name="$(basename "${SHELL:-sh}")"
    case "$shell_name" in
        zsh)
            add_to_path_posix "${ZDOTDIR:-$HOME}/.zshrc" "$cp_bin_dir"
            ;;
        bash)
            if [ "$(uname -s)" = "Darwin" ] && [ -f "$HOME/.bash_profile" ]; then
                add_to_path_posix "$HOME/.bash_profile" "$cp_bin_dir"
            else
                add_to_path_posix "$HOME/.bashrc" "$cp_bin_dir"
            fi
            ;;
        fish)
            add_to_path_fish "${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish" "$cp_bin_dir"
            ;;
        *)
            add_to_path_posix "$HOME/.profile" "$cp_bin_dir"
            ;;
    esac
}

main() {
    parse_args "$@"
    if [ "$SHOW_HELP" = "1" ]; then
        usage
        return 0
    fi

    need_cmd tar
    need_cmd mktemp
    need_cmd awk
    need_cmd grep
    need_cmd sed
    need_cmd sort
    need_cmd date

    target="$(detect_target)"
    bin_dir="$(resolve_bin_dir)"
    base_url="$(resolve_base_url)"

    TMP_DIR="$(mktemp -d 2>/dev/null || mktemp -d -t 'sace-installer')"
    trap cleanup EXIT INT TERM

    sums_file="${TMP_DIR}/SHA256SUMS.txt"
    say "fetching release manifest for ${target}..."
    download "${base_url}/SHA256SUMS.txt" "$sums_file"

    parsed="$(parse_checksum_entry "$sums_file" "$target" "$base_url")"
    expected_sha="$(printf '%s' "$parsed" | awk '{print $1}')"
    archive_name="$(printf '%s' "$parsed" | awk '{print $2}')"

    archive_path="${TMP_DIR}/${archive_name}"
    say "downloading ${archive_name}..."
    download "${base_url}/${archive_name}" "$archive_path"

    actual_sha="$(sha256_file "$archive_path")"
    if [ "$actual_sha" != "$expected_sha" ]; then
        err "SHA-256 verification failed for ${archive_name}: expected ${expected_sha}, got ${actual_sha}"
    fi
    say "SHA-256 verified (${expected_sha})"

    validate_archive_entries "$archive_path"

    extract_dir="${TMP_DIR}/extract"
    mkdir -p "$extract_dir"
    tar -xzf "$archive_path" -C "$extract_dir"

    for req_bin in $REQUIRED_BINARIES; do
        find_archive_binary "$extract_dir" "$req_bin" >/dev/null 2>&1 \
            || err "required binary '${req_bin}' missing from ${archive_name}"
    done

    bins_list="${TMP_DIR}/bins.list"
    sweep_list="${TMP_DIR}/sweep.list"
    discover_archive_binaries "$extract_dir" > "$bins_list"

    resolved_version="${archive_name#sace-}"
    resolved_version="${resolved_version%-${target}.tar.gz}"

    if [ "$DRY_RUN" = "1" ]; then
        print_dry_run_plan "$bin_dir" "$resolved_version" "$archive_name" "$bins_list" "$sweep_list"
        return 0
    fi

    INSTALLED_BIN_DIR="$bin_dir"
    INSTALLED_COUNT=0
    SWEPT_COUNT=0
    install_binaries_atomic \
        "$bin_dir" "$extract_dir" "$bins_list" "$sweep_list" \
        "$resolved_version" "$target" "$archive_name" "$expected_sha"

    configure_path "$INSTALLED_BIN_DIR" "$NO_MODIFY_PATH"

    say "installed ${INSTALLED_COUNT} binaries into ${INSTALLED_BIN_DIR} (swept ${SWEPT_COUNT} retired/leftover files)"
    printf '\n'
    printf 'Next steps:\n'
    case ":${PATH:-}:" in
        *":${INSTALLED_BIN_DIR}:"*) ;;
        *) printf '  export PATH="%s:$PATH"   # or restart your shell\n' "$INSTALLED_BIN_DIR" ;;
    esac
    printf '  sace up\n'
    printf '  sace doctor\n'
}

main "$@"
