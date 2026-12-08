#!/usr/bin/env bash
set -euo pipefail

fail() {
  printf '%s\n' "$*" >&2
  exit 1
}

usage() {
  printf 'Usage: %s [--build-only|--push-only|--build-and-push|--verify-only] [--version TAG] [BUILD_ENV] [MIRROR_DOMAIN]\n' "$0"
  printf '       %s --default-image-name [BUILD_ENV]\n' "$0"
  printf 'Set BUILD_VERSION or pass --version. Use - to skip env files and an empty mirror to disable it.\n'
}

requested_mode=
requested_version=
positional=()
while (( $# )); do
  case $1 in
    --build-only|--push-only|--build-and-push|--verify-only|--default-image-name)
      requested_mode=${1#--} ;;
    --version)
      [[ -n ${2:-} && $2 != -* ]] || fail '--version requires a release tag'
      requested_version=$2
      shift ;;
    --version=*)
      requested_version=${1#*=}
      [[ -n $requested_version ]] || fail '--version requires a release tag' ;;
    -h|--help) usage; exit 0 ;;
    --) shift; positional+=("$@"); break ;;
    -?*) usage >&2; exit 2 ;;
    *) positional+=("$1") ;;
  esac
  shift
done
(( ${#positional[@]} <= 2 )) || { usage >&2; exit 2; }

# Values supplied by the caller override values in a trusted release env file.
declare -A overrides=()
for key in BUILD_APP_NAME BUILD_VERSION BUILD_MODE BUILD_REGISTRY BUILD_USERNAME \
  BUILDER_BIN BUILD_BUILDER BUILD_CONTEXT BUILD_DOCKERFILE MIRROR_DOMAIN BUILD_DOMAIN \
  PUSH_TAGS BUILD_CI_RUN_ID PACKAGE_FILE VERSION_PREFIX HASH_LENGTH LATEST_TAG \
  DEFAULT_APP_NAME DEFAULT_MODE DEFAULT_REGISTRY DEFAULT_USERNAME DEFAULT_BUILDER \
  DEFAULT_CONTEXT DEFAULT_DOCKERFILE DEFAULT_MIRROR_DOMAIN DEFAULT_PUSH_TAGS \
  TAG_PATTERN STABLE_VERSION_PATTERN OCI_LABEL_PREFIX OCI_DATE_FORMAT INSPECT_FORMAT; do
  if [[ -v $key ]]; then overrides[$key]=${!key}; fi
done

caller_dir=$PWD
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
load_env() {
  [[ -f $1 && -r $1 ]] || fail "Build env file is missing or unreadable: $1"
  # shellcheck disable=SC1090
  source "$1"
}

config_file=${positional[0]:-${BUILD_ENV:-}}
if [[ -z $config_file ]]; then
  default_env=${DEFAULT_BUILD_ENV:-.env}
  [[ $default_env == /* ]] || default_env="$PWD/$default_env"
  legacy_env=$PWD/local-only/.build.env
  if [[ -e $legacy_env && ! $legacy_env -ef $default_env ]]; then load_env "$legacy_env"; fi
  if [[ -e $default_env ]]; then load_env "$default_env"; fi
elif [[ $config_file != - ]]; then
  [[ $config_file == /* ]] || config_file="$caller_dir/$config_file"
  load_env "$config_file"
fi
for key in "${!overrides[@]}"; do printf -v "$key" '%s' "${overrides[$key]}"; done
export -n MIRROR_DOMAIN BUILD_DOMAIN

app_name=${BUILD_APP_NAME:-${DEFAULT_APP_NAME:-reolink-bridge}}
if [[ $requested_mode == default-image-name ]]; then
  printf '%s\n' "$app_name"
  exit 0
fi
mode=${requested_mode:-${BUILD_MODE:-${DEFAULT_MODE:-build-only}}}
builder=${BUILDER_BIN:-${BUILD_BUILDER:-${DEFAULT_BUILDER:-podman}}}
registry=${BUILD_REGISTRY:-${DEFAULT_REGISTRY:-docker.io}}
username=${BUILD_USERNAME:-${DEFAULT_USERNAME:-}}
mirror=${positional[1]-${MIRROR_DOMAIN-${BUILD_DOMAIN-${DEFAULT_MIRROR_DOMAIN-}}}}
push_tags=${PUSH_TAGS-${DEFAULT_PUSH_TAGS-}}
context=${BUILD_CONTEXT:-${DEFAULT_CONTEXT:-.}}
dockerfile=${BUILD_DOCKERFILE:-${DEFAULT_DOCKERFILE:-dockerfiles/reolink-bridge.Dockerfile}}
[[ $dockerfile == /* ]] || dockerfile="$context/$dockerfile"
build_version=${requested_version:-${BUILD_VERSION:-}}
version_prefix=${VERSION_PREFIX-v}
hash_length=${HASH_LENGTH:-12}
latest_tag=${LATEST_TAG:-latest}
tag_pattern=${TAG_PATTERN:-'^[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}$'}
stable_pattern=${STABLE_VERSION_PATTERN:-'^[0-9]+\.[0-9]+\.[0-9]+$'}
label_prefix=${OCI_LABEL_PREFIX:-org.opencontainers.image}
inspect_format=${INSPECT_FORMAT:-}
if [[ -z $inspect_format ]]; then
  inspect_format="{{.Id}} {{index .Config.Labels \"$label_prefix.revision\"}} {{index .Config.Labels \"$label_prefix.version\"}}"
fi

case $mode in
  build-only|verify-only) ;;
  push-only|build-and-push) [[ -n $username ]] || fail 'Publishing requires BUILD_USERNAME.' ;;
  *) fail "Unknown build mode: $mode" ;;
esac
[[ -n $build_version ]] || fail 'Set BUILD_VERSION or pass --version TAG.'
[[ $build_version != "$latest_tag" && $build_version =~ $tag_pattern ]] || fail "Invalid release version: $build_version"
[[ $hash_length =~ ^[1-9][0-9]*$ ]] || fail 'HASH_LENGTH must be a positive integer.'
command -v "$builder" >/dev/null || fail "Build command not found: $builder"

package_file=${PACKAGE_FILE:-Cargo.toml}
version=$(cargo metadata --locked --no-deps --format-version 1 --manifest-path "$package_file" |
  jq -er '.packages[] | select(.name == "reolink-bridge") | .version | strings | select(length > 0)')
[[ ${build_version#"$version_prefix"} == "$version" ]] || fail "$package_file reports $version, expected $build_version"

git_sha=$(git rev-parse --verify HEAD)
release_ref="refs/tags/$build_version"
if git show-ref --verify --quiet "$release_ref"; then
  tag_sha=$(git rev-parse --verify "$release_ref^{commit}")
  [[ $tag_sha == "$git_sha" ]] || fail "Release tag $build_version points to a different commit"
fi
build_hash=$(git rev-parse --short="$hash_length" "$git_sha")
commit_tag="$build_version-$build_hash"
[[ $commit_tag =~ $tag_pattern ]] || fail "Invalid commit tag: $commit_tag"
read -r -a custom_tags <<< "$push_tags"
for tag in "${custom_tags[@]}"; do
  [[ $tag =~ $tag_pattern ]] || fail "Invalid push tag: $tag"
  if [[ $mode == push-only || $mode == build-and-push ]]; then
    [[ $tag != "$latest_tag" || ${build_version#"$version_prefix"} =~ $stable_pattern ]] ||
      fail "Publishing $latest_tag requires a stable release version"
  fi
done
tags=("$commit_tag" "$build_version" "${custom_tags[@]}")

image="$app_name:$commit_tag"
if [[ $mode == build-only || $mode == build-and-push ]]; then
  build_date=$(date -u "${OCI_DATE_FORMAT:-+%Y-%m-%dT%H:%M:%SZ}")
  git_status=$(git status --porcelain)
  git_dirty=false
  if [[ -n $git_status ]]; then git_dirty=true; fi
  "$builder" build -f "$dockerfile" \
    --build-arg "BUILD_HASH=$build_hash" \
    --build-arg "BUILD_VERSION=$build_version" \
    --build-arg "BUILD_DATE=$build_date" \
    --build-arg "GIT_SHA=$git_sha" \
    --build-arg "GIT_DIRTY=$git_dirty" \
    --build-arg "CI_RUN_ID=${BUILD_CI_RUN_ID:-${CI_RUN_ID:-local}}" \
    --label "$label_prefix.title=$app_name" \
    --label "$label_prefix.revision=$git_sha" \
    --label "$label_prefix.version=$build_version" \
    --label "$label_prefix.created=$build_date" \
    -t "$image" "$context"
fi

# Pin all destination tags to the same verified image ID.
metadata=$("$builder" image inspect --format "$inspect_format" "$image")
read -r image_id image_revision image_version <<< "$metadata"
[[ -n $image_id && $image_revision == "$git_sha" && $image_version == "$build_version" ]] ||
  fail "The local image $image does not match revision $git_sha and version $build_version"
case $mode in
  build-only) printf 'Built %s (%s)\n' "$image" "$image_id"; exit 0 ;;
  verify-only) printf 'Verified %s (%s)\n' "$image" "$image_id"; exit 0 ;;
esac

primary="$registry/$username/$app_name"
destinations=("$primary")
if [[ -n $mirror && $mirror != "$registry" ]]; then
  destinations+=("$mirror/$username/$app_name")
fi

publish_status=0
published=()
record_publish_failure() {
  printf '%s (exit %d)\n' "$2" "$1" >&2
  if (( publish_status == 0 )); then publish_status=$1; fi
}

for destination in "${destinations[@]}"; do
  for tag in "${tags[@]}"; do
    ref="$destination:$tag"
    "$builder" tag "$image_id" "$ref" || {
      record_publish_failure "$?" "Failed to tag $ref"
      continue
    }
    if "$builder" push "$ref"; then
      published+=("$ref")
    else
      record_publish_failure "$?" "Failed to push $ref"
    fi
    if [[ $destination != "$primary" ]]; then
      "$builder" image rm "$ref" >/dev/null || record_publish_failure "$?" "Failed to remove temporary mirror tag $ref"
    fi
  done
done

if (( ${#published[@]} )); then
  printf '\nPublished image tags\n'
  printf '  %s\n' "${published[@]}"
else
  printf '\nNo image tags were published.\n'
fi
exit "$publish_status"
