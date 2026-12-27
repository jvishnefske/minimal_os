#!/usr/bin/env bash
# Checks that sonar-project.properties puts every tracked file in exactly one
# of sonar.sources and sonar.tests, so a new file is never left unanalysed.
#
#   scripts/sonar-paths.sh
set -euo pipefail

cd "$(dirname "$0")/.."
prop() { sed -n "s/^$1=//p" sonar-project.properties; }
IFS=, read -r -a paths <<< "$(prop sonar.sources),$(prop sonar.tests)"

status=0
while IFS= read -r file; do
    matches=0
    for path in "${paths[@]}"; do
        if [[ $file == "$path" || $file == "$path"/* ]]; then
            matches=$((matches + 1))
        fi
    done
    if ((matches != 1)); then
        echo "$file is in $matches of sonar.sources and sonar.tests (sonar-project.properties)" >&2
        status=1
    fi
done < <(git ls-files)
exit "$status"
