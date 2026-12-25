#!/usr/bin/env bash
# Build, stably sign, install, and restart the Kairn sync bridge.
#
# Run this from a NORMAL Terminal window in your own desktop login session,
# from ~/Documents/GitHub/kairn-dev, never from the `kairn` release checkout:
#
#   cd ~/Documents/GitHub/kairn-dev
#   bash crates/kairn-bridge/deploy/deploy.sh
#
# Signing with the Developer ID needs interactive login-keychain access, which
# a shell outside that session (ssh, an automation) does not have.
#
# Why the signing matters: the notes folder can sit where macOS protects it
# (~/Documents), so the bridge needs Full Disk Access, and that grant follows
# the binary's code signature. An ad-hoc (default `cargo`) signature changes on
# every rebuild, so the bridge would lose the grant and silently HANG in
# opendir. Signing every build with the same identity and identifier keeps it.
#
# The install folder also holds the bridge's sync state (`state.db`,
# `state.db.lock`) and its `token`. This script never touches them.
set -euo pipefail

# Changing either of these means granting Full Disk Access again.
SIGN_ID="${KAIRN_SIGN_ID:-Developer ID Application: Michael Clarke (7R85K5967B)}"
SIGN_IDENTIFIER="${KAIRN_BRIDGE_SIGN_IDENTIFIER:-com.kairnai.kairn-bridge}"
INSTALL_DIR="${KAIRN_BRIDGE_INSTALL_DIR:-$HOME/kairn-bridge}"
# The binary the LaunchAgent runs (and the path Full Disk Access is granted to).
INSTALL_BIN="$INSTALL_DIR/kairn-bridge"
LOG="${KAIRN_BRIDGE_LOG:-$INSTALL_DIR/bridge.log}"
LABEL="com.kairn.bridge"
PLIST="${KAIRN_BRIDGE_PLIST:-$HOME/Library/LaunchAgents/$LABEL.plist}"

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
cd "$REPO"
BUILT="${CARGO_TARGET_DIR:-$REPO/target}/release/kairn-bridge"

# The restart below runs whatever the LaunchAgent names: with another path
# there it would relaunch the old build and report success.
RUNS="$(plutil -extract ProgramArguments.0 raw -o - "$PLIST" 2>/dev/null)" || RUNS="nothing (missing or unreadable)"
if [ "$RUNS" != "$INSTALL_BIN" ]; then
  echo "error: $PLIST runs $RUNS, not $INSTALL_BIN" >&2
  echo "Fix KAIRN_BRIDGE_INSTALL_DIR or the plist before deploying." >&2
  exit 1
fi

# The same test build.rs makes: the version line would say "+dirty" and no
# longer name the code that is running.
if ! git diff --quiet HEAD; then
  echo "error: $REPO has uncommitted changes, nothing was built or installed:" >&2
  git diff --stat HEAD >&2
  exit 1
fi

echo "==> building release"
cargo build --release --locked -p kairn-bridge

echo "==> signing with stable identity: $SIGN_ID ($SIGN_IDENTIFIER)"
codesign --force --sign "$SIGN_ID" --identifier "$SIGN_IDENTIFIER" \
  --options runtime --timestamp "$BUILT"
codesign -dvvv "$BUILT" 2>&1 | grep -E "Identifier|Authority=Developer ID|TeamIdentifier" || true

# Remove the old file first so we write a NEW inode. Overwriting a binary that a
# running process still has mapped can leave a stale kernel code-signing state on
# that inode, and the next launch dies with OS_REASON_CODESIGNING.
echo "==> installing to $INSTALL_BIN (backup -> .bak)"
mkdir -p "$INSTALL_DIR"
if [ -f "$INSTALL_BIN" ]; then cp -p "$INSTALL_BIN" "$INSTALL_BIN.bak"; fi
rm -f "$INSTALL_BIN"
cp "$BUILT" "$INSTALL_BIN"

echo "==> restarting launchd service at $(date '+%Y-%m-%d %H:%M:%S')"
launchctl kickstart -k "gui/$(id -u)/$LABEL"
# Long enough for the new process to write its first log line.
sleep 5

echo
echo "==> installed version"
"$INSTALL_BIN" --version
echo
echo "==> last lines of $LOG"
tail -n 10 "$LOG"
