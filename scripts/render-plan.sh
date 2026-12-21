#!/usr/bin/env bash
# Render one MRP run as a Gantt page in a single HTML file.
#
# scripts/render-plan.sh [--run ID] [--out FILE]
#   Renders the latest published run, or run ID, of the database in DATABASE_URL.
# scripts/render-plan.sh --workload N [--out FILE]
#   Creates the scratch database mrp_render_N on the same server, loads the benchmark
#   workload with N product families, runs MRP and renders that run.
#
# DATABASE_URL defaults to the URL in .env.example. The page needs no server.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
dir="$root/scripts/render-plan"
url=${DATABASE_URL:-$(sed -n 's/^DATABASE_URL=//p' "$root/.env.example")}
run=""
out=""
families=""

while (($#)); do
  case "$1" in
    --run) run=$2; shift 2 ;;
    --out) out=$2; shift 2 ;;
    --workload) families=$2; shift 2 ;;
    -h|--help) sed -n '2,10p' "$0"; exit 0 ;;
    *) echo "Unknown argument: $1" >&2; exit 2 ;;
  esac
done

if [[ -n $families ]]; then
  [[ $families =~ ^[1-9][0-9]*$ ]] || { echo "--workload needs a positive number" >&2; exit 2; }
  name="mrp_render_$families"
  psql "$url" -v ON_ERROR_STOP=1 -qc "DROP DATABASE IF EXISTS $name WITH (FORCE)" -c "CREATE DATABASE $name"
  url="${url%/*}/$name"
  wamn() { cargo run -q --manifest-path "$root/Cargo.toml" -p wamn-mrp --bin wamn-mrp -- --database-url "$url" "$@"; }
  wamn migrate
  {
    echo "BEGIN;"
    echo "CREATE TEMP TABLE workload ON COMMIT DROP AS"
    echo "  SELECT generate_series(1, $families)::int AS n, '2026-01-05'::date AS day0;"
    cat "$root/crates/wamn-mrp/benches/pipeline.sql"
    echo "COMMIT;"
  } | psql "$url" -v ON_ERROR_STOP=1 -q
  wamn run --snapshot-at 2026-01-05T00:00:00Z
  out=${out:-"$root/target/mrp-plan-$families.html"}
fi

out=${out:-"$root/target/mrp-plan.html"}
data=$(psql "$url" -v ON_ERROR_STOP=1 -qAt -v run="$run" -f "$dir/query.sql")
if [[ -z $data || $data == *'"run" : null'* || $data == *'"run":null'* ]]; then
  echo "No matching run in the database" >&2
  exit 1
fi
mkdir -p "$(dirname "$out")"
{
  sed '/^__DATA__$/,$d' "$dir/template.html"
  printf '%s\n' "$data"
  sed '1,/^__DATA__$/d' "$dir/template.html"
} > "$out"
echo "$out"
