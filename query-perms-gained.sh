#!/usr/bin/env bash
# Inverse of query-perms-diff.sh: transitive permission-check GAIN detector.
#
# For each (function, permission-key) pair reachable at HEAD through ANY chain
# of calls (direct call or N-hop helper), flag it if the same pair is NOT
# reachable on the baseline branch. That catches the "this function now demands
# a permission it didn't before" case — review gate for silent privilege
# escalation and for checks wired to the wrong permission key.
#
# Walks `FunctionDecl.transitiveCallees(maxDepth: …)` through the cross-file
# resolver (`callgraph.resolver.cross-file`), so the lint follows permission
# checks through `verifyOwnership()`-style helpers.
#
# Usage:
#   ./query-perms-gained.sh <repo> [receiver=permissions] [method=check] [branch=main] [maxDepth=10]
#
# Output: one JSON-ish row per added (function, permission-key) pair. Empty
# output means no new gates.
#
# Paired with query-perms-diff.sh — run both in CI to catch drift in either
# direction.
set -euo pipefail

REPO="${1:-.}"
RECV="${2:-permissions}"
METHOD="${3:-check}"
BRANCH="${4:-main}"
MAX_DEPTH="${5:-10}"
BIN="${REPOGRAPH_BIN:-./target/release/repograph}"

"$BIN" query "$REPO" "
query {
  Head {
    files {
      filePath: relativePath @output
      functionDecls {
        fn: name @output @tag(name: \"f\")
        transitiveCallees(maxDepth: $MAX_DEPTH) {
          outgoingCalls {
            receiverSyntax @filter(op: \"=\", value: [\"\$recv\"])
            methodName @filter(op: \"=\", value: [\"\$m\"])
            args {
              ordinal @filter(op: \"=\", value: [\"\$zero\"])
              kind @filter(op: \"=\", value: [\"\$string\"])
              perm: literalValue @output @tag(name: \"p\")
            }
          }
        }
        file {
          atBranch(name: \"$BRANCH\") {
            functionDecls
              @fold @transform(op: \"count\")
              @filter(op: \"=\", value: [\"\$zero\"]) {
                name @filter(op: \"=\", value: [\"%f\"])
                transitiveCallees(maxDepth: $MAX_DEPTH) {
                  outgoingCalls {
                    receiverSyntax @filter(op: \"=\", value: [\"\$recv\"])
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
  }
}
" --var "recv=$RECV" --var "m=$METHOD" --var "string=string" --var "zero=0"
