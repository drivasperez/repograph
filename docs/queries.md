# Repograph Query Cookbook

A living list of queries worth running against a real TypeScript monorepo. Each one
shows a distinct capability of the Trustfall schema or the peer SQL surface.

## How to run

All Trustfall examples assume you've built the release binary:

```bash
cargo build --release --bin repograph
BIN=./target/release/repograph
REPO=~/dev/ghg          # or any TS/JS git repo
```

Trustfall queries pipe straight through the CLI:

```bash
$BIN query $REPO '<query>' [--limit N] [--var NAME=VALUE]...
```

Output is one JSON-ish record per line, streamed as rows land. `| head -N` stops the
query early — Trustfall's iterator is lazy, so the adapter stops producing. `--limit N`
is the built-in equivalent.

SQL queries go through the DuckDB CLI directly, against the cache file repograph
writes:

```bash
duckdb ~/dev/ghg/.repograph/index.duckdb "<sql>"
```

The cache is populated lazily by Trustfall queries. To pre-warm an entire branch so SQL
analytical queries hit a fully populated cache, run `repograph warm <repo> --scope
branch:main` first.

---

## 1. Sanity / cold-run query

The first query to run against a fresh repo — streams call sites off HEAD. Exercises
tree-listing lazy fill, per-blob fact parsing, and the call-site extractor.

**`query.sh`** (in the repo root):

```bash
#!/usr/bin/env bash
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
```

---

## 2. Diff against a branch

Call-sites that exist at HEAD but not on the tip of another branch, scoped to one
function in one file. Uses the canonical Trustfall "not-exists" idiom
(`@fold @transform(op: "count") @filter(op: "=", value: ["$zero"])`).

**`query-diff.sh`** (in the repo root):

```bash
#!/usr/bin/env bash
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
```

---

## 3. "Who imports React?" — package fan-in

Stream one `(file, package)` row per named import, count in shell.

```graphql
query {
  Files {
    path: relativePath @output
    imports @filter(op: "=", value: ["$pkg"]) {
      specifier @output
    }
  }
}
```

```bash
$BIN query $REPO '<above>' --var pkg=react \
  | awk -F'"path": ' '{print $2}' | sort -u | wc -l
```

Swap `pkg` for any npm specifier. For a distribution: drop the filter, pipe through
`awk` on `"specifier"`, `sort | uniq -c | sort -rn`.

---

## 4. Exported async functions in a directory — service-surface audit

What background work does this package expose?

```graphql
query {
  Head { root { allFiles {
    path: relativePath @output @filter(op: "has_prefix", value: ["$dir"])
    functionDecls {
      name @output @filter(op: "is_not_null")
      isExported @filter(op: "=", value: ["$true"])
      isAsync @filter(op: "=", value: ["$true"])
    }
  } } }
}
```

```bash
$BIN query $REPO '<above>' --var dir=packages/server/src --var true=true
```

---

## 5. `new Date()` audit — timezone footgun census

```graphql
query {
  Head { files {
    path: relativePath @output
    callSites {
      methodName @filter(op: "=", value: ["$ctor"])
      callKindHint @filter(op: "=", value: ["$new"])
      receiver: receiverSyntax @output @filter(op: "=", value: ["$date"])
      line @output
    }
  } }
}
```

```bash
$BIN query $REPO '<above>' --var ctor=constructor --var new=new --var date=Date
```

Every `new Date()` call across the repo, with enclosing file and line.

---

## 6. Dodgy-API audit — `(receiver, method)` pair

Swap in any scary pair: `child_process.exec`, `fs.readFileSync`, `eval` (as simple
call), `crypto.randomBytes`, etc.

```graphql
query {
  Head { files {
    path: relativePath @output
    callSites {
      caller: callerOrdinal @output
      receiver: receiverSyntax @output @filter(op: "=", value: ["$mod"])
      method: methodName @output @filter(op: "=", value: ["$fn"])
      line @output
    }
  } }
}
```

```bash
$BIN query $REPO '<above>' --var mod=child_process --var fn=exec
$BIN query $REPO '<above>' --var mod=fs --var fn=readFileSync
```

For bare calls (no receiver), leave out the `receiverSyntax` filter and add
`callKindHint` filtered to `"simple"`.

---

## 7. Files on this branch that are missing on another branch

Every HEAD file whose path doesn't exist on `main` — i.e. brand-new files on the
current branch.

```graphql
query {
  Head { files {
    path: relativePath @output
    file {
      atBranch(name: "main")
        @fold
        @transform(op: "count")
        @filter(op: "=", value: ["$zero"]) {
          relativePath
      }
    }
  } }
}
```

```bash
$BIN query $REPO '<above>' --var zero=0
```

---

## 8. First revision where `Logger.error` appears — history archaeology

Walks main newest → oldest; surface the commits where at least one `Logger.error` call
exists, then take the oldest. Warm first: `repograph warm $REPO --scope branch:main`.

```graphql
query {
  RevisionsOnBranch(name: "main") {
    sha @output
    committerTs @output
    files {
      callSites @fold @transform(op: "count") @filter(op: ">", value: ["$zero"]) {
        receiverSyntax @filter(op: "=", value: ["$logger"])
        methodName @filter(op: "=", value: ["$method"])
      }
    }
  }
}
```

```bash
$BIN query $REPO '<above>' --var logger=Logger --var method=error --var zero=0 \
  | tail -1    # oldest matching commit
```

---

## 9. Default-export arrow functions — stylistic census

```graphql
query {
  Head { files {
    path: relativePath @output
    exports {
      kind @filter(op: "=", value: ["$default"])
    }
    arrowFunctions {
      bindingName @output
      isExported @filter(op: "=", value: ["$true"])
    }
  } }
}
```

```bash
$BIN query $REPO '<above>' --var default=default --var true=true
```

Modules whose `export default` is an arrow rather than a named declaration — common
lint target in monorepos.

---

## 10. Classes with too many methods — complexity hotspots (SQL)

The Trustfall surface doesn't do GROUP BY efficiently; this is a job for the SQL
surface.

```sql
SELECT
  c.name,
  COUNT(m.method_ordinal) AS method_count
FROM class_decls c
JOIN methods m USING (blob_sha, analyzer_id)
GROUP BY c.name
HAVING method_count > 20
ORDER BY method_count DESC
LIMIT 20;
```

```bash
duckdb ~/dev/ghg/.repograph/index.duckdb "<sql>"
```

(Consider pre-warming: `repograph warm $REPO --scope head`.)

---

## 11. Method-name collisions across classes (SQL)

Plain methods (not ctor/get/set) defined on many classes — candidates for extracting a
common interface.

```sql
SELECT
  name,
  COUNT(DISTINCT class_ordinal || ':' || hex(blob_sha)) AS classes
FROM methods
WHERE kind = 0          -- Method, not Constructor/Get/Set
GROUP BY name
HAVING classes > 5
ORDER BY classes DESC
LIMIT 20;
```

---

## 12. God-file detector — modules with too many exports (SQL)

```sql
SELECT
  hex(blob_sha) AS blob,
  COUNT(*) AS exports
FROM exports
GROUP BY blob_sha
HAVING exports > 15
ORDER BY exports DESC
LIMIT 20;
```

Pair with a Trustfall lookup to recover the path:

```graphql
query {
  Head { files @filter(op: "=", value: ["$blob"]) {
    path: relativePath @output
    blobSha: blobSha @output
  } }
}
```

---

## 13. Top-N external dependencies (SQL)

```sql
SELECT specifier, COUNT(*) AS uses
FROM imports
WHERE specifier NOT LIKE '.%' AND specifier NOT LIKE '/%'
GROUP BY specifier
ORDER BY uses DESC
LIMIT 25;
```

---

## 14. Call-site hotspots — who gets called the most (SQL)

```sql
SELECT method_name, COUNT(*) AS calls
FROM call_sites
GROUP BY method_name
ORDER BY calls DESC
LIMIT 30;
```

Noisy unless you scope it — e.g. add `WHERE call_kind_hint = 'property' AND receiver_syntax = 'log'`.

---

## 15. Materialization dashboard — what's warm? (SQL)

Useful when a query feels slow and you're not sure if it's a cold cache.

```sql
SELECT
  SUM(has_tree)          AS trees,
  SUM(has_diff)          AS diffs,
  SUM(has_blob_coverage) AS parsed_commits,
  COUNT(*)               AS total
FROM commit_materialization;
```

---

## Time-travel queries

The previous sections query a single point in time (HEAD, or HEAD-vs-one-branch).
These walk the commit DAG itself.

All of these benefit from a warm cache. Run once, warm the rest with
`repograph warm $REPO --scope branch:main` if you plan to keep asking.

### 16. File birthday + most-recent-touch

Two commits, one query. `firstRevision` follows rename chains back to the `Added`
change; `latestChange` is the newest `FileChange` pointing at this file.

```graphql
query {
  Head { file(path: "$path") {
    birthCommit: firstRevision {
      sha @output
      authoredTs @output
      shortMessage @output
    }
    lastChange: latestChange {
      kind @output
      revision {
        sha @output
        authoredTs @output
        shortMessage @output
      }
    }
  }}
}
```

```bash
$BIN query $REPO '<above>' --var path=packages/server/src/app.ts
```

### 17. File history — every commit that touched it, newest first

Rename-aware: a rename from `a.ts` → `b.ts` appears in both paths' histories with
`kind = "renamed"`.

```graphql
query {
  Head { file(path: "$path") {
    history {
      kind @output
      path @output
      oldPath @output
      addedLines @output
      removedLines @output
      revision {
        sha: sha @output
        authorName @output
        authoredTs @output
        shortMessage @output
      }
    }
  }}
}
```

```bash
$BIN query $REPO '<above>' --var path=src/lib/auth.ts --limit 20
```

Filter to rename events only: add `@filter(op: "=", value: ["$rename"])` on
`kind` and `--var rename=renamed`.

### 18. "Did this function exist at commit X?"

Point-in-time existence check via `atRevision`, folded to a count.

```graphql
query {
  Head { file(path: "$path") {
    atRevision(sha: "$sha") {
      present: relativePath @output
      matches: functionDecls
        @fold @transform(op: "count")
        @filter(op: ">", value: ["$zero"]) {
          name @filter(op: "=", value: ["$fn"])
          isExported @output
          isAsync @output
          startLine: startLine @output
          endLine: endLine @output
      }
    }
  }}
}
```

```bash
$BIN query $REPO '<above>' \
  --var path=src/lib/auth.ts --var sha=abc123... --var fn=signToken --var zero=0
```

### 19. Oldest commit on `main` where a call-site pattern is still present

Walks main newest → oldest, keeps commits where any `(receiver, method)` call-site
matches, then shell-sort ASC by `authoredTs` and take the top row.

```graphql
query {
  RevisionsOnBranch(name: "main") {
    sha @output
    authoredTs @output
    shortMessage @output
    files {
      callSites @fold @transform(op: "count") @filter(op: ">", value: ["$zero"]) {
        receiverSyntax @filter(op: "=", value: ["$receiver"])
        methodName @filter(op: "=", value: ["$method"])
      }
    }
  }
}
```

```bash
$BIN query $REPO '<above>' \
    --var receiver=Logger --var method=error --var zero=0 \
  | jq -s 'sort_by(.authoredTs) | .[0]'
```

The oldest timestamp is where the pattern was first introduced (approximately —
"still present" rather than "just introduced", but close in practice).

> **Warn-up cost.** This touches every commit's fact set; warm first or accept a
> long first run.

### 20. Function lifetime — commits in its file's history where it existed

For a function `F` in file `P`, walk every change to `P` and count commits where
`F` is declared. Lets you spot briefly-lived helpers or functions that survived
refactors.

```graphql
query {
  Head { file(path: "$path") {
    history {
      revision {
        sha: sha @output
        authoredTs @output
        shortMessage @output
      }
      file {
        functionDecls
          @fold @transform(op: "count")
          @filter(op: ">", value: ["$zero"]) {
            name @filter(op: "=", value: ["$fn"])
        }
      }
    }
  }}
}
```

```bash
$BIN query $REPO '<above>' \
  --var path=src/lib/auth.ts --var fn=signToken --var zero=0
```

Pipe the output through `sort -t'"authoredTs":' -k2 -n` for ascending chronological
order, then `head -1` / `tail -1` for the first-seen and last-seen commits.

### 21. Files this branch added relative to main

Files whose path doesn't exist on `main` at all — brand-new files on the current
branch.

```graphql
query {
  Head { files {
    path: relativePath @output
    file {
      atBranch(name: "main")
        @fold @transform(op: "count")
        @filter(op: "=", value: ["$zero"]) {
          relativePath
      }
    }
  }}
}
```

```bash
$BIN query $REPO '<above>' --var zero=0
```

### 22. Commit fingerprint — what each commit changed (SQL)

One row per commit: file count, per-kind tallies, lines-added / lines-removed.
Useful for spotting mass refactors ("this commit touched 600 files") or noisy
branches.

```sql
SELECT
  hex(to_sha) AS sha,
  COUNT(*)                                 AS files_changed,
  SUM(CASE WHEN kind = 0 THEN 1 ELSE 0 END) AS added,
  SUM(CASE WHEN kind = 1 THEN 1 ELSE 0 END) AS modified,
  SUM(CASE WHEN kind = 2 THEN 1 ELSE 0 END) AS removed,
  SUM(CASE WHEN kind = 3 THEN 1 ELSE 0 END) AS renamed,
  SUM(added_lines)                          AS lines_added,
  SUM(removed_lines)                        AS lines_removed
FROM diff_records
GROUP BY to_sha
ORDER BY files_changed DESC
LIMIT 25;
```

Kind codes: `0=Added, 1=Modified, 2=Removed, 3=Renamed, 4=Copied`. This works only
for commits whose diffs are materialized — `warm --scope branch:main` first.

### 23. Churn leaderboard — most-changed paths over history (SQL)

```sql
SELECT
  path,
  COUNT(*)                              AS touches,
  SUM(added_lines)                       AS lines_added,
  SUM(removed_lines)                     AS lines_removed,
  SUM(added_lines) + SUM(removed_lines)  AS churn
FROM diff_records
WHERE added_lines IS NOT NULL            -- skip binary files
GROUP BY path
ORDER BY churn DESC
LIMIT 25;
```

Classic churn metric — high-churn files often correlate with high-bug-rate ones.

### 24. Rename chains — files that moved through multiple paths (SQL)

```sql
SELECT
  old_path,
  path AS new_path,
  COUNT(DISTINCT to_sha) AS rename_commits
FROM diff_records
WHERE kind = 3               -- Renamed
GROUP BY old_path, path
ORDER BY rename_commits DESC
LIMIT 20;
```

Pairs of `(from, to)` — join back to your own head for the full chain if interesting.

### 25. Author fingerprint — who touches which directory (SQL)

```sql
SELECT
  c.author_email,
  SUBSTR(d.path, 1, INSTR(d.path || '/', '/') - 1) AS top_dir,
  COUNT(*) AS touches
FROM diff_records d
JOIN commits c ON c.sha = d.to_sha
GROUP BY c.author_email, top_dir
ORDER BY touches DESC
LIMIT 30;
```

Rough ownership signal. Substring trick pulls the first path segment as a
directory bucket.

---

## Temporal lints

These queries detect invariants that **cannot** be caught by looking at the current
branch alone — they only manifest as a *change* between two refs. Typical CI use:
run against `HEAD` vs `main`, fail the build if any rows come back.

Boilerplate every query below needs:

```bash
HEAD_SHA=$(git -C $REPO rev-parse HEAD)
MAIN_SHA=$(git -C $REPO rev-parse main)
BIN=./target/release/repograph
```

CI-integration pattern:

```bash
out=$($BIN query $REPO '<lint-query>' --var headSha=$HEAD_SHA --var ... )
if [ -n "$out" ]; then
  echo "$out"
  exit 1       # fail CI; each row is one lint violation
fi
```

### L1. File was deleted on this branch

Any path that exists on main but has been removed (or renamed-without-tracking) at
HEAD. Catches "accidentally deleted the file before moving its contents", rename
mistakes, etc.

```graphql
query {
  Branch(name: "main") {
    files {
      path: relativePath @output
      atRevision(sha: "$headSha")
        @fold @transform(op: "count")
        @filter(op: "=", value: ["$zero"]) {
          relativePath
      }
    }
  }
}
```

```bash
$BIN query $REPO '<above>' --var headSha=$HEAD_SHA --var zero=0
```

### L2. Previously-exported function is no longer exported

Silent API break: a function that main published is either gone at HEAD or has been
de-exported (made private). The `atRevision` hop into the same file on HEAD handles
the "still there, just unexported" case; L1 above handles the "file gone" case.

```graphql
query {
  Branch(name: "main") {
    files {
      filePath: relativePath @output
      functionDecls {
        fn: name @output @tag(name: "n") @filter(op: "is_not_null")
        isExported @filter(op: "=", value: ["$true"])
        file {
          atRevision(sha: "$headSha") {
            functionDecls
              @fold @transform(op: "count")
              @filter(op: "=", value: ["$zero"]) {
                name @filter(op: "=", value: ["%n"])
                isExported @filter(op: "=", value: ["$true"])
            }
          }
        }
      }
    }
  }
}
```

```bash
$BIN query $REPO '<above>' \
  --var headSha=$HEAD_SHA --var true=true --var zero=0
```

One row per `(file, function)` pair that lost its public export.

### L3. Function became async — caller-breaking signature change

A function that was sync on main is async at HEAD. Every existing caller that doesn't
`await` the result is now broken. Anchored at HEAD (we want HEAD's async functions)
and verifies "this function was sync on main".

```graphql
query {
  Head {
    files {
      filePath: relativePath @output
      functionDecls {
        fn: name @output @tag(name: "n") @filter(op: "is_not_null")
        isAsync @filter(op: "=", value: ["$true"])
        file {
          atBranch(name: "main") {
            functionDecls
              @fold @transform(op: "count")
              @filter(op: ">", value: ["$zero"]) {
                name @filter(op: "=", value: ["%n"])
                isAsync @filter(op: "=", value: ["$false"])
            }
          }
        }
      }
    }
  }
}
```

```bash
$BIN query $REPO '<above>' --var true=true --var false=false --var zero=0
```

Inverse ("was async, now sync" — some caller's `await` is now spurious) is the same
query with the `$true`/`$false` flipped.

### L4. Class method removed

API break at method granularity. For every `(class, method)` on main, require that
combination to still exist at HEAD. Rename of either the class or the method
produces a row.

```graphql
query {
  Branch(name: "main") {
    files {
      filePath: relativePath @output
      classDecls {
        cls: name @output @tag(name: "c") @filter(op: "is_not_null")
        methods {
          methodName: name @output @tag(name: "m")
          file {
            atRevision(sha: "$headSha") {
              classDecls
                @fold @transform(op: "count")
                @filter(op: "=", value: ["$zero"]) {
                  name @filter(op: "=", value: ["%c"])
                  methods {
                    name @filter(op: "=", value: ["%m"])
                  }
              }
            }
          }
        }
      }
    }
  }
}
```

```bash
$BIN query $REPO '<above>' --var headSha=$HEAD_SHA --var zero=0
```

### L5. New npm dependency introduced (SQL)

A bare (non-relative) import specifier appears at HEAD but was nowhere on main.
Doing this in SQL — repo-level not per-file — avoids false positives where a package
was already in use elsewhere on main.

Cache must have both revisions warm: `repograph warm $REPO --scope head` AND
`repograph warm $REPO --scope branch:main` first.

```sql
WITH main_specs AS (
  SELECT DISTINCT i.specifier
  FROM tree_listings t
  JOIN imports i USING (blob_sha)
  WHERE t.commit_sha = unhex('$MAIN_SHA_HEX')
    AND i.specifier NOT LIKE '.%'
    AND i.specifier NOT LIKE '/%'
),
head_specs AS (
  SELECT DISTINCT i.specifier, t.path AS example_file
  FROM tree_listings t
  JOIN imports i USING (blob_sha)
  WHERE t.commit_sha = unhex('$HEAD_SHA_HEX')
    AND i.specifier NOT LIKE '.%'
    AND i.specifier NOT LIKE '/%'
)
SELECT h.specifier, h.example_file
FROM head_specs h
LEFT JOIN main_specs m ON h.specifier = m.specifier
WHERE m.specifier IS NULL;
```

```bash
duckdb $REPO/.repograph/index.duckdb \
  "$(sed "s/\$MAIN_SHA_HEX/$MAIN_SHA/;s/\$HEAD_SHA_HEX/$HEAD_SHA/" <<<'<sql>')"
```

### L6. File's exported-surface shrank (SQL)

Rough but cheap API-break metric: the number of `export` statements in a file
dropped between main and HEAD. A row is "file X had N exports on main, now has M < N".

```sql
WITH head_ex AS (
  SELECT t.path, COUNT(*) AS n
  FROM tree_listings t
  JOIN exports e USING (blob_sha)
  WHERE t.commit_sha = unhex('$HEAD_SHA_HEX')
  GROUP BY t.path
),
main_ex AS (
  SELECT t.path, COUNT(*) AS n
  FROM tree_listings t
  JOIN exports e USING (blob_sha)
  WHERE t.commit_sha = unhex('$MAIN_SHA_HEX')
  GROUP BY t.path
)
SELECT m.path,
       m.n AS on_main,
       COALESCE(h.n, 0) AS at_head,
       m.n - COALESCE(h.n, 0) AS lost
FROM main_ex m
LEFT JOIN head_ex h ON m.path = h.path
WHERE COALESCE(h.n, 0) < m.n
ORDER BY lost DESC;
```

Emits one row per file where HEAD has strictly fewer exports than main. Pair with
L2 when you care about WHICH exports disappeared.

### L7. New call-site to a flagged API

The earlier `query-diff.sh` script handles this at per-file granularity for a named
caller; this variant looks repo-wide for specific dodgy `(receiver, method)` pairs.
Good for "no new `eval` / `child_process.exec` / `process.exit`" rules.

```graphql
query {
  Head {
    files {
      filePath: relativePath @output
      callSites {
        caller: callerOrdinal @output
        receiver: receiverSyntax @output @filter(op: "=", value: ["$recv"])
        method: methodName @output @filter(op: "=", value: ["$fn"])
        line @output
        file {
          atBranch(name: "main") {
            callSites
              @fold @transform(op: "count")
              @filter(op: "=", value: ["$zero"]) {
                receiverSyntax @filter(op: "=", value: ["$recv"])
                methodName @filter(op: "=", value: ["$fn"])
            }
          }
        }
      }
    }
  }
}
```

```bash
$BIN query $REPO '<above>' \
  --var recv=child_process --var fn=exec --var zero=0
```

One row per newly-introduced call to `child_process.exec`. Substitute any
`(receiver, method)` pair; or drop the `receiverSyntax` filter + add a
`callKindHint = "simple"` filter to catch bare-call cases like `eval()`.

### L8. Transitive permission-drift — helpers included

`query-perms-diff.sh` (§L7's predecessor) catches drift only when a service method
*directly* calls `PermissionsService.check("...")`. In practice most service methods
push permission checks down into a helper — `verifyOwnership(user, resource)`, which
then calls `permissions.check("...")`. The direct-call lint misses those.

With the cross-file callgraph resolver (`callgraph.resolver.cross-file`), the same
lint becomes a transitive-closure walk: for each exported method on a service class,
collect every `permissions.check("...")` reachable through `transitiveCallees`, and
diff the permission set against `main`.

```graphql
query {
  Branch(name: "main") {
    files {
      filePath: relativePath @output
      functionDecls {
        fn: name @output @tag(name: "f")
        transitiveCallees(maxDepth: 10) {
          # Any call-site inside the reached decl that looks like a permission check.
          outgoingCalls {
            receiver: receiverSyntax @filter(op: "=", value: ["$svc"])
            method: methodName @filter(op: "=", value: ["$m"])
            args {
              ordinal @filter(op: "=", value: ["$zero"])
              kind @filter(op: "=", value: ["$string"])
              perm: literalValue @output @tag(name: "p")
            }
          }
        }
        # On HEAD: same shape; if the set of reachable permission keys differs,
        # this function drifted.
        file {
          atRevision(sha: "$headSha") {
            functionDecls
              @fold @transform(op: "count")
              @filter(op: "=", value: ["$zero"]) {
                name @filter(op: "=", value: ["%f"])
                transitiveCallees(maxDepth: 10) {
                  outgoingCalls {
                    receiverSyntax @filter(op: "=", value: ["$svc"])
                    methodName @filter(op: "=", value: ["$m"])
                    args {
                      ordinal @filter(op: "=", value: ["$zero"])
                      kind @filter(op: "=", value: ["$string"])
                      literalValue @filter(op: "=", value: ["%p"])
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
```

```bash
$BIN query $REPO '<above>' \
  --var svc=permissions --var m=check --var string=string --var zero=0 \
  --var headSha=$HEAD_SHA
```

One row per `(function, permission-key)` that existed on `main` but no longer has a
structural twin on HEAD. The `maxDepth: 10` bound is deliberate — permission checks
nested deeper than that are rare in practice and unbounded DFS is a footgun on large
codebases. Tune up/down per project.

### Wiring the lints up in CI

One common pattern is to run all of them in a single script and bail on first
failure:

```bash
#!/usr/bin/env bash
set -e
BIN=./target/release/repograph
REPO=.
HEAD_SHA=$(git -C $REPO rev-parse HEAD)
MAIN_SHA=$(git -C $REPO rev-parse main)

fail() { echo "LINT FAILED: $1"; echo "$2"; exit 1; }

check() {  # name, query, args...
  local name="$1" q="$2"; shift 2
  local out
  out=$($BIN query $REPO "$q" "$@")
  [ -z "$out" ] || fail "$name" "$out"
}

check "L1 file deleted"            '<query-l1>' --var headSha=$HEAD_SHA --var zero=0
check "L2 export removed"          '<query-l2>' --var headSha=$HEAD_SHA --var true=true --var zero=0
check "L3 function became async"   '<query-l3>' --var true=true --var false=false --var zero=0
check "L4 class method removed"    '<query-l4>' --var headSha=$HEAD_SHA --var zero=0

echo "all lints pass"
```

Put it in `.github/workflows/*.yml` as a `repograph warm $REPO --scope branch:main &&
repograph warm $REPO --scope head` step followed by `./ci-lint.sh`. The warm step is
the slow part; the lints themselves are fast once both refs are cached.

## Trustfall pattern cheatsheet

| Intent | Idiom |
|---|---|
| **Not-exists** | `@fold @transform(op: "count") @filter(op: "=", value: ["$zero"])` |
| **At-least-one exists** | `@fold @transform(op: "count") @filter(op: ">", value: ["$zero"])` |
| **At-least-N** | `@fold @transform(op: "count") @filter(op: ">=", value: ["$n"])` |
| **All match P** | Fold, count rows *not* matching P, filter `== 0` |
| **Any match P** | Fold, count rows matching P, filter `> 0` |
| **Path-scoped** | `@filter(op: "has_prefix", value: ["$dir"])` on `relativePath` |
| **Substring match** | `@filter(op: "has_substring", value: ["$pat"])` |
| **Regex match** | `@filter(op: "regex", value: ["$pat"])` |
| **One-of set** | `@filter(op: "one_of", value: ["$set"])` with a list variable |
| **Tagged comparison** | `@tag(name: "x")` in one subtree, `@filter(op: "=", value: ["%x"])` in another |

Variables (`$name`) come from `--var name=value`. Tags (`%name`) are captured within
the query from an earlier sibling output.

## Known gotchas

- **Edge aliasing is invalid Trustfall.** `alias: edgeName { ... }` looks like GraphQL
  but Trustfall rejects it silently — the edge resolves, but property outputs come back
  as `null`. Only properties can be aliased (`alias: relativePath @output`).
- **`walkMode` is a `String`, not an enum.** Trustfall 0.8 doesn't model enum scalars.
  Pass `"FULL_DAG"` or `"FIRST_PARENT"` as a string literal.
- **SQL surface is read-only.** `INSERT`/`UPDATE`/`CREATE` statements will be rejected
  (in spirit today; hard-enforced once the DuckDB swap wires a `read_only` connection).
- **First run on a branch is slow.** Pre-warm with
  `repograph warm $REPO --scope branch:<name>` if you plan to do many history-scoped
  analytical queries. Cold time-travel queries (§16–25) pay for every commit's tree
  + diff + fact fill the first time.
- **`File.history` is file-anchored, not commit-anchored.** It follows the chain of
  changes to one file backwards through the DAG, honouring renames. It does NOT give
  you the full `RevisionsOnBranch` timeline — use `RevisionsOnBranch` / `RevisionsInRange`
  when you want "every commit", not "every commit that touched this file".
- **Trustfall can't sort its output.** When you need ascending-by-time ordering for a
  "first occurrence" query, emit `authoredTs` and sort in the shell (`jq -s 'sort_by(.authoredTs)'`
  or `sort -t':' -k2 -n` on the raw `--output` stream).
- **Aggregations across commits want SQL.** Trustfall's `@fold @transform(op: "count")`
  handles existence/counting *within one commit's context*; cross-commit aggregations
  (per-author churn, commits-per-week, etc.) are much better expressed against
  `commits` + `diff_records` directly.
