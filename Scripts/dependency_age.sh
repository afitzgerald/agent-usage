#!/usr/bin/env bash
# Refuses any dependency published less than MIN_AGE_HOURS ago: every crate that Cargo.lock
# adds or changes against BASE_REF, and every `uses:` in the workflows. A compromised release
# is usually caught and yanked within a day or two. Waiting that out costs nothing for a
# dependency you chose to bump anyway.
#
# Only changed crates are checked, because crates.io asks clients to stay near one request a
# second and the lock holds hundreds of crates. A crate that was already in the lock at
# BASE_REF was checked when it arrived. With no BASE_REF to compare against (a first commit),
# every crate is checked, which is slow.
#
# Actions must be pinned to a commit SHA with the version as a trailing comment
# (`uses: actions/checkout@<sha> # v7.0.1`). A tag like `@v7` moves on its own, so it would
# adopt a release the moment it is cut, with no change here for this check to see. An action's
# age is the latest of its commit's date, its annotated tag's date and its GitHub release's
# date. A release date is set by GitHub and cannot be backdated.
#
# Needs `gh` signed in (GH_TOKEN on a runner), `curl`, `jq` and `rg`. An urgent security fix
# that cannot wait goes through with MIN_AGE_HOURS=0, said out loud in the pull request.
set -euo pipefail
cd "$(dirname "$0")/.."

MIN_AGE_HOURS=${MIN_AGE_HOURS:-72}
BASE_REF=${BASE_REF:-origin/main}
LOCK=Cargo.lock
# Your own repositories are exempt: the wait guards against someone else's release being
# compromised, and a release you cut yourself is often the reason for the bump.
OWN_OWNERS=${OWN_OWNERS:-afitzgerald}
failed=0

fail() { echo "::error::$*"; failed=1; }

# "name version" for every crates.io package in a lock file on stdin.
crates() {
    awk '
        /^\[\[package\]\]/ { name=""; version=""; source="" }
        /^name = /    { gsub(/"/, "", $3); name=$3 }
        /^version = / { gsub(/"/, "", $3); version=$3 }
        /^source = /  { source=$3 }
        /^$/ { if (name != "" && source ~ /registry\+https:\/\/github.com\/rust-lang\/crates.io-index/) print name, version }
        END { if (name != "" && source ~ /crates.io-index/) print name, version }
    '
}

crate_age_hours() {
    local name=$1 version=$2 created
    created=$(curl -fsS -A "agent-usage-dependency-age" \
        "https://crates.io/api/v1/crates/$name/$version" | jq -r .version.created_at)
    jq -n --arg t "$created" '(now - ($t | sub("\\.[0-9]+"; "") | sub("\\+00:00$"; "Z") | fromdateiso8601)) / 3600 | floor'
}

if git rev-parse --verify -q "$BASE_REF" >/dev/null; then
    changed=$(comm -13 \
        <(git show "$BASE_REF:$LOCK" 2>/dev/null | crates | sort) \
        <(crates < "$LOCK" | sort))
else
    changed=$(crates < "$LOCK" | sort)
fi

while read -r name version; do
    [ -n "${name:-}" ] || continue
    if ! age=$(crate_age_hours "$name" "$version" 2>/dev/null); then
        fail "$LOCK: could not date $name $version"
    elif [ "$age" -lt "$MIN_AGE_HOURS" ]; then
        fail "$LOCK: $name $version was published ${age}h ago; wait until it is ${MIN_AGE_HOURS}h old"
    else
        echo "ok  $LOCK: $name $version (${age}h)"
    fi
    sleep 1
done <<<"$changed"

# Prints the hours since <owner/repo>@<sha> was published, checking <tag> points at it.
action_age_hours() {
    local repo=$1 sha=$2 tag=$3 dates ref
    dates=$(gh api "repos/$repo/commits/$sha" --jq .commit.committer.date)
    if [ -n "$tag" ]; then
        ref=$(gh api "repos/$repo/git/ref/tags/$tag" --jq '[.object.type, .object.sha] | @tsv')
        if [ "${ref%%$'\t'*}" = tag ]; then
            ref=$(gh api "repos/$repo/git/tags/${ref#*$'\t'}" \
                --jq '"commit\t\(.object.sha)\n\(.tagger.date)"')
            dates+=$'\n'$(tail -1 <<<"$ref")
            ref=$(head -1 <<<"$ref")
        fi
        [ "${ref#*$'\t'}" = "$sha" ] || { echo "tag $tag is ${ref#*$'\t'}, not $sha" >&2; return 1; }
        dates+=$'\n'$(gh api "repos/$repo/releases/tags/$tag" --jq .published_at 2>/dev/null || true)
    fi
    jq -Rn '[inputs | select(test("^[0-9]{4}-")) | fromdateiso8601] | (now - max) / 3600 | floor' <<<"$dates"
}

while IFS=$'\t' read -r file uses tag; do
    case $uses in ./*) continue ;; esac
    action=${uses%@*} sha=${uses##*@}
    if ! [[ $sha =~ ^[0-9a-f]{40}$ ]]; then
        fail "$file: $uses is not pinned to a commit SHA"
        continue
    fi
    repo=$(cut -d/ -f1-2 <<<"$action")
    if [[ " $OWN_OWNERS " == *" ${repo%%/*} "* ]]; then
        echo "own $file: $repo ${tag:-$sha} (exempt)"
    elif ! age=$(action_age_hours "$repo" "$sha" "$tag"); then
        fail "$file: could not date $repo@$sha"
    elif [ "$age" -lt "$MIN_AGE_HOURS" ]; then
        fail "$file: $repo ${tag:-$sha} was published ${age}h ago; wait until it is ${MIN_AGE_HOURS}h old"
    else
        echo "ok  $file: $repo ${tag:-$sha} (${age}h)"
    fi
done < <(rg --no-heading -o -r $'$1\t$2' 'uses:\s*(\S+)(?:\s*#\s*(\S+))?' .github/workflows/ \
    | sed -E 's/:/\t/')

exit "$failed"
