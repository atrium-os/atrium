#!/bin/sh
# Put a branch's work on main as one commit, and refuse rather than undo
# anything of main's.
#
#   sh scripts/land-on-main.sh MESSAGE-FILE PATH...
#
# The checked-out branch must already hold origin's newest main (merge it
# first). Every file in which the branch differs from that main must lie
# under one of the PATHs given (a file, or a directory with or without a
# trailing slash) and must be a file that a commit of the branch's own
# changed, not only a merge; any other difference is main's own work about
# to be lost, and the script stops; so does a conflict marker left in a file. A listed file still needs your eye
# where main changed it too: a merge resolved the wrong way there passes. DRY=1 does everything but the push.
set -eu

die() {
    echo "land-on-main: $*" >&2
    exit 1
}

[ $# -ge 2 ] || die "usage: land-on-main.sh MESSAGE-FILE PATH..."
message=$1
shift
[ -s "$message" ] || die "no commit message in $message"
for path in "$@"; do
    case ${path%/} in
    "" | . | ./* | /* | ..* | */..*) die "'$path' is not a path inside the repository's top" ;;
    esac
done

top=$(git rev-parse --show-toplevel)
cd "$top"
git_dir=$(git rev-parse --git-dir)
for state in MERGE_HEAD CHERRY_PICK_HEAD REVERT_HEAD rebase-merge rebase-apply; do
    [ ! -e "$git_dir/$state" ] || die "unfinished $state: finish or abort it first"
done
[ -z "$(git ls-files --unmerged)" ] || die "unmerged files in the index"
[ -z "$(git status --porcelain --untracked-files=no)" ] || die "uncommitted changes: commit them first"

git fetch --quiet origin main
main=$(git rev-parse --verify FETCH_HEAD)
head=$(git rev-parse --verify HEAD)
git merge-base --is-ancestor "$main" "$head" ||
    die "HEAD does not hold main at $(git rev-parse --short "$main"): merge it, then run this again"

changed=$(git diff --name-only --no-renames "$main" "$head")
[ -n "$changed" ] || die "nothing differs from main"
own=$(git log --no-merges --name-only --no-renames --format= "$main..$head" | sort -u)
strangers=$(
    printf '%s\n' "$changed" | while IFS= read -r file; do
        printf '%s\n' "$own" | grep -Fqx -- "$file" || {
            printf '%s (changed only by a merge)\n' "$file"
            continue
        }
        mine=0
        for path in "$@"; do
            path=${path%/}
            case $file in
            "$path" | "$path"/*) mine=1 ;;
            esac
        done
        [ "$mine" -eq 1 ] || printf '%s\n' "$file"
    done
)
if [ -n "$strangers" ]; then
    printf '%s\n' "$strangers" | sed 's/^/  not in your list: /' >&2
    die "these differ from main at $(git rev-parse --short "$main"); name them or find out why"
fi

# A merge committed before its conflicts were settled is a clean tree to git.
# Only lines the branch adds are judged, so a file that shows such lines on
# purpose is no obstacle once it is on main.
marked=$(git diff --no-renames --no-ext-diff --no-color -U0 "$main" "$head" | awk '
    /^\+\+\+ / { file = substr($0, 7) }
    /^\+(<<<<<<<|>>>>>>>)( |$)/ { print file }' | sort -u)
if [ -n "$marked" ]; then
    printf '%s\n' "$marked" | sed 's/^/  conflict markers in: /' >&2
    die "settle these conflicts first"
fi

git diff --stat "$main" "$head"
commit=$(git commit-tree "$head^{tree}" -p "$main" -F "$message")
# The tree that goes up is the one that was just compared.
[ "$(git rev-parse "$commit^{tree}")" = "$(git rev-parse "$head^{tree}")" ] || die "the commit's tree is not HEAD's"
if [ "${DRY:-0}" = 1 ]; then
    echo "land-on-main: DRY=1, would push $(git rev-parse --short "$commit") onto main $(git rev-parse --short "$main")"
    exit 0
fi
# A main that moved meanwhile makes this push a non-fast-forward, which
# origin refuses.
git push origin "$commit:refs/heads/main"
echo "land-on-main: main is $(git rev-parse --short "$commit")"
