#!/bin/sh
# Dripleaf pearl puller installer. On the VPS, run:
#
#   curl -fsSL https://raw.githubusercontent.com/CaptainParis/dripleaf/main/azalea/examples/pearl_puller/vps/install.sh | sudo sh
#
# It downloads the setup program (Python 3, installed here if missing) to
# /opt/dripleaf/bin and starts it. Options go after `sh -s --`, for example
# `| sudo sh -s -- --dry-run`. Everything else happens in dripleaf_setup.py.
set -eu

REPO=${DRIPLEAF_REPO:-CaptainParis/dripleaf}
REF=${DRIPLEAF_REF:-main}
BIN=/opt/dripleaf/bin

say() { printf '%s\n' "$*"; }
fail() {
  say ""
  say "Problem: $1"
  say "What to do: $2"
  exit 1
}

[ "$(id -u)" = 0 ] || fail "this needs to run as the administrator (root)." \
  "run the same command again with sudo in front of sh, like: ... | sudo sh"

if ! command -v python3 >/dev/null 2>&1; then
  say "Installing Python 3 (the setup program needs it)..."
  if command -v apt-get >/dev/null 2>&1; then
    DEBIAN_FRONTEND=noninteractive apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq python3 >/dev/null
  elif command -v dnf >/dev/null 2>&1; then dnf install -y -q python3
  elif command -v yum >/dev/null 2>&1; then yum install -y -q python3
  elif command -v pacman >/dev/null 2>&1; then pacman -Sy --noconfirm python >/dev/null
  elif command -v apk >/dev/null 2>&1; then apk add -q python3
  fi
  command -v python3 >/dev/null 2>&1 || fail "Python 3 isn't installed and I couldn't install it." \
    "install the package python3 with your system's package manager, then run this again."
fi

python3 -c 'import sys; sys.exit(sys.version_info < (3, 8))' 2>/dev/null || fail \
  "this server's Python 3 is older than 3.8, which the setup program needs." \
  "use a newer Linux (Ubuntu 20.04, Debian 11 or later), or install python3.8 or newer."

fetch() {
  if command -v curl >/dev/null 2>&1; then curl -fsSL "$1" -o "$2"
  elif command -v wget >/dev/null 2>&1; then wget -qO "$2" "$1"
  else python3 -c 'import sys,urllib.request; urllib.request.urlretrieve(sys.argv[1], sys.argv[2])' "$1" "$2"
  fi
}

# From main, take the setup from the newest pearl-puller-v* release (the
# same one the program comes from); from any other branch, from that branch.
FROM=$REF
if [ "$REF" = main ]; then
  TAG=$(python3 - "$REPO" <<'EOF' 2>/dev/null || true
import json, re, sys, urllib.request
req = urllib.request.Request("https://api.github.com/repos/%s/releases?per_page=100" % sys.argv[1],
                             headers={"User-Agent": "dripleaf-install"})
tags = [r["tag_name"] for r in json.load(urllib.request.urlopen(req, timeout=30))
        if not r.get("draft") and not r.get("prerelease")
        and r.get("tag_name", "").startswith("pearl-puller-v")]
key = lambda t: [int(x) if x.isdigit() else -1 for x in re.split(r"[.\-+]", t[14:])]
print(max(tags, key=key) if tags else "")
EOF
)
  [ -n "$TAG" ] && FROM=$TAG
fi
BASE="https://raw.githubusercontent.com/$REPO/$FROM/azalea/examples/pearl_puller/vps"
say "Getting the setup program from $REPO ($FROM)..."

mkdir -p "$BIN"
for f in dripleaf_setup.py dripleaf_tui.py; do
  fetch "$BASE/$f" "$BIN/$f.new" || fail "couldn't download $f from GitHub." \
    "check that this server can reach github.com (try: curl -I https://github.com), then run this again."
  chmod 755 "$BIN/$f.new"
  mv -f "$BIN/$f.new" "$BIN/$f"
done
# the hub is newer than some releases: optional
if fetch "$BASE/dripleaf_hub.py" "$BIN/dripleaf_hub.py.new"; then
  chmod 755 "$BIN/dripleaf_hub.py.new"
  mv -f "$BIN/dripleaf_hub.py.new" "$BIN/dripleaf_hub.py"
else
  rm -f "$BIN/dripleaf_hub.py.new"
fi

# keep reading answers from the keyboard even though this script came from a pipe
if (exec </dev/tty) 2>/dev/null; then
  exec python3 "$BIN/dripleaf_setup.py" --repo "$REPO" --ref "$REF" "$@" </dev/tty
fi
exec python3 "$BIN/dripleaf_setup.py" --repo "$REPO" --ref "$REF" "$@"
