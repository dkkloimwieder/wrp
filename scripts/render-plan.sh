#!/usr/bin/env bash
# Render one MRP run as a Gantt page in a single HTML file.
#
# scripts/render-plan.sh [--run ID] [--out FILE]
#   Renders the latest published run, or run ID, of the database in DATABASE_URL.
# scripts/render-plan.sh --workload N [--out FILE]
#   Loads N product families into a unique scratch database on the same server,
#   runs MRP, renders that run and drops the database on exit.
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
  # Keep the authority and query intact, including slashes in parameter values.
  [[ $url =~ ^(postgres(ql)?://[^/?]*)(/[^?]*)?(\?.*)?$ ]] || { echo "Invalid PostgreSQL URL" >&2; exit 2; }
  server=${BASH_REMATCH[1]}
  query=${BASH_REMATCH[4]}
  admin="$server/postgres$query"
  name=$(psql "$admin" -XqAt -v ON_ERROR_STOP=1 -c "SELECT 'mrp_render_' || replace(uuidv7()::text, '-', '')")
  url="$server/$name$query"

  # Defer interrupts until CREATE returns and we know whether to drop the database.
  interrupted=0
  trap 'interrupted=130' INT
  trap 'interrupted=143' TERM
  trap 'interrupted=129' HUP
  (trap '' INT TERM HUP; psql "$admin" -Xq -v ON_ERROR_STOP=1 -c "CREATE DATABASE $name")
  trap 'psql "$admin" -Xq -v ON_ERROR_STOP=1 -c "DROP DATABASE $name WITH (FORCE)"' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  trap 'exit 129' HUP
  ((interrupted == 0)) || exit "$interrupted"

  actual=$(psql "$url" -XqAt -v ON_ERROR_STOP=1 -c "SELECT current_database()")
  if [[ $actual != "$name" ]]; then
    echo "Expected scratch database $name, got $actual" >&2
    exit 1
  fi
  wamn() { cargo run -q --manifest-path "$root/Cargo.toml" -p wamn-mrp --bin wamn-mrp -- --database-url "$url" "$@"; }
  wamn migrate
  {
    echo "BEGIN;"
    echo "CREATE TEMP TABLE workload ON COMMIT DROP AS"
    echo "  SELECT generate_series(1, $families)::int AS n, '2026-01-05'::date AS day0;"
    cat "$root/crates/wamn-mrp/benches/pipeline.sql"
    # Keep the single shift in the shared benchmark and test fixture.
    cat <<'SQL'
UPDATE shift_calendar SET code = 'TWO_SHIFTS', name = 'Two weekday shifts' WHERE code = 'DAY';
INSERT INTO shift_calendar_window (id, shift_calendar_id, weekday, start_time, end_time)
SELECT uuidv7(), id, generate_series(0, 4), '16:00', '24:00'
FROM shift_calendar WHERE code = 'TWO_SHIFTS';
SQL
    echo "COMMIT;"
  } | psql "$url" -X -v ON_ERROR_STOP=1 -q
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
  printf '%s\n' "$data" | sed 's/</\\u003c/g'
  sed '1,/^__DATA__$/d' "$dir/template.html"
} > "$out"
echo "$out"
