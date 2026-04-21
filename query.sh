#!/usr/bin/env bash
# First-run sanity query: stream call-sites from HEAD of ghg.
#
# First invocation populates the commit DAG eagerly (a few seconds on ghg) and then
# lazy-fills the tree listing + parse facts for every TS blob at HEAD. The cache lives
# at ~/dev/ghg/.repograph/index.duckdb; subsequent runs are instant.
set -euo pipefail

REPO="${1:-$HOME/dev/ghg}"

cargo run --release --bin repograph -- query "$REPO" '
query {
  Head {
    files {
      path: relativePath @output
      callSites {
        caller: callerOrdinal @output
        method: methodName @output
        kind: callKindHint @output
      }
    }
  }
}
' | head -50
