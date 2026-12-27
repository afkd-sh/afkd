#!/bin/sh
# Installs afkd's two release binaries for this machine, afk and afkd:
#
#   curl -fsSL https://afkd.sh/install.sh | sh
#
#   AFKD_VERSION       nightly, or a release tag such as v0.3.0 (default: the newest stable)
#   AFKD_INSTALL_DIR   the directory they are installed in (default: ~/.local/bin)
#   AFKD_RELEASES_URL  where the release files are served
#                      (default: https://github.com/afkd-sh/afkd/releases)
#
# Both binaries are checked against the release's SHA256SUMS and run once before either
# replaces anything. Nothing else is written: no shell startup file, no config, no state. It
# never calls sudo. Running it again replaces both binaries, which is how an install updates.
#
# Every step is a function and the last line calls them, so a download cut short runs
# nothing.
set -eu

releases=https://github.com/afkd-sh/afkd/releases
# The temp directory inside the install directory, so each download is renamed into place.
tmp=

# Prints a refusal or a fault, and ends the install.
die() {
  printf 'install.sh: %s\n' "$*" >&2
  exit 1
}

# Ends the install on a fault met before either binary was replaced.
fail() {
  die "$*; nothing was installed"
}

# Removes the temp directory, if one was made, with the files the install puts in it.
cleanup() {
  if [ -n "$tmp" ]; then
    rm -f "$tmp/SHA256SUMS" "$tmp/wget.log" "$tmp/afk" "$tmp/afkd"
    rmdir "$tmp"
  fi
}

# Sets arch to this machine's name in the release binaries.
check_platform() {
  os=$(uname -s)
  [ "$os" = Linux ] || fail "there are release binaries for Linux only, and this is $os"
  machine=$(uname -m)
  case $machine in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) fail "there is no release binary for $machine, only for x86_64 and aarch64" ;;
  esac
}

# Whether $1 is a release tag, vX.Y.Z.
is_tag() {
  case $1 in
    v*[!0-9.]* | v*.*.*.*) return 1 ;;
    v[0-9]*.[0-9]*.[0-9]*) return 0 ;;
  esac
  return 1
}

# Sets version to AFKD_VERSION: empty for the newest stable, nightly, or a tag.
read_version() {
  version=${AFKD_VERSION:-}
  case $version in
    '' | nightly) ;;
    *)
      is_tag "$version" ||
        fail "AFKD_VERSION is '$version': name nightly or a release tag such as v0.3.0"
      ;;
  esac
}

# Sets files to the URL the version's release files are under.
read_base() {
  base=${AFKD_RELEASES_URL:-$releases}
  case $base in
    http://?* | https://?*) ;;
    *) fail "AFKD_RELEASES_URL is '$base', which is not an http:// or https:// URL" ;;
  esac
  base=${base%/}
  case $version in
    '') files=$base/latest/download ;;
    nightly) files=$base/download/nightly ;;
    *) files=$base/download/$version ;;
  esac
}

# Sets fetcher to the download tool on PATH, and requires the checksum tool.
find_tools() {
  if command -v curl >/dev/null 2>&1; then
    fetcher=curl
  elif command -v wget >/dev/null 2>&1; then
    fetcher=wget
  else
    fail "needs curl or wget to download the release"
  fi
  command -v sha256sum >/dev/null 2>&1 || fail "needs sha256sum to check the download"
}

# Ends the install on an install directory that cannot be written.
cannot_write() {
  fail "cannot write to $dir: set AFKD_INSTALL_DIR to a directory you can write"
}

# Sets dir to the install directory's absolute path and resolved to it with its symlinks
# followed, and makes the directory and the temp directory in it.
make_target() {
  if [ -n "${AFKD_INSTALL_DIR:-}" ]; then
    dir=$AFKD_INSTALL_DIR
  elif [ -n "${HOME:-}" ]; then
    dir=$HOME/.local/bin
  else
    fail "HOME is not set: set AFKD_INSTALL_DIR to the directory to install in"
  fi
  case $dir in
    /*) ;;
    *) dir=$PWD/$dir ;;
  esac
  dir=${dir%/}
  dir=${dir:-/}
  mkdir -p "$dir" 2>/dev/null || cannot_write
  for name in afk afkd; do
    [ ! -d "$dir/$name" ] || fail "$dir/$name is a directory: move it out of the way"
  done
  tmp=$(mktemp -d "$dir/.afkd-install.XXXXXX" 2>/dev/null) || cannot_write
  resolved=$(CDPATH='' cd -P -- "$dir" && pwd -P)
}

# Downloads the URL $1 into the file $2, and sets status to the HTTP status, or to nothing
# when no answer came. curl reports the status itself; wget tells a 404 only in its message.
fetch() {
  if [ "$fetcher" = curl ]; then
    status=$(curl -sSL -o "$2" -w '%{http_code}' "$1" </dev/null) || status=
  elif wget -O "$2" "$1" </dev/null 2>"$tmp/wget.log"; then
    status=200
  elif said_404 "$tmp/wget.log"; then
    status=404
  else
    cat "$tmp/wget.log" >&2
    status=
  fi
}

# Whether wget's messages in the file $1 give the status 404, as busybox (`HTTP/1.1 404 Not
# Found`) and GNU (`ERROR 404: Not Found.`) word it.
said_404() {
  while IFS= read -r line || [ -n "$line" ]; do
    case " $line " in
      *" 404 "* | *" 404:"*) return 0 ;;
    esac
  done <"$1"
  return 1
}

# Ends the install on the failed request for the URL $1.
request_failed() {
  [ -n "$status" ] || fail "GET $1 failed"
  fail "GET $1 answered HTTP $status"
}

# Fetches the release's SHA256SUMS. A 404 for the newest stable's means none is published.
fetch_sums() {
  sums_url=$files/SHA256SUMS
  fetch "$sums_url" "$tmp/SHA256SUMS"
  [ "$status" != 200 ] || return 0
  if [ "$status" = 404 ] && [ -z "$version" ]; then
    die "no stable release is published yet ($sums_url answered HTTP 404), so nothing was" \
      "installed. AFKD_VERSION=nightly installs the newest nightly:
  curl -fsSL https://afkd.sh/install.sh | AFKD_VERSION=nightly sh"
  fi
  request_failed "$sums_url"
}

# Sets want to the sum SHA256SUMS lists for the file $1. A name may carry the binary-mode `*`.
read_sum() {
  want=
  while read -r sum name || [ -n "$sum" ]; do
    if [ "${name#\*}" = "$1" ]; then
      want=$sum
      break
    fi
  done <"$tmp/SHA256SUMS"
  [ -n "$want" ] || fail "$sums_url lists no $1"
}

# Sets afk_sum and afkd_sum to the listed sums of this machine's two binaries.
read_sums() {
  read_sum "afk-$arch-linux"
  afk_sum=$want
  read_sum "afkd-$arch-linux"
  afkd_sum=$want
}

# Downloads the binary $1 into the temp directory, checks it against its sum $2 and runs it
# once, so a binary this machine cannot run replaces nothing. Sets installed to the version
# it reports.
download() {
  url=$files/$1-$arch-linux
  printf 'Downloading %s\n' "$url" >&2
  fetch "$url" "$tmp/$1"
  [ "$status" = 200 ] || request_failed "$url"
  got=$(sha256sum <"$tmp/$1")
  got=${got%% *}
  [ "$got" = "$2" ] || fail "the download from $url has SHA-256 $got, but SHA256SUMS lists $2"
  chmod 755 "$tmp/$1"
  installed=$("$tmp/$1" --version </dev/null 2>/dev/null) ||
    fail "the download from $url does not run here"
}

# Renames the checked downloads into place. A running daemon keeps the file it was started
# from.
replace() {
  mv -f "$tmp/afkd" "$dir/afkd" || fail "cannot replace $dir/afkd"
  mv -f "$tmp/afk" "$dir/afk" || die "cannot replace $dir/afk, though $dir/afkd was replaced"
}

# Whether process $1 is one of afkd's helpers, told by its first argument. A helper ends with
# the work it serves, so it is not one to restart.
is_helper() {
  case $(tr '\000' '\n' 2>/dev/null <"/proc/$1/cmdline" | sed -n 2p) in
    tool-proxy | jail-net | jail-connect | jail-eval) return 0 ;;
  esac
  return 1
}

# Prints a line for each daemon that runs an afkd replaced in the install directory, which
# its /proc link names as deleted.
report_running() {
  for link in /proc/[0-9]*/exe; do
    exe=$(readlink "$link" 2>/dev/null) || continue
    [ "$exe" = "${resolved%/}/afkd (deleted)" ] || continue
    pid=${link#/proc/}
    pid=${pid%/exe}
    is_helper "$pid" || printf 'pid %s (afkd) runs the old afkd until it is restarted.\n' "$pid"
  done
}

# Prints what was installed, what still runs a replaced binary, and the PATH line when the
# directory is not on PATH.
report() {
  printf 'Installed afk and afkd %s in %s.\n' "$installed" "$dir"
  report_running
  case ":${PATH:-}:" in
    *":$dir:"* | *":$dir/:"* | *":$resolved:"* | *":$resolved/:"*) ;;
    *)
      printf '%s is not on your PATH. Add this line to your shell'\''s startup file:\n' "$dir"
      printf '  export PATH="%s:$PATH"\n' "$dir"
      ;;
  esac
}

main() {
  trap cleanup EXIT
  trap 'exit 1' HUP INT TERM
  check_platform
  read_version
  read_base
  find_tools
  make_target
  fetch_sums
  read_sums
  download afk "$afk_sum"
  download afkd "$afkd_sum"
  replace
  report
}

main "$@"
