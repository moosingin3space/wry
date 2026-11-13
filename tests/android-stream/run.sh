#!/usr/bin/env bash
set -euo pipefail
root=$(cd -- "$(dirname -- "$0")/../.." && pwd)
output=$(mktemp -d)
trap 'rm -rf -- "$output"' EXIT
python3 - "$root/src/android/kotlin/RustInputStream.kt" "$output/RustInputStream.kt" <<'PY'
import pathlib, sys
pathlib.Path(sys.argv[2]).write_text(pathlib.Path(sys.argv[1]).read_text().replace('{{package}}', 'dev.wry'))
PY
"${KOTLINC:-kotlinc}" "$output/RustInputStream.kt" "$root/tests/android-stream/Rust.kt" \
  "$root/tests/android-stream/Main.kt" -include-runtime -d "$output/test.jar"
"${JAVA:-java}" -jar "$output/test.jar"
