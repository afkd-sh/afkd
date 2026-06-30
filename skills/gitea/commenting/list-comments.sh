#!/usr/bin/env sh
# list-comments.sh — read the active Gitea issue/PR's comments (ADR-0017 §7, ADR-0031).
#
# The read half of the bundled Gitea commenting skill: it lists the comments on
# the issue or PR this run works on, via the Gitea REST API, and prints each
# comment's author, time, and body. The agent calls it through SKILL.md with no
# argument (it reads everything from the environment); on a fetch or auth failure
# it exits non-zero so the agent surfaces the failure rather than retrying blindly.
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

# --- Credentials + repo: required, from the inherited environment. ---
token="${GITEA_TOKEN:-}"
base="${GITEA_BASE_URL:-}"
repo="${GITEA_REPO:-}"
if [ -z "$token" ] || [ -z "$base" ] || [ -z "$repo" ]; then
	echo "list-comments.sh: GITEA_TOKEN, GITEA_BASE_URL and GITEA_REPO must be set in the environment" >&2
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
	echo "list-comments.sh: no issue/PR number (set GITEA_PR_NUMBER or GITEA_ISSUE_NUMBER, or AFKD_SCRATCH_DIR/{pr,issue}/number)" >&2
	exit 1
fi

# --- JSON parser preflight: jq parses the comments array honestly (bodies are
#     arbitrary — quotes, newlines, unicode — so a hand-parse would corrupt). ---
if ! command -v jq >/dev/null 2>&1; then
	echo "list-comments.sh: jq is required to parse the comment list (install jq)" >&2
	exit 1
fi

# --- Fetch the issue/PR's comments. ---
# Gitea: GET /api/v1/repos/<owner>/<repo>/issues/<number>/comments (a PR is an
# issue, so its top-level comments live on this path — the same endpoint the
# trigger's REST client reads, crates/gitea/src/client.rs::list_issue_comments).
# --fail makes a non-2xx HTTP status a non-zero exit the agent surfaces.
body=$(curl --fail --silent --show-error \
	--header "Authorization: token ${token}" \
	"${base}/api/v1/repos/${repo}/issues/${number}/comments") || {
	echo "list-comments.sh: failed to read comments for ${repo}#${number}" >&2
	exit 1
}

# --- Empty: an issue/PR with no comments is success, not an error. ---
count=$(printf '%s' "$body" | jq 'length')
if [ "$count" = "0" ]; then
	echo "no comments on ${repo}#${number}"
	exit 0
fi

# --- Render: one block per comment (author, time, body). ---
printf '%s' "$body" | jq -r '
	.[] | "\(.user.login // "unknown")  \(.updated_at)\n\(.body)\n"
'
