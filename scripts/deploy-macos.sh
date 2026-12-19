#!/usr/bin/env bash
# Update a running per-user gateway from a trusted local release build.
set -euo pipefail

fail() { echo "$*" >&2; exit 1; }
[[ $(uname -s) == Darwin && $# == 0 ]] || fail "Run scripts/deploy-macos.sh on macOS."
cd "$(dirname "$0")/.."
build=${CARGO_TARGET_DIR:-target}/release/baybo
label=com.baybo.gateway
plist="$HOME/Library/LaunchAgents/$label.plist"
live="$HOME/.local/bin/baybo"
domain="gui/$(id -u)"
[[ -x $build && -f $build && ! -L $build ]] || fail "Build baybo with cargo build --release --locked -p baybo first."
[[ -f $live && ! -L $live && $(plutil -extract ProgramArguments.0 raw "$plist") == "$live" ]] ||
    fail "Expected an installed gateway at $live."
launchctl print "$domain/$label" | grep -q $'^\tstate = running$' || fail "Start the installed gateway first."

identity=${BAYBO_MACOS_SIGN_IDENTITY:-}
if [[ -z $identity ]]; then
    identity=$(security find-identity -v -p codesigning | awk '/"Apple Development: / {print $2}')
fi
[[ $identity =~ ^[[:xdigit:]]{40}$ ]] ||
    fail "Choose one Apple Development certificate by setting BAYBO_MACOS_SIGN_IDENTITY to its SHA-1 fingerprint."

work=$(mktemp -d "$HOME/.local/bin/.baybo-deploy.XXXXXXXX")
probe="$label.preflight.$$"
swapped=false
restarting=false
cleanup() {
    local status=$?
    launchctl bootout "$domain/$probe" 2>/dev/null || true
    if $swapped; then
        echo "Restoring the previous gateway." >&2
        mv -f "$work/previous" "$live"
        if $restarting; then "$live" gateway restart; fi
    fi
    rm -rf "$work"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 1' INT TERM HUP

install -m 0755 "$build" "$work/baybo"
codesign --force --timestamp=none --sign "$identity" --identifier "$label" "$work/baybo"
codesign --verify --strict -R="identifier \"$label\" and anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.12] exists" "$work/baybo"
"$work/baybo" --version

requirement() {
    codesign -d -r- "$1" 2>&1 | sed -n 's/^designated => //p'
}
old=$(requirement "$live")
if [[ -n $old ]]; then
    codesign --verify --strict -R="$old" "$work/baybo" &&
        codesign --verify --strict -R="$(requirement "$work/baybo")" "$live" ||
        fail "Signing identity changed. Check the certificate before upgrading."
fi

# TCC checks the installed path and launchd's access. Keep the old process
# serving until the signed binary has opened the real config and workspace.
cp "$plist" "$work/check.plist"
/usr/libexec/PlistBuddy -c "Set :Label $probe" -c "Set :ProgramArguments:2 preflight" \
    -c 'Set :KeepAlive false' -c 'Set :RunAtLoad true' \
    -c "Set :StandardOutPath $work/out" -c "Set :StandardErrorPath $work/err" "$work/check.plist"
ln "$live" "$work/previous"
swapped=true
mv -f "$work/baybo" "$live"
echo "Checking gateway access under launchd. Allow volume access if prompted."
launchctl bootstrap "$domain" "$work/check.plist"
for ((i=0; i<120; i++)); do
    code=$(launchctl print "$domain/$probe" | awk '/^\tlast exit code = / { print $NF }')
    [[ $code =~ ^[0-9]+$ ]] && break
    sleep 1
done
if [[ $code != 0 ]] || ! grep -q '^preflight ok' "$work/out"; then
    cat "$work/err" >&2 || true
    fail "Gateway access check failed or timed out."
fi
restarting=true
"$live" gateway restart
swapped=false
echo "Installed the signed gateway at $live."
