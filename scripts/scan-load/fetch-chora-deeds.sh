#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>
#
# Fetch the repo deeds the scan loader falls back to.
#
# For every scan in SCANS_DIR whose repo name has no row in the chora
# registry (REPOS_JSON, chora-registry worker/data/repos.json), fetch
# <name>_chora.deed from the default branch of <owner>/<name>, read-only
# and unauthenticated (raw.githubusercontent.com), into OUT_DIR.
# OUT_DIR/fetch.tsv records each attempt: name, status (found | absent |
# error), and the detail. "absent" includes a private repository, which
# answers 404 to an unauthenticated read.  The loader (verisim-load-scans --deeds)
# reads the files; it never calls GitHub itself.
#
# Usage: fetch-chora-deeds.sh SCANS_DIR REPOS_JSON OUT_DIR [OWNER]
# Needs: curl, jq.  OWNER defaults to hyperpolymath.
set -euo pipefail

scans=${1:?scans dir}
repos=${2:?registry repos.json}
out=${3:?output dir}
owner=${4:-hyperpolymath}

command -v curl >/dev/null || { echo "fetch-chora-deeds: curl not found" >&2; exit 2; }
command -v jq >/dev/null || { echo "fetch-chora-deeds: jq not found" >&2; exit 2; }
mkdir -p "$out"

registered=$(mktemp)
trap 'rm -f "$registered"' EXIT
jq -r '.[].name' "$repos" | sort -u >"$registered"

: >"$out/fetch.tsv"
for f in "$scans"/*.json; do
  name=$(basename "$f" .json)
  if grep -qxF -- "$name" "$registered"; then
    continue
  fi
  # A GitHub repository name is [A-Za-z0-9._-]; anything else cannot be one.
  if ! [[ $name =~ ^[A-Za-z0-9._-]+$ ]]; then
    printf '%s\tabsent\tnot a repository name\n' "$name" >>"$out/fetch.tsv"
    continue
  fi
  url="https://raw.githubusercontent.com/$owner/$name/HEAD/${name}_chora.deed"
  code=$(curl -sS -o "$out/.body" -w '%{http_code}' "$url" 2>"$out/.err" || true)
  case "$code" in
    200)
      mv "$out/.body" "$out/${name}_chora.deed"
      printf '%s\tfound\t%s\n' "$name" "$url" >>"$out/fetch.tsv" ;;
    404)
      printf '%s\tabsent\tHTTP 404 %s\n' "$name" "$url" >>"$out/fetch.tsv" ;;
    *)
      printf '%s\terror\tHTTP %s %s\n' "$name" "$code" "$(tr '\n' ' ' <"$out/.err")" >>"$out/fetch.tsv" ;;
  esac
done
rm -f "$out/.err" "$out/.body"
cut -f2 "$out/fetch.tsv" | sort | uniq -c
