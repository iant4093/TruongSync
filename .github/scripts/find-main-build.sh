#!/usr/bin/env bash
# Finds a successful push build on main whose app code matches the commit being released,
# so publishing can reuse its signed installers instead of rebuilding them.
# When that commit's build was cancelled because a newer commit landed on main, the newer
# build is used instead (main moved on, and the newest code is what should ship).
# Prints run_id=<id> and sha=<commit> (empty run_id when a fresh build is needed) to $GITHUB_OUTPUT.
set -euo pipefail
repo="$GITHUB_REPOSITORY"
sha="$GITHUB_SHA"
wf="${WORKFLOW_FILE:-ci.yml}"
wait_minutes="${WAIT_MINUTES:-150}"
deadline=$(( $(date +%s) + wait_minutes * 60 ))

docs_only() { # every path is a README/doc/screenshot change that CI skips
  local f
  while IFS= read -r f; do
    [ -z "$f" ] && continue
    case "$f" in
      *.md|docs/*|LICENSE) ;;
      *) return 1 ;;
    esac
  done
  return 0
}

has_installers() {
  local n
  n=$(gh api "repos/$repo/actions/runs/$1/artifacts?per_page=100" \
    --jq '[.artifacts[] | select((.name | startswith("installers-")) and (.expired | not))] | length')
  [ "$n" -ge 2 ]
}

pick=""
while :; do
  read -r id status conclusion < <(gh api "repos/$repo/actions/workflows/$wf/runs?event=push&branch=main&head_sha=$sha&per_page=1" \
    --jq '.workflow_runs[0] | if . then "\(.id) \(.status) \(.conclusion)" else "none none none" end')
  if [ "$id" = "none" ]; then
    # No build for this exact commit: it only changed docs. Use the last good build if the code is the same.
    read -r last_id last_sha < <(gh api "repos/$repo/actions/workflows/$wf/runs?event=push&branch=main&status=success&per_page=1" \
      --jq '.workflow_runs[0] | if . then "\(.id) \(.head_sha)" else "none none" end')
    if [ "$last_id" != "none" ] && gh api "repos/$repo/compare/$last_sha...$sha" --jq '.files[].filename' | docs_only; then
      pick="$last_id"
      echo "Commit $sha only changes docs since build $last_id ($last_sha)."
    fi
    break
  fi
  if [ "$status" != "completed" ]; then
    if [ "$(date +%s)" -ge "$deadline" ]; then
      echo "Build $id for $sha still not finished after $wait_minutes minutes; building here instead."
      break
    fi
    echo "Waiting for build $id of $sha ($status)..."
    sleep 60
    continue
  fi
  if [ "$conclusion" = "success" ]; then
    pick="$id"
    break
  fi
  if [ "$conclusion" = "cancelled" ]; then
    # Usually replaced by a newer commit on main: follow main to its newest build.
    newest=$(gh api "repos/$repo/actions/workflows/$wf/runs?event=push&branch=main&per_page=1" --jq '.workflow_runs[0].head_sha // ""')
    if [ -n "$newest" ] && [ "$newest" != "$sha" ] \
      && [ "$(gh api "repos/$repo/compare/$sha...$newest" --jq .status)" = "ahead" ]; then
      echo "Build $id of $sha was replaced by a newer commit on main; publishing $newest instead."
      sha="$newest"
      continue
    fi
  fi
  echo "Build $id for $sha ended $conclusion; building here instead."
  sha="$GITHUB_SHA"
  break
done

if [ -n "$pick" ] && ! has_installers "$pick"; then
  echo "Build $pick has no installers left to reuse; building here instead."
  pick=""
  sha="$GITHUB_SHA"
fi
[ -n "$pick" ] && echo "Reusing installers from build $pick ($sha)."
echo "run_id=$pick" >> "$GITHUB_OUTPUT"
echo "sha=$sha" >> "$GITHUB_OUTPUT"
