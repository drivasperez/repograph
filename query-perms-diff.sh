#!/usr/bin/env bash
# Silent permission-check drift detector.
#
# For each DIRECT call to `<service>.<method>("perm-key")` on the target branch that
# does NOT have a structural twin — same (caller, receiver, method, first-arg-literal)
# — on `main`, emit a row. Catches "this service method used to check permission X
# and still does... but now also (or only) checks permission Y".
#
# Usage:
#   ./query-perms-diff.sh <repo> [service=PermissionsService] [method=check] [branch=main]
#
# Caveat: this is DIRECT calls only. A service method that checks permissions
# transitively via a helper (e.g. `verifyOwnership()`) is invisible to this lint.
# Use the transitive variant (docs/queries.md §L8) which walks
# `FunctionDecl.transitiveCallees(maxDepth: …)` through the cross-file resolver.
set -euo pipefail

REPO="${1:-.}"
SERVICE="${2:-PermissionsService}"
METHOD="${3:-check}"
BRANCH="${4:-main}"
BIN="${REPOGRAPH_BIN:-./target/release/repograph}"

"$BIN" query "$REPO" "
query {
  Head {
    files {
      filePath: relativePath @output
      callSites {
        caller: callerOrdinal @output @tag(name: \"c\")
        receiver: receiverSyntax @filter(op: \"=\", value: [\"\$svc\"])
        method: methodName @filter(op: \"=\", value: [\"\$m\"])
        line @output
        args {
          ordinal @filter(op: \"=\", value: [\"\$zero\"])
          kind @filter(op: \"=\", value: [\"\$string\"])
          perm: literalValue @output @tag(name: \"p\")
        }
        file {
          atBranch(name: \"$BRANCH\") {
            callSites
              @fold @transform(op: \"count\")
              @filter(op: \"=\", value: [\"\$zero\"]) {
                callerOrdinal @filter(op: \"=\", value: [\"%c\"])
                receiverSyntax @filter(op: \"=\", value: [\"\$svc\"])
                methodName @filter(op: \"=\", value: [\"\$m\"])
                args {
                  ordinal @filter(op: \"=\", value: [\"\$zero\"])
                  kind @filter(op: \"=\", value: [\"\$string\"])
                  literalValue @filter(op: \"=\", value: [\"%p\"])
                }
            }
          }
        }
      }
    }
  }
}
" --var "svc=$SERVICE" --var "m=$METHOD" --var "string=string" --var "zero=0"
