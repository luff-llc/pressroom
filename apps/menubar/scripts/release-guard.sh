# The rules every Pressroom release follows, sourced by release.sh (and by tests/release_guard.rs).
# 7 December 2026: two sessions released 0.3.7 at once, and the one that published first had
# built from a main that no longer held the fix the release was for. So a release:
#   1. takes the floor hold `pressroom:release` (one release at a time, whoever starts it);
#   2. starts only from a clean checkout at origin/main, for a version whose tag does not exist;
#   3. just before publishing, refuses if origin/main has moved past the commit it built or the
#      tag has appeared, then pushes the tag (a push origin refuses if the tag exists) and
#      publishes the GitHub release on that tag. A commit that lands on main in the seconds
#      between that last look and the tag push is simply after the release, as one a minute
#      later would be: the release is main as it was when last checked, never an older build;
#   4. frees the hold however it ends (a killed run's hold lapses after its hours).
# Each run is its own floor session, so two runs started from one agent session still exclude
# each other, and a failing run never frees another's hold. Callers do not hold
# `pressroom:release` themselves: the script's own hold would then refuse.
# Tools come from PATH, or from GALLEY and GH for a harness whose PATH lacks them.

release_hold=pressroom:release

release_refuse() {
    echo "release.sh: $*" >&2
    exit 75
}

release_tag_exists() {
    git -C "$release_root" rev-parse -q --verify "refs/tags/v$1" >/dev/null 2>&1 && return 0
    remote=$(git -C "$release_root" ls-remote --tags origin "refs/tags/v$1") || release_refuse "cannot read origin's tags"
    [ -n "$remote" ]
}

# origin's main as origin says it now (ls-remote: nothing else in the checkout can change the answer).
release_main() {
    refs=$(git -C "$release_root" ls-remote origin refs/heads/main) || release_refuse "cannot read origin main"
    tip=$(printf '%s\n' "$refs" | awk '$2 == "refs/heads/main" { print $1 }')
    [ -n "$tip" ] || release_refuse "origin has no main"
    echo "$tip"
}

release_take_hold() {
    GALLEY_SESSION=$release_session "$galley_cmd" hold "$release_hold" --hours 6 --why "release $1" 2>&1
}

# release_start ROOT VERSION: take the hold and check where the build starts. Sets release_commit.
release_start() {
    release_root=$1
    galley_cmd=${GALLEY:-galley}
    command -v "$galley_cmd" >/dev/null 2>&1 || release_refuse "galley is not on PATH (set GALLEY): a release needs the floor hold"
    release_session="release-$(hostname | cut -d. -f1)-$$-$(date +%s)-$(od -An -N4 -tx4 /dev/urandom | tr -d ' ')"
    trap release_end EXIT
    trap 'exit 130' INT TERM HUP
    # Set before asking and never cleared, so a signal anywhere between the floor recording the hold
    # and the answer still frees it; freeing a hold this session does not have only fails.
    release_holding=1
    held=0
    out=$(release_take_hold "$2") || held=$?
    if [ "$held" -ne 0 ]; then
        echo "$out" >&2
        release_refuse "the floor hold $release_hold was not taken (another release runs, or the floor cannot be reached)"
    fi
    release_confirmed=1
    [ -z "$(git -C "$release_root" status --porcelain --untracked-files=no)" ] || release_refuse "the checkout has uncommitted changes"
    release_commit=$(git -C "$release_root" rev-parse HEAD)
    main=$(release_main)
    [ "$release_commit" = "$main" ] || release_refuse "HEAD $release_commit is not origin/main $main"
    ! release_tag_exists "$2" || release_refuse "tag v$2 already exists"
}

# release_publish VERSION FILE...: re-check main and the tag, push the tag, publish the release.
release_publish() {
    version=$1
    shift
    gh_cmd=${GH:-gh}
    # Still ours? The hold lapses after its hours; one that lapsed during a long build may be
    # another release's now. Asking again succeeds only for the session that holds it, and renews
    # it, so the checks below are made while holding it.
    out=$(release_take_hold "$version") || { echo "$out" >&2; release_refuse "the floor hold $release_hold is no longer this run's"; }
    main=$(release_main)
    [ "$release_commit" = "$main" ] || release_refuse "origin/main moved to $main while $release_commit was built; release again from main"
    ! release_tag_exists "$version" || release_refuse "tag v$version appeared while it was built"
    git -C "$release_root" push -q origin "$release_commit:refs/tags/v$version" || release_refuse "origin refused tag v$version"
    notes=${RELEASE_NOTES:-}
    if [ -n "$notes" ]; then
        "$gh_cmd" release create "v$version" --verify-tag --title "Pressroom $version" --notes-file "$notes" "$@"
    else
        "$gh_cmd" release create "v$version" --verify-tag --title "Pressroom $version" --generate-notes "$@"
    fi
}

release_end() {
    if [ "${release_holding:-0}" = 1 ]; then
        release_holding=0
        GALLEY_SESSION=$release_session "$galley_cmd" release "$release_hold" >/dev/null 2>&1 && return 0
        # A run that never got the hold has nothing to free; one that did tries once more.
        [ "${release_confirmed:-0}" = 1 ] || return 0
        sleep 5
        GALLEY_SESSION=$release_session "$galley_cmd" release "$release_hold" >/dev/null 2>&1 ||
            echo "release.sh: could not free $release_hold; it lapses by itself" >&2
    fi
}
