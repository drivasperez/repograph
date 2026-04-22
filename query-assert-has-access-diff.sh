#!/usr/bin/env bash
# Transitive permission-check drift detector for the `assertHasAccess` pattern.
#
# The ghg idiom:
#
#   assertHasAccess(context, {
#     allowList: [PermissionType.ViewFootprint, PermissionType.EditFootprint],
#     allowAnyObject: false,
#     objectId,
#     identifier,
#   });
#
# The permission key isn't a positional string — it lives inside
# `allowList: [PermissionType.X]`. Extracting it needs the nested CallArg tree
# (schema v6): `args[ordinal=1].children[keyName=allowList].children[kind=member]`.
#
# Diff direction: HEAD gained a (function, permission) pair that wasn't
# transitively reachable on the baseline branch. Silent privilege-escalation
# detector for the ghg shape. Invert the Head / atBranch hops for the
# loss-direction (see query-perms-diff.sh for the pattern).
#
# Transitive walk goes through `FunctionDecl.transitiveCallees` so the check
# is caught even when `assertHasAccess` is called from a helper N hops away.
#
# Usage:
#   ./query-assert-has-access-diff.sh <repo> [checker=assertHasAccess] [branch=main] [maxDepth=10]
#
# Output: one JSON-ish row per newly-introduced (function, permission) pair.
# Empty output means nothing new is being gated.
#
# Paired with `query-perms-diff.sh` / `query-perms-gained.sh` (the simpler
# `permissions.check("X")` shape).
set -euo pipefail

REPO="${1:-.}"
CHECKER="${2:-assertHasAccess}"
BRANCH="${3:-main}"
MAX_DEPTH="${4:-10}"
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
            methodName @filter(op: \"=\", value: [\"\$checker\"])
            args {
              ordinal @filter(op: \"=\", value: [\"\$optArg\"])
              kind @filter(op: \"=\", value: [\"\$objectKind\"])
              children {
                keyName @filter(op: \"=\", value: [\"\$allowList\"])
                kind @filter(op: \"=\", value: [\"\$arrayKind\"])
                children {
                  kind @filter(op: \"=\", value: [\"\$memberKind\"])
                  perm: literalValue @output @tag(name: \"p\")
                }
              }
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
                    methodName @filter(op: \"=\", value: [\"\$checker\"])
                    args {
                      ordinal @filter(op: \"=\", value: [\"\$optArg\"])
                      kind @filter(op: \"=\", value: [\"\$objectKind\"])
                      children {
                        keyName @filter(op: \"=\", value: [\"\$allowList\"])
                        kind @filter(op: \"=\", value: [\"\$arrayKind\"])
                        children {
                          kind @filter(op: \"=\", value: [\"\$memberKind\"])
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
  }
}
" \
  --var "checker=$CHECKER" \
  --var "optArg=1" \
  --var "objectKind=object" \
  --var "allowList=allowList" \
  --var "arrayKind=array" \
  --var "memberKind=member" \
  --var "zero=0"
