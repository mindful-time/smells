#!/bin/sh
set -eu

if [ "$#" -lt 1 ] || [ "$#" -gt 2 ]; then
    printf 'usage: verify-registry-release.sh vMAJOR.MINOR.PATCH[-(alpha|beta|rc).N] [SOURCE_RUN_ID]\n' >&2
    exit 2
fi

release_tag=$1
source_run_id=${2:-}

printf '%s\n' "$release_tag" \
    | grep -Eq '^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-(alpha|beta|rc)\.[1-9][0-9]*)?$'

version=${release_tag#v}
pypi_version=$(printf '%s\n' "$version" \
    | sed -E 's/-alpha\./a/; s/-beta\./b/; s/-rc\./rc/')
case "$version" in
    *-*)
        is_prerelease=true
        is_patch_hotfix_eligible=false
        ;;
    *.*.0)
        is_prerelease=false
        is_patch_hotfix_eligible=false
        ;;
    *)
        is_prerelease=false
        is_patch_hotfix_eligible=true
        ;;
esac

if [ "$GITHUB_REF" != refs/heads/main ]; then
    test "$is_patch_hotfix_eligible" = true
    test "$GITHUB_REF" = "refs/heads/release/$release_tag"
fi

release=$(gh release view "$release_tag" \
    --json isDraft,isImmutable,isPrerelease,tagName,targetCommitish)
test "$(printf '%s' "$release" | jq -r .tagName)" = "$release_tag"
test "$(printf '%s' "$release" | jq -r .isDraft)" = false
test "$(printf '%s' "$release" | jq -r .isImmutable)" = true
test "$(printf '%s' "$release" | jq -r .isPrerelease)" = "$is_prerelease"

release_commit=$(printf '%s' "$release" | jq -r .targetCommitish)
git cat-file -e "$release_commit^{commit}"
test "$(git rev-list -n 1 "$release_tag")" = "$release_commit"

source_head_branch=${GITHUB_REF#refs/heads/}
if [ -z "$source_run_id" ]; then
    ./scripts/verify-release-actor.sh \
        "$GITHUB_REPOSITORY_OWNER" \
        "$GITHUB_ACTOR" \
        "$GITHUB_TRIGGERING_ACTOR" >/dev/null
else
    printf '%s\n' "$source_run_id" | grep -Eq '^[1-9][0-9]*$'
    test "$GITHUB_EVENT_NAME" = workflow_dispatch
    source_run=$(gh api \
        "repos/$GITHUB_REPOSITORY/actions/runs/$source_run_id")
    printf '%s' "$source_run" | jq -e \
        --arg commit "$release_commit" \
        --arg owner "$GITHUB_REPOSITORY_OWNER" \
        --arg repository "$GITHUB_REPOSITORY" \
        --arg tag "$release_tag" \
        --arg patch_ok "$is_patch_hotfix_eligible" \
        --argjson run_id "$source_run_id" \
        '.id == $run_id and
         .name == "Release" and
         .path == ".github/workflows/release.yml" and
         .event == "workflow_dispatch" and
         .status == "in_progress" and
         (.head_branch == "main" or
          ($patch_ok == "true" and .head_branch == ("release/" + $tag))) and
         .head_sha == $commit and
         .head_repository.full_name == $repository and
         .actor.login == $owner and
         .triggering_actor.login == $owner' >/dev/null
    source_head_branch=$(printf '%s' "$source_run" | jq -r .head_branch)
fi

if [ "$source_head_branch" = "release/$release_tag" ]; then
    test "$is_patch_hotfix_eligible" = true
    if [ "$GITHUB_REF" = "refs/heads/release/$release_tag" ]; then
        git merge-base --is-ancestor "$release_commit" HEAD
    elif git show-ref --verify --quiet "refs/remotes/origin/release/$release_tag"; then
        git merge-base --is-ancestor "$release_commit" "refs/remotes/origin/release/$release_tag"
    else
        git merge-base --is-ancestor "$release_commit" "refs/heads/release/$release_tag"
    fi
else
    git merge-base --is-ancestor "$release_commit" HEAD
fi

manifest_version=$(git show "$release_commit:Cargo.toml" \
    | sed -n '/^\[package\]/,/^\[/ s/^version = "\([^"]*\)"/\1/p')
test "$manifest_version" = "$version"

printf 'commit=%s\n' "$release_commit"
printf 'version=%s\n' "$version"
printf 'pypi_version=%s\n' "$pypi_version"
printf 'is_prerelease=%s\n' "$is_prerelease"
