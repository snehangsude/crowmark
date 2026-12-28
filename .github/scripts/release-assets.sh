#!/usr/bin/env bash
# Attach archives to the GitHub release for TAG, creating the release if it
# doesn't exist yet, then rewrite its SHA256SUMS so it covers every
# crowmark-* archive attached (the ones given here and any already there).
# Safe to run again for the same tag: archives of the same name are replaced.
#
#   .github/scripts/release-assets.sh TAG ARCHIVE...
#
# Needs gh, sha256sum, GH_TOKEN and GITHUB_REPOSITORY. Used by release.yml.
set -euo pipefail

tag=${1:?usage: release-assets.sh TAG ARCHIVE...}
shift
[ $# -gt 0 ] || { echo "release-assets.sh: no archives given" >&2; exit 2; }
repo=${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is not set}
for f in "$@"; do
    case "$(basename "$f")" in
        crowmark-"$tag"-*.tar.gz | crowmark-"$tag"-*.zip) [ -f "$f" ] || { echo "no such file: $f" >&2; exit 2; } ;;
        *) echo "release-assets.sh: not a crowmark-$tag-* archive: $f" >&2; exit 2 ;;
    esac
done

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/all"

if gh release view "$tag" --repo "$repo" --json assets --jq '.assets[].name' >"$work/names" 2>"$work/err"; then
    exists=1
    # Keep what the release already has (other platforms, e.g. a macOS
    # archive from an earlier run) so SHA256SUMS still covers it.
    if grep -q '^crowmark-' "$work/names"; then
        gh release download "$tag" --repo "$repo" --dir "$work/all" --pattern 'crowmark-*'
    fi
elif grep -qi 'not found' "$work/err"; then
    exists=0
else
    cat "$work/err" >&2
    exit 1
fi

# This run's archives win over older copies of the same name.
cp -f "$@" "$work/all/"
(cd "$work/all" && sha256sum crowmark-* >SHA256SUMS)
echo "SHA256SUMS for $tag:"
cat "$work/all/SHA256SUMS"

if [ "$exists" = 1 ]; then
    echo "Release $tag exists: updating its assets"
    # Archives first, then the sums: a download in between finds the new
    # archive not yet listed and refuses it, rather than trusting old sums.
    gh release upload "$tag" "$@" --repo "$repo" --clobber
    gh release upload "$tag" "$work/all/SHA256SUMS" --repo "$repo" --clobber
else
    echo "Creating release $tag"
    gh release create "$tag" "$work/all"/crowmark-* "$work/all/SHA256SUMS" \
        --repo "$repo" --title "$tag" --generate-notes --verify-tag
fi

if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    {
        echo "### Release $tag"
        echo
        echo "Attached archives:"
        echo
        sed 's/^[0-9a-f]*  /- /' "$work/all/SHA256SUMS"
        if ! grep -q -- '-apple-darwin\.tar\.gz$' "$work/all/SHA256SUMS"; then
            echo
            echo "The macOS archive isn't attached yet. The **macOS archive** job adds it once the"
            echo "\`aarch64-apple-darwin\` build finishes. If that build was cancelled or timed out"
            echo "(no macOS runner was free), use **Re-run failed jobs** on this run."
        fi
    } >>"$GITHUB_STEP_SUMMARY"
fi
