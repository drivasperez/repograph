#!/usr/bin/env bash
# Transitive permission-check drift detector.
#
# For each (function, permission-key) pair reachable on the baseline branch
# through ANY chain of calls (direct call or N-hop helper), flag it if the
# same pair is NOT reachable at HEAD. That catches the silent-regression case:
# a service method used to be gated behind permission X, the gate got moved or
# removed, and the lint would have missed it if it only looked at direct calls.
#
# Walks `FunctionDecl.transitiveCallees(maxDepth: …)` through the cross-file
# resolver (`callgraph.resolver.cross-file`), so the lint follows permission
# checks through `verifyOwnership()`-style helpers.
#
# Usage:
#   ./query-perms-diff.sh <repo> [receiver=permissions] [method=check] [branch=main] [maxDepth=10]
#
# Output: one JSON-ish row per dropped (function, permission-key) pair. Empty
# output means no drift.
#
# CI integration:
#   out=$(./query-perms-diff.sh "$REPO")
#   if [ -n "$out" ]; then echo "$out"; exit 1; fi
set -euo pipefail

REPO="${1:-.}"
RECV="${2:-permissions}"
METHOD="${3:-check}"
BRANCH="${4:-main}"
MAX_DEPTH="${5:-10}"
BIN="${REPOGRAPH_BIN:-./target/release/repograph}"

HEAD_SHA=$("$BIN" head "$REPO")

"$BIN" query "$REPO" "
query {
  Branch(name: \"$BRANCH\") {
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
          atRevision(sha: \"$HEAD_SHA\") {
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
