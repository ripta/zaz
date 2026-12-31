#!/usr/bin/env bash
#
# Publishes a GitHub release for a tag, as the GitHub App that APP_ID names. The tag's own message
# becomes the release notes. Cloud Build runs this on tag builds.
#
# Every request names itself and its HTTP status when it fails. A failure must never read as an
# answer, such as a tag that is not on main.
#
# Failed requests are retried, whatever the status. A rerun of the whole build takes far longer than
# a few attempts do.

set -euo pipefail

if [ "$#" -lt 3 ]; then
  echo "usage: publish-release.sh TAG COMMIT FILE..." >&2
  exit 2
fi

tag="$1"
commit="$2"
shift 2

: "${APP_ID:?}" "${PROJECT_ID:?}"

repo=space-armada/zaz

# Tests point these at a fake server.
github="${GITHUB_API:-https://api.github.com}"
metadata="${METADATA_API:-http://metadata.google.internal}"
secrets="${SECRETS_API:-https://secretmanager.googleapis.com}"
retry_delay="${RETRY_DELAY:-5}"

attempts=5

log() {
  echo "publish-release: $1" >&2
}

b64url() {
  openssl base64 -A | tr '+/' '-_' | tr -d '='
}

# Prints the value at a dotted path in the JSON on stdin. Perl is in both the release image and the
# image that runs the tests, and jq is not.
field() {
  perl -MJSON::PP -0777 -e '
    my $value = decode_json(<STDIN>);
    $value = ref $value eq "HASH" ? $value->{$_} : undef for split /\./, $ARGV[0];
    exit 1 unless defined $value && !ref $value;
    binmode STDOUT, ":utf8";
    print $value;
  ' "$1" 2>/dev/null
}

# request METHOD URL HEADER prints the body of a successful answer.
request() {
  local attempt response status message

  for ((attempt = 1; attempt <= attempts; attempt++)); do
    if response="$(curl -sS --max-time 30 -X "$1" -H "$3" -H 'Accept: application/json' \
      -w '\n%{http_code}' "$2")"; then
      status="HTTP ${response##*$'\n'}"
    else
      status="no complete answer"
    fi

    if [[ "$status" == "HTTP 2"* ]]; then
      printf '%s' "${response%$'\n'*}"
      return
    fi

    # GitHub and Google put the reason in different places. Nothing else in the body is printed.
    message="$(field message <<<"${response%$'\n'*}" || field error.message <<<"${response%$'\n'*}" || true)"
    log "$1 $2 failed, attempt $attempt of $attempts: $status${message:+, $message}"

    if ((attempt < attempts)); then
      sleep "$retry_delay"
    fi
  done

  return 1
}

# fetch FIELD METHOD URL HEADER prints one field of a successful answer.
fetch() {
  local body
  body="$(request "$2" "$3" "$4")" || return

  field "$1" <<<"$body" || {
    log "$2 $3 succeeded, but its answer has no $1"
    return 1
  }
}

# Read here rather than through Cloud Build's availableSecrets, so that only the tag trigger's account
# needs the key.
google_token="$(fetch access_token GET \
  "$metadata/computeMetadata/v1/instance/service-accounts/default/token" 'Metadata-Flavor: Google')"
app_key="$(fetch payload.data GET \
  "$secrets/v1/projects/$PROJECT_ID/secrets/beermaid-app-key/versions/latest:access" \
  "Authorization: Bearer $google_token" | base64 -d)"

now="$(date +%s)"
unsigned="$(printf '{"alg":"RS256","typ":"JWT"}' | b64url)"
unsigned+=".$(printf '{"iat":%d,"exp":%d,"iss":"%s"}' "$((now - 60))" "$((now + 540))" "$APP_ID" | b64url)"
signature="$(printf '%s' "$unsigned" | openssl dgst -sha256 -sign <(printf '%s\n' "$app_key") | b64url)"
jwt="$unsigned.$signature"

installation="$(fetch id GET "$github/repos/$repo/installation" "Authorization: Bearer $jwt")"
GH_TOKEN="$(fetch token POST "$github/app/installations/$installation/access_tokens" "Authorization: Bearer $jwt")"
export GH_TOKEN
auth="Authorization: Bearer $GH_TOKEN"

# Tag builds skip `make ci`, so the tagged commit must be one that main already has.
standing="$(fetch status GET "$github/repos/$repo/compare/main...$commit" "$auth")"
if [ "$standing" != identical ] && [ "$standing" != behind ]; then
  log "$tag is not on main, since GitHub says $commit is $standing; not releasing"
  exit 1
fi

# gh rejects --notes-from-tag with --repo, so fetch the tag annotation via the API.
tag_object="$(fetch object.sha GET "$github/repos/$repo/git/ref/tags/$tag" "$auth")"
notes="$(fetch message GET "$github/repos/$repo/git/tags/$tag_object" "$auth")"

gh release create "$tag" --repo "$repo" --verify-tag --notes "$notes" "$@"
