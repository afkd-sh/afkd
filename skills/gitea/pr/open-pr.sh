#!/usr/bin/env sh
# open-pr.sh — push the current branch and open a Gitea pull request (ADR-0017 §7, ADR-0031).
#
# The bundled Gitea PR-creation skill's helper (ADR-0031 Capability 2): it pushes
# the branch the run committed on and opens a pull request linking back to the
# originating issue. The agent calls it through SKILL.md with the PR title as the
# sole argument; on a push or create failure it exits non-zero so the agent
# surfaces the failure rather than retrying blindly.
#
# It reads the credentials, repo, and originating issue FROM THE ENVIRONMENT — the
# env the afkd gitea trigger already merges into the worker child
# (src/common.rs: GITEA_TOKEN / GITEA_BASE_URL / GITEA_REPO /
# GITEA_ISSUE_NUMBER, and AFKD_SCRATCH_DIR holding the per-run scratch dir; the
# issue number is also written to <scratch>/issue/number). It does NOT read its own
# path from the env (CLAUDE_PLUGIN_ROOT is not exported into Bash-tool subprocesses
# — ADR-0017 Revision §5); SKILL.md passes the path on the command line, so this
# helper owns only the push + API mechanics.

set -eu

# --- The title: the single argument. ---
if [ "$#" -lt 1 ] || [ -z "${1:-}" ]; then
	echo "open-pr.sh: a PR title is required (pass it as the only argument)" >&2
	exit 2
fi
title="$1"

# --- Credentials + repo: required, from the inherited environment. ---
token="${GITEA_TOKEN:-}"
base_url="${GITEA_BASE_URL:-}"
repo="${GITEA_REPO:-}"
if [ -z "$token" ] || [ -z "$base_url" ] || [ -z "$repo" ]; then
	echo "open-pr.sh: GITEA_TOKEN, GITEA_BASE_URL and GITEA_REPO must be set in the environment" >&2
	exit 1
fi

# --- jq builds the JSON body honestly (the title/body are arbitrary text). ---
if ! command -v jq >/dev/null 2>&1; then
	echo "open-pr.sh: jq is required to build the PR body (install jq)" >&2
	exit 1
fi

# --- The branches: the current branch is the head; the base defaults to main. ---
head="$(git rev-parse --abbrev-ref HEAD)"
if [ -z "$head" ] || [ "$head" = "HEAD" ]; then
	echo "open-pr.sh: cannot open a PR from a detached HEAD (check out a branch first)" >&2
	exit 1
fi
base="${GITEA_PR_BASE:-main}"

# --- Push the branch over HTTPS with token auth. ---
# The token rides the push URL; --quiet keeps it off the normal output, and the
# URL is not echoed, so the token is not surfaced.
host="${base_url#http://}"
host="${host#https://}"
scheme="https"
case "$base_url" in
	http://*) scheme="http" ;;
esac
push_url="${scheme}://${token}@${host}/${repo}.git"
if ! git push --quiet "$push_url" "HEAD:${head}"; then
	echo "open-pr.sh: failed to push branch ${head}" >&2
	exit 1
fi

# --- The originating issue: GITEA_ISSUE_NUMBER, else <scratch>/issue/number. ---
issue="${GITEA_ISSUE_NUMBER:-}"
if [ -z "$issue" ] && [ -n "${AFKD_SCRATCH_DIR:-}" ] && [ -f "$AFKD_SCRATCH_DIR/issue/number" ]; then
	issue="$(cat "$AFKD_SCRATCH_DIR/issue/number")"
fi

# A linked issue gets a `Closes #N` line so merging the PR auto-closes it.
if [ -n "$issue" ]; then
	body="Closes #${issue}"
else
	body=""
fi
payload=$(jq -n --arg head "$head" --arg base "$base" --arg title "$title" --arg body "$body" \
	'{head: $head, base: $base, title: $title, body: $body}')

# --- Open the PR. ---
# Gitea: POST /api/v1/repos/<owner>/<repo>/pulls { head, base, title, body }
# (crates/gitea ADR-0031 Capability 2). --fail makes a non-2xx HTTP status a
# non-zero exit the agent surfaces.
if ! curl --fail --silent --show-error \
	--header "Authorization: token ${token}" \
	--header "Content-Type: application/json" \
	--data "$payload" \
	--request POST \
	--output /dev/null \
	"${base_url}/api/v1/repos/${repo}/pulls"; then
	echo "open-pr.sh: failed to open the pull request for ${repo} (${head} → ${base})" >&2
	exit 1
fi

echo "open-pr.sh: opened a pull request for ${repo} (${head} → ${base})"
