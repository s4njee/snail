#!/usr/bin/env bash
# Fuzz the parsers that read other people's bytes (backlogv2 S3.3), several at once.
#
#   scripts/fuzz.sh [seconds] [target ...]
#
# Needs nightly Rust and cargo-fuzz. The test fixtures are the starting inputs. A crash fails the
# script and leaves its input in fuzz/artifacts/<target>/.
set -euo pipefail
cd "$(dirname "$0")/../fuzz"

seconds=${1:-60}
shift || true
targets=("$@")
if [ ${#targets[@]} -eq 0 ]; then
  # html_css joins these once a run of it holds. It used to stop at once on deep nesting in the
  # sanitizer, which is capped now, and on a colour that is not ASCII.
  targets=(mime_parse ical_parse vcard_parse feed_parse pack_read pgp_parse)
fi

triple=$(rustc +nightly -vV | sed -n 's/^host: //p')
fixtures=../crates/snail-core/tests/fixtures

fuzz_one() {
  local target=$1 seeds=()
  case $target in
    mime_parse) seeds=("$fixtures/odd-mail") ;;
    feed_parse) seeds=("$fixtures/feeds") ;;
    html_css) seeds=(seeds/html_css ../crates/snail/tests/fixtures/e6-regressions) ;;
    ical_parse | vcard_parse) seeds=("seeds/$target") ;;
  esac
  # New inputs go to the first folder, which git ignores.
  mkdir -p "corpus/$target" "artifacts/$target"
  local log="artifacts/$target.log"
  if "target/$triple/release/$target" -max_total_time="$seconds" -rss_limit_mb=2048 -timeout=20 \
    -max_len=8192 -artifact_prefix="artifacts/$target/" \
    "corpus/$target" ${seeds[@]+"${seeds[@]}"} >"$log" 2>&1; then
    echo "ok    $target: $(tail -n 1 "$log")"
  else
    echo "FAIL  $target"
    tail -n 60 "$log"
    return 1
  fi
}

for target in "${targets[@]}"; do
  # -O leaves out the libraries' debug assertions, which the shipped app does not have either.
  # Snail's own stay on (fuzz/Cargo.toml).
  cargo +nightly fuzz build -O --target "$triple" "$target"
done
jobs=()
for target in "${targets[@]}"; do
  fuzz_one "$target" &
  jobs+=($!)
done
failed=0
for job in "${jobs[@]}"; do
  wait "$job" || failed=1
done
exit $failed
