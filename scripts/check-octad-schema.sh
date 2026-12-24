#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>
#
# check-octad-schema.sh: the Idris half of the octad schema correspondence.
#
# src/abi/VeriSimDB/ABI/OctadSchema.idr defines the octad write and read
# shapes once.  This script asks the type checker to judge every fixture in
# tests/fixtures/octad/ (the Rust half is
# rust-core/verisim-api/tests/octad_schema_fixtures.rs, over the same files):
#
#   1. the schema package builds under %default total and --total;
#   2. the schema module has no escape hatch (believe_me, assert_total,
#      assert_smaller, idris_crash, postulate, ...);
#   3. every top-level signature in it has a body (Idris2 0.8.0 accepts a
#      bodiless signature as total, so a missing body would be a silent hole);
#   4. every fixture file is listed in the manifest, and every manifest row
#      names a fixture that exists;
#   5. every fixture module, generated with the verdict the manifest records
#      (accept, or the exact DecodeError of a rejection), typechecks;
#   6. every flipped control (the opposite verdict) is REFUSED, at `verdict`,
#      for a typing reason: so the check in 5 cannot pass vacuously.
#
# Usage: scripts/check-octad-schema.sh
# Env:   IDRIS2 (default: idris2), RUSTC (default: rustc)
# Exit:  0 = every fixture judged as recorded; 1 = a misjudgement; 2 = could not run.

set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

idris2="${IDRIS2:-idris2}"
rustc="${RUSTC:-rustc}"
command -v "$idris2" >/dev/null 2>&1 || { echo "check-octad-schema: $idris2 not found" >&2; exit 2; }
command -v "$rustc" >/dev/null 2>&1 || { echo "check-octad-schema: $rustc not found" >&2; exit 2; }

schema=src/abi/VeriSimDB/ABI/OctadSchema.idr
fixtures=tests/fixtures/octad
work=build/octad-schema-check
rm -rf "$work"
mkdir -p "$work"

"$idris2" --version

# 1. The schema package.
rm -rf build/abi
(cd src/abi && "$idris2" --build verisimdb-octad-schema.ipkg) >"$work/schema-build.log" 2>&1 || { cat "$work/schema-build.log"; echo "ERROR: schema package refused" >&2; exit 1; }
cat "$work/schema-build.log"
if grep -q "^Error" "$work/schema-build.log" || ! compgen -G "build/abi/ttc/*/VeriSimDB/ABI/OctadSchema.ttc" >/dev/null; then echo "ERROR: schema package did not build" >&2; exit 1; fi
export IDRIS2_PATH="$PWD/build/abi/ttc${IDRIS2_PATH:+:$IDRIS2_PATH}"
echo "PASS: schema package builds (--total)"

# 2. No escape hatch.
if grep -nE 'believe_me|assert_total|assert_smaller|idris_crash|postulate|sorry|unsafePerformIO|%extern|%foreign' "$schema"; then
  echo "ERROR: escape-hatch marker in $schema" >&2
  exit 1
fi
echo "PASS: no escape-hatch marker in $schema"

# 3. Every top-level signature has a body.  A top-level signature is a
# column-0 line `name : ...`; a body is a column-0 line starting `name `
# that is not that signature.  (Records and data types are declared with
# `record` / `data` and have no such signature.)
missing=0
while IFS= read -r name; do
  if ! grep -qE "^${name}( |$)" <(grep -vE "^${name} :" "$schema"); then
    echo "ERROR: $name has a signature but no body in $schema" >&2
    missing=1
  fi
done < <(sed -nE 's/^([a-z][A-Za-z0-9_'"'"']*) :.*/\1/p' "$schema" | sort -u)
[[ $missing -eq 0 ]] || exit 1
sigs=$(sed -nE 's/^([a-z][A-Za-z0-9_'"'"']*) :.*/\1/p' "$schema" | sort -u | wc -l)
echo "PASS: all $sigs top-level signatures in $schema have a body"

# 4. Manifest and fixture files agree.
mapfile -t listed < <(grep -o '"file":"[^"]*"' "$fixtures/manifest.jsonl" | sed 's/"file":"//; s/"$//' | sort)
mapfile -t present < <(cd "$fixtures" && find write read -name '*.json' | sort)
if [[ "$(printf '%s\n' "${listed[@]}")" != "$(printf '%s\n' "${present[@]}")" ]]; then
  diff <(printf '%s\n' "${listed[@]}") <(printf '%s\n' "${present[@]}") >&2 || true
  echo "ERROR: manifest and fixture files disagree (< manifest only, > file only)" >&2
  exit 1
fi
(( ${#listed[@]} > 0 )) || { echo "ERROR: no fixtures" >&2; exit 1; }
echo "PASS: manifest lists exactly the ${#listed[@]} fixture files"

# 5 and 6.
# The generator is standard-library Rust, built with plain rustc.
"$rustc" --edition 2021 -O scripts/octad-schema/gen_idris_fixtures.rs -o "$work/gen_idris_fixtures"
"$work/gen_idris_fixtures" "$fixtures" "$work/gen"

pos=0
for file in "$work"/gen/positive/*.idr; do
  name="$(basename -- "$file" .idr)"
  log="$work/pos-$name.log"
  if ! "$idris2" --total --source-dir "$work/gen/positive" --build-dir "$work/build" --check "$file" >"$log" 2>&1 \
     || grep -q '^Error' "$log"; then
    cat "$log"
    echo "ERROR: fixture misjudged: $name" >&2
    exit 1
  fi
  pos=$((pos + 1))
done
echo "PASS: $pos fixture(s) judged as the manifest records"

neg=0
for file in "$work"/gen/negative/*.idr; do
  name="$(basename -- "$file" .idr)"
  log="$work/neg-$name.log"
  if "$idris2" --total --source-dir "$work/gen/negative" --build-dir "$work/build-neg" --check "$file" >"$log" 2>&1; then
    cat "$log"
    echo "ERROR: flipped verdict accepted: $name" >&2
    exit 1
  fi
  errors="$(grep -c '^Error' "$log" || true)"
  if [[ "$errors" -ne 1 ]] ||
     ! grep -q 'right hand side of verdict' "$log" ||
     grep -Eq 'Undefined name|Can.t find import|Couldn.t parse|Parse error|not in the source directory' "$log"; then
    cat "$log"
    echo "ERROR: flipped control $name failed for the wrong reason" >&2
    exit 1
  fi
  neg=$((neg + 1))
done
echo "PASS: $neg flipped control(s) refused at verdict"

[[ $pos -eq ${#listed[@]} && $neg -eq ${#listed[@]} ]] || { echo "ERROR: count mismatch" >&2; exit 1; }
echo "PASS: octad schema: ${#listed[@]} fixtures, $pos judged as recorded, $neg flipped controls refused"
