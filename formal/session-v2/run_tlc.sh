#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "$0")" && pwd)
jar=${TLA2TOOLS_JAR:-/Users/op/Projects/harness-lab/tools/tla2tools.jar}
java=${JAVA:-${JAVA_HOME:+$JAVA_HOME/bin/}java}
if [[ $java == java && $(command -v java || true) == /usr/bin/java && -x /opt/homebrew/opt/openjdk/bin/java ]]; then
    java=/opt/homebrew/opt/openjdk/bin/java
fi
[[ -f "$jar" ]] || { echo "Missing TLA2TOOLS_JAR $jar" >&2; exit 2; }

"$root/checker/run-conformance.sh"
exec python3 -B "$root/checker/run_tlc.py" "$java" "$jar" "$@"
