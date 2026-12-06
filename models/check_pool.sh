# Sourced by models/check.sh: worker pool, monotonic non-ephemeral Apalache port allocator,
# bind-conflict retry, and sound content-hashed pass cache (#297, #360).

default_jobs() {
  local cpus mem_mb jobs
  cpus=$(getconf _NPROCESSORS_ONLN 2>/dev/null || nproc 2>/dev/null || echo 2)
  jobs=$((cpus / 2))
  [ "$jobs" -gt 8 ] && jobs=8
  mem_mb=$(awk '/^MemAvailable:/ { print int($2 / 1024) }' /proc/meminfo 2>/dev/null)
  if [ -z "$mem_mb" ]; then
    mem_mb=$(( $(sysctl -n hw.memsize 2>/dev/null || echo 0) / 1048576 ))
  fi
  if [ "$mem_mb" -gt 0 ] && [ $((mem_mb / 1024)) -lt "$jobs" ]; then jobs=$((mem_mb / 1024)); fi
  [ "$jobs" -lt 1 ] && jobs=1
  echo "$jobs"
}

# Size the worker pool, per-run scratch dir, TLC config, Apalache ports and result cache.
setup_pool() {
  QUINT_JOBS="${QUINT_JOBS:-$(default_jobs)}"
  case "$QUINT_JOBS" in '' | *[!0-9]* | 0) echo "QUINT_JOBS must be a positive integer"; exit 2 ;; esac
  run_dir=$(mktemp -d "${TMPDIR:-/tmp}/quint-check.XXXXXX")
  trap 'rm -rf "$run_dir"' EXIT
  tlc_config=""
  if [ "$QUINT_JOBS" -gt 1 ]; then
    cpus=$(getconf _NPROCESSORS_ONLN 2>/dev/null || nproc 2>/dev/null || echo 2)
    tlc_workers=$((cpus / QUINT_JOBS))
    [ "$tlc_workers" -lt 1 ] && tlc_workers=1
    tlc_config="$run_dir/tlc-config.json"
    printf '{"maxHeap": "-Xmx%s", "workers": "%s"}\n' "${QUINT_TLC_HEAP:-1g}" "$tlc_workers" >"$tlc_config"
  fi
  # Keep default Apalache ports strictly below Linux (32768..60999) and macOS/Windows
  # (49152..65535) ephemeral port ranges, and allocate a unique monotonic port per `quint verify`
  # attempt so consecutive jobs never collide with a previous job's shutting-down Apalache JVM.
  port_range_min=18000
  port_range_max=31999
  if [ -n "${QUINT_PORT_BASE:-}" ]; then
    case "$QUINT_PORT_BASE" in
      '' | *[!0-9]*) echo "QUINT_PORT_BASE must be an integer port (1024..64000)"; exit 2 ;;
    esac
    port_base=$((10#$QUINT_PORT_BASE))
    if [ "$port_base" -lt 1024 ] || [ "$port_base" -gt 64000 ]; then
      echo "QUINT_PORT_BASE must be between 1024 and 64000"; exit 2
    fi
    port_range_min="$port_base"
    port_range_max=65000
  else
    port_base=$((port_range_min + ($$ % 1200) * 10))
  fi
  printf '%s\n' "$port_base" >"$run_dir/next_port"
  if [ -x node_modules/.bin/quint ]; then
    QUINT_BIN=(node_modules/.bin/quint)
  elif command -v quint >/dev/null 2>&1; then
    QUINT_BIN=(quint)
  else
    QUINT_BIN=(npx quint)
  fi
  if command -v sha256sum >/dev/null 2>&1; then hash_cmd=(sha256sum); else hash_cmd=(shasum -a 256); fi
  cache_dir=logs/.cache
  tool_fp=""
  if [ "$use_cache" -eq 1 ]; then
    mkdir -p "$cache_dir"
    local quint_entries script_fp
    quint_entries=$(ls "$HOME/.quint" 2>/dev/null | LC_ALL=C sort | tr '\n' ' ')
    script_fp=$(
      { printf '%s\n' check.sh check_*.sh | LC_ALL=C sort -u; } | while read -r s; do
        [ -f "$s" ] || continue
        printf '== %s\n' "$s"
        cat "$s"
      done | "${hash_cmd[@]}" | cut -c1-64
    )
    tool_fp="quint $("${QUINT_BIN[@]}" --version 2>&1 | tail -1); $(java -version 2>&1 | head -1); ${quint_entries}; scripts=${script_fp}"
  fi
  job_seq=0
}
# The model file and every .qnt it imports (transitively), one path per line.
model_sources() {
  local queue="$1" seen=" " cur dep
  while [ -n "$queue" ]; do
    cur=${queue%% *}
    queue=${queue#"$cur"}
    queue=${queue# }
    case "$seen" in *" $cur "*) continue ;; esac
    seen="$seen$cur "
    [ -f "$cur" ] || continue
    echo "$cur"
    for dep in $(grep -oE 'from "\./[A-Za-z0-9_/]+(\.qnt)?"' "$cur" | sed -E 's/^from "\.\/(.*)"$/\1/'); do
      case "$dep" in *.qnt) ;; *) dep="$dep.qnt" ;; esac
      queue="$queue $dep"
    done
  done
}

# check_key <kind> <file> <expected> <quint args...>: cache key of one check.
check_key() {
  local kind="$1" file="$2" src
  shift 2
  { printf '%s\n%s\n' "$tool_fp" "$kind"
    printf '%s\n' "$@"
    model_sources "$file" | while read -r src; do printf '== %s\n' "$src"; cat "$src"; done
  } | "${hash_cmd[@]}" | cut -c1-64
}

# Claim a free worker slot (1..QUINT_JOBS) and print it; polls because `wait -n` needs
# bash >= 4.3. A slot is held while $run_dir/slot.<k> exists.
claim_slot() {
  local k
  while :; do
    for k in $(seq 1 "$QUINT_JOBS"); do
      if mkdir "$run_dir/slot.$k" 2>/dev/null; then
        echo "$k"
        return 0
      fi
    done
    sleep 0.2
  done
}

# Whether any local TCP socket (IPv4 or IPv6, LISTEN or TIME_WAIT) already holds <port>.
port_in_use() {
  local port="$1" out
  if command -v ss >/dev/null 2>&1; then
    if out=$(ss -atnH "sport = :$port" 2>/dev/null); then
      [ -n "$out" ]
      return
    fi
  fi
  (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null && return 0
  (exec 3<>"/dev/tcp/::1/$port") 2>/dev/null && return 0
  return 1
}
# Allocate a unique, never-reused free TCP port for one `quint verify` invocation.
# Serialized via an atomic mkdir lock in $run_dir so parallel slots never race.
alloc_port() {
  (
    port="" next="" tries=0 span=$((port_range_max - port_range_min + 1))
    while ! mkdir "$run_dir/port.lock" 2>/dev/null; do
      [ -d "$run_dir" ] || exit 1
      sleep 0.05
    done
    trap 'rmdir "$run_dir/port.lock" 2>/dev/null || true' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    port=$(cat "$run_dir/next_port" 2>/dev/null || echo "$port_base")
    [ -n "$port" ] || port="$port_base"
    while [ "$tries" -lt "$span" ] && port_in_use "$port"; do
      port=$((port + 1))
      [ "$port" -gt "$port_range_max" ] && port="$port_range_min"
      tries=$((tries + 1))
    done
    next=$((port + 1))
    [ "$next" -gt "$port_range_max" ] && next="$port_range_min"
    printf '%s\n' "$next" >"$run_dir/next_port"
    echo "$port"
  )
}
# Whether a failed `quint verify` log indicates a transient Apalache bind/startup conflict.
is_apalache_bind_conflict() {
  grep -qE 'Address already in use|BindException|EADDRINUSE|Timed out waiting for Apalache server|Failed to launch Apalache server' "$1" 2>/dev/null
}

# run_job <slot> <id> <kind> <label> <expected> <detail> <log> <key> <quint args...>: one quint
# run; writes the formatted result line to $run_dir/<id>.out, marks <id>.done, frees the slot.
run_job() {
  local slot="$1" id="$2" kind="$3" label="$4" expected="$5" detail="$6" log="$7" key="$8"
  shift 8
  local t0 t1 got states mark line port attempt=0 max_attempts=1
  local -a extra=()
  if [ "$1" = verify ]; then max_attempts=3; fi
  t0=$(date +%s)
  while :; do
    attempt=$((attempt + 1))
    extra=()
    if [ "$1" = verify ]; then
      port=$(alloc_port)
      extra+=(--server-endpoint "localhost:$port")
      if [ -n "$tlc_config" ] && [[ " $* " == *" --backend tlc "* ]]; then
        extra+=(--tlc-config "$tlc_config")
      fi
    fi
    "${QUINT_BIN[@]}" "$@" ${extra[@]+"${extra[@]}"} >"$log" 2>&1
    if [ "$kind" = obs ]; then
      got="unreachable"
      grep -q '^\[violation\]' "$log" && got="reached"
    else
      got="error"
      grep -q '^\[ok\]' "$log" && got="ok"
      grep -qE '^\[violation\]|Error: The invariant of .* is equal to FALSE' "$log" && got="violation"
    fi
    if [ "$got" = error ] && [ "$attempt" -lt "$max_attempts" ] && is_apalache_bind_conflict "$log"; then
      sleep 0.2
      continue
    fi
    break
  done
  t1=$(date +%s)
  mark="PASS"
  if [ "$got" != "$expected" ]; then mark="FAIL"; fi
  case "$kind" in
    tlc)
      states=$(grep -o '[0-9]* distinct states found' "$log" | tail -1 | grep -o '^[0-9]*')
      line=$(printf '%-4s  %-52s %-9s %9s states  %3ds' "$mark" "$label" "$got" "${states:-?}" "$((t1 - t0))") ;;
    sim)
      line=$(printf '%-4s  %-52s %-9s %9s traces  %3ds' "$mark" "$label" "$got" "$detail" "$((t1 - t0))") ;;
    *)
      line=$(printf '%-4s  %-52s %-9s %16s  %3ds' "$mark" "$label" "$got" "" "$((t1 - t0))") ;;
  esac
  printf '%s\n' "$line" >"$run_dir/$id.out"
  if [ "$mark" = PASS ] && [ -n "$key" ]; then
    printf '%s\n' "$line" >"$cache_dir/$key.tmp.$$.$id" && mv "$cache_dir/$key.tmp.$$.$id" "$cache_dir/$key"
  fi
  : >"$run_dir/$id.done"
  rmdir "$run_dir/slot.$slot"
}

# queue_check <kind> <file> <label> <expected> <detail> <log> <quint args...>: replay a cached
# pass, or run the check on the worker pool. Prints an ordering placeholder that `render` swaps
# for the result line.
queue_check() {
  local kind="$1" file="$2" label="$3" expected="$4" detail="$5" log="$6"
  shift 6
  local id slot key=""
  job_seq=$((job_seq + 1))
  id=$(printf '%06d' "$job_seq")
  printf '@@quint-job %s@@\n' "$id"
  if [ "$use_cache" -eq 1 ]; then
    key=$(check_key "$kind" "$file" "$expected" "$@")
    if [ -s "$cache_dir/$key" ] && grep -q '^PASS' "$cache_dir/$key"; then
      printf '%s (cached)\n' "$(cat "$cache_dir/$key")" >"$run_dir/$id.out"
      : >"$run_dir/$id.done"
      return 0
    fi
  fi
  # Two checks with the same log name would clobber each other's log when run in parallel.
  if grep -qxF "$log" "$run_dir/logs" 2>/dev/null; then log="${log%.log}-$id.log"; fi
  echo "$log" >>"$run_dir/logs"
  if [ "$1" = verify ] && [[ " $* " != *" --backend tlc "* ]]; then
    wait # An Apalache-backend check runs alone.
    slot=$(claim_slot)
    run_job "$slot" "$id" "$kind" "$label" "$expected" "$detail" "$log" "$key" "$@" </dev/null >/dev/null 2>&1
    return 0
  fi
  slot=$(claim_slot)
  run_job "$slot" "$id" "$kind" "$label" "$expected" "$detail" "$log" "$key" "$@" </dev/null >/dev/null 2>&1 &
}
# Copy the producer's output, replacing each job placeholder with its result once it is done.
render() {
  local line id
  while IFS= read -r line || [ -n "$line" ]; do
    if [[ "$line" == '@@quint-job '*'@@' ]]; then
      id=${line#@@quint-job }
      id=${id%@@}
      while [ ! -f "$run_dir/$id.done" ]; do sleep 0.2; done
      cat "$run_dir/$id.out"
    else
      printf '%s\n' "$line"
    fi
  done
}
