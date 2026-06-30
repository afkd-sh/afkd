#!/usr/bin/env sh
# post-comment.sh — post a comment to the active Gitea issue/PR (ADR-0017 §7, ADR-0031).
#
# The write half of the bundled Gitea commenting skill: it posts a single comment
# to the issue or PR this run works on, via the Gitea REST API. The agent calls it
# through SKILL.md with the message as the sole argument; on a post failure it
# exits non-zero so the agent surfaces the failure rather than retrying blindly.
# This reply is also what advances the PR-review trigger's watermark, so the round
# is only "addressed" once it lands.
#
# It reads the issue/PR number and credentials FROM THE ENVIRONMENT — the env the
# afkd gitea trigger already merges into the worker child (src/common.rs:
# GITEA_TOKEN / GITEA_BASE_URL / GITEA_REPO / GITEA_PR_NUMBER / GITEA_ISSUE_NUMBER,
# and AFKD_SCRATCH_DIR holding the per-run scratch dir; the number is also written
# to <scratch>/pr/number or <scratch>/issue/number). It does NOT read its own path
# from the env (CLAUDE_PLUGIN_ROOT is not exported into Bash-tool subprocesses —
# ADR-0017 Revision §5); SKILL.md passes the path on the command line, so this
# helper owns only the API mechanics.

set -eu

# --- The message: the single argument. ---
if [ "$#" -lt 1 ] || [ -z "${1:-}" ]; then
	echo "post-comment.sh: a comment message is required (pass it as the only argument)" >&2
	exit 2
fi
text="$1"

# --- Refuse the SKILL.md placeholder: never post the fill-me-in example. ---
if [ "$text" = "<REPLACE WITH YOUR COMMENT>" ]; then
	echo "post-comment.sh: refusing to post the placeholder text; substitute your real comment" >&2
	exit 2
fi

# --- Credentials + repo: required, from the inherited environment. ---
token="${GITEA_TOKEN:-}"
base="${GITEA_BASE_URL:-}"
repo="${GITEA_REPO:-}"
if [ -z "$token" ] || [ -z "$base" ] || [ -z "$repo" ]; then
	echo "post-comment.sh: GITEA_TOKEN, GITEA_BASE_URL and GITEA_REPO must be set in the environment" >&2
	exit 1
fi

# --- The issue/PR number: GITEA_PR_NUMBER, then GITEA_ISSUE_NUMBER, then scratch. ---
number="${GITEA_PR_NUMBER:-${GITEA_ISSUE_NUMBER:-}}"
if [ -z "$number" ] && [ -n "${AFKD_SCRATCH_DIR:-}" ]; then
	if [ -f "$AFKD_SCRATCH_DIR/pr/number" ]; then
		number="$(cat "$AFKD_SCRATCH_DIR/pr/number")"
	elif [ -f "$AFKD_SCRATCH_DIR/issue/number" ]; then
		number="$(cat "$AFKD_SCRATCH_DIR/issue/number")"
	fi
fi
if [ -z "$number" ]; then
	echo "post-comment.sh: no issue/PR number (set GITEA_PR_NUMBER or GITEA_ISSUE_NUMBER, or AFKD_SCRATCH_DIR/{pr,issue}/number)" >&2
	exit 1
fi

# --- jq builds the JSON body honestly (the body is arbitrary text). ---
if ! command -v jq >/dev/null 2>&1; then
	echo "post-comment.sh: jq is required to build the comment body (install jq)" >&2
	exit 1
fi
payload=$(jq -n --arg body "$text" '{body: $body}')

# --- Post the comment. ---
# Gitea: POST /api/v1/repos/<owner>/<repo>/issues/<number>/comments { body }
# (the same endpoint the commenting read path uses). --fail makes a non-2xx HTTP
# status a non-zero exit, so a refused post surfaces as a failure the agent reports.
if ! curl --fail --silent --show-error \
	--header "Authorization: token ${token}" \
	--header "Content-Type: application/json" \
	--data "$payload" \
	--request POST \
	--output /dev/null \
	"${base}/api/v1/repos/${repo}/issues/${number}/comments"; then
	echo "post-comment.sh: failed to post the comment to ${repo}#${number}" >&2
	exit 1
fi

echo "post-comment.sh: posted a comment to ${repo}#${number}"
