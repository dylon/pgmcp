#!/usr/bin/env bash
# Run one SMT-LIB proof bundle and fail unless every negated obligation is unsat.

set -euo pipefail

if [ "$#" -ne 1 ]; then
    echo "usage: $0 path/to/model.smt2" >&2
    exit 2
fi

model="$1"
if [ ! -f "${model}" ]; then
    echo "z3-capped.sh: model not found: ${model}" >&2
    exit 2
fi

output=$(z3 -smt2 "${model}")
printf '%s\n' "${output}"

if [ -z "${output}" ] || printf '%s\n' "${output}" | grep -Evqx 'unsat'; then
    echo "z3-capped.sh: every obligation must be unsat" >&2
    exit 1
fi
