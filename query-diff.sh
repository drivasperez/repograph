#!/usr/bin/env bash
# Emit call-sites that exist at HEAD but NOT on the tip of another branch, for a given
# function in a given file.
#
# Usage:
#   ./query-diff.sh <repo> <file-path> <caller-ordinal> [branch=main]
#
# Example:
#   ./query-diff.sh ~/dev/ghg packages/server/src/app.ts bootstrap
#   ./query-diff.sh ~/dev/ghg src/index.ts '<module>' develop
#
# Each row is a call-site that's present at HEAD but has no structural twin
# ((callerOrdinal, methodName, receiverSyntax, callKindHint)) on the target branch's
# version of the same file — i.e. added since the branch was cut.
set -euo pipefail

REPO="${1:-$HOME/dev/ghg}"
FILE="${2:?file path relative to repo root, e.g. src/foo.ts}"
CALLER="${3:-<module>}"
BRANCH="${4:-main}"

BIN="${REPOGRAPH_BIN:-./target/release/repograph}"

"$BIN" query "$REPO" "
query {
  Head {
    file(path: \"$FILE\") {
      callSites {
        caller: callerOrdinal @output @filter(op: \"=\", value: [\"\$fn\"])
        method: methodName     @output @tag(name: \"m\")
        receiver: receiverSyntax @output @tag(name: \"r\")
        kind: callKindHint     @output @tag(name: \"k\")
        line: line             @output

        file {
          atBranch(name: \"$BRANCH\") {
            callSites
              @fold
              @transform(op: \"count\")
              @filter(op: \"=\", value: [\"\$zero\"]) {
                callerOrdinal   @filter(op: \"=\", value: [\"\$fn\"])
                methodName      @filter(op: \"=\", value: [\"%m\"])
                receiverSyntax  @filter(op: \"=\", value: [\"%r\"])
                callKindHint    @filter(op: \"=\", value: [\"%k\"])
            }
          }
        }
      }
    }
  }
}
" --var "fn=$CALLER" --var "zero=0"
