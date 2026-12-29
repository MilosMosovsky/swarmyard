#!/bin/sh
# Says whether the version in Cargo.toml still has to be published. For the
# release workflows: writes `version` and `due` to $GITHUB_OUTPUT.
set -eu

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
if [ "$GITHUB_REF_TYPE" = tag ]; then
  [ "$GITHUB_REF_NAME" = "v$version" ] || { echo "the tag is not v$version"; exit 1; }
  git merge-base --is-ancestor HEAD origin/main || { echo "the tag is not on main"; exit 1; }
fi
found=$(curl -sS -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $GH_TOKEN" \
  "$GITHUB_API_URL/repos/$GITHUB_REPOSITORY/releases/tags/v$version")
# A trial builds whatever the version is.
case "$GITHUB_EVENT_NAME $found" in
  workflow_dispatch*|*404) due=true ;;
  *200) due=false ;;
  *) echo "GitHub answered $found"; exit 1 ;;
esac
echo "v$version: due=$due"
echo "version=$version" >> "$GITHUB_OUTPUT"
echo "due=$due" >> "$GITHUB_OUTPUT"
