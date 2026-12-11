#!/usr/bin/env bash
# Install `oura agent` as a per-user LaunchAgent: every interval it syncs the ring over
# Bluetooth into the local DB and pushes new rows to the k8s dashboard.
#
#   deploy/macos/install-agent.sh --server https://health.example.com \
#       --token-file ~/.config/open-health/ingest.token [--db data/oura.db] [--interval 15m] \
#       [--battery-alert 20]       # notify below this ring battery %, 0 = off
#   deploy/macos/install-agent.sh --server … --token-keychain open-health-ingest
#   deploy/macos/install-agent.sh --dry-run …     # print the plist, change nothing
#   deploy/macos/install-agent.sh --uninstall
#
# A LaunchAgent (not a LaunchDaemon) because Bluetooth needs the logged-in user's
# permission grant. The binary is copied to a fixed path and ad-hoc signed there so
# macOS ties the Bluetooth permission to it; re-running this after a rebuild updates
# the copy, and macOS asks for Bluetooth permission again (new signature).
set -euo pipefail

label=io.github.open-health.agent
repo=$(cd "$(dirname "$0")/../.." && pwd)
support="$HOME/Library/Application Support/open-health"
plist="$HOME/Library/LaunchAgents/$label.plist"
logdir="$HOME/Library/Logs/open-health"
domain="gui/$(id -u)"

server="" token_file="" token_keychain="" interval=15m battery_alert=20 dry_run=0
db=${OURA_DB_FILE:-$repo/data/oura.db}
bin=$repo/target/release/oura

die() { echo "error: $*" >&2; exit 1; }
xml() { sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g' <<<"$1"; }
abspath() { (cd "$(dirname "$1")" && echo "$PWD/$(basename "$1")"); }

while (($#)); do
  case $1 in
    --server) server=$2; shift 2 ;;
    --token-file) token_file=$2; shift 2 ;;
    --token-keychain) token_keychain=$2; shift 2 ;;
    --db) db=$2; shift 2 ;;
    --interval) interval=$2; shift 2 ;;
    --battery-alert) battery_alert=$2; shift 2 ;;
    --bin) bin=$2; shift 2 ;;
    --dry-run) dry_run=1; shift ;;
    --uninstall)
      launchctl bootout "$domain/$label" 2>/dev/null || true
      rm -f "$plist"
      echo "removed $label (binary and logs left in $support and $logdir)"
      exit 0 ;;
    -h|--help) sed -n '2,15p' "$0"; exit 0 ;;
    *) die "unknown argument $1" ;;
  esac
done

[[ -n $server ]] || die "--server is required"
[[ $server == https://* || $server == http://localhost* || $server == http://127.0.0.1* ]] ||
  die "--server must be https:// (the token and health data cross the network)"
[[ -n $token_file || -n $token_keychain ]] || die "pass --token-file or --token-keychain"
[[ -z $token_file || -z $token_keychain ]] || die "pass only one of --token-file / --token-keychain"
[[ -x $bin ]] || die "$bin not found; build it first: cargo build --release -p oura-cli"
db=$(abspath "$db")
[[ -f $db ]] || die "database $db not found (run \`oura sync\` once from Terminal first)"
dbdir=$(dirname "$db")
ls "$dbdir"/oura*.key >/dev/null 2>&1 || die "no oura.key next to $db (the agent needs it to sync)"

token_args=()
if [[ -n $token_file ]]; then
  token_file=$(abspath "${token_file/#\~/$HOME}")
  [[ -f $token_file ]] || die "token file $token_file not found"
  [[ $(stat -f %Lp "$token_file") == 600 ]] || die "token file must be mode 600: chmod 600 $token_file"
  token_args=(--token-file "$token_file")
else
  security find-generic-password -s "$token_keychain" -w >/dev/null 2>&1 ||
    die "no Keychain item '$token_keychain'; add it: security add-generic-password -s $token_keychain -a open-health -w"
  token_args=(--token-keychain "$token_keychain")
fi

installed="$support/oura"
[[ $battery_alert =~ ^[0-9]+$ ]] && ((battery_alert <= 100)) || die "--battery-alert must be 0-100"
args=("$installed" --db "$db" agent --server "$server" "${token_args[@]}" --interval "$interval" \
  --battery-alert "$battery_alert")
program_xml=$(for a in "${args[@]}"; do printf '    <string>%s</string>\n' "$(xml "$a")"; done)

render() {
  cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$label</string>
  <key>ProgramArguments</key>
  <array>
$program_xml
  </array>
  <key>WorkingDirectory</key><string>$(xml "$dbdir")</string>
  <key>RunAtLoad</key><true/>
  <!-- restart after a crash or bad exit, not after a clean stop -->
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ThrottleInterval</key><integer>120</integer>
  <key>StandardOutPath</key><string>$(xml "$logdir/agent.log")</string>
  <key>StandardErrorPath</key><string>$(xml "$logdir/agent.log")</string>
</dict>
</plist>
EOF
}

if ((dry_run)); then
  render
  exit 0
fi

mkdir -p "$support" "$logdir" "$(dirname "$plist")"
install -m 755 "$bin" "$installed"
# bind the embedded Info.plist (NSBluetoothAlwaysUsageDescription) into the signature
codesign --force --sign - --identifier io.github.open-health.oura "$installed"
render >"$plist"
plutil -lint "$plist" >/dev/null

launchctl bootout "$domain/$label" 2>/dev/null || true
launchctl bootstrap "$domain" "$plist"
echo "installed $label → $server every $interval"
echo "  log:    tail -f \"$logdir/agent.log\""
echo "  status: launchctl print $domain/$label | grep -E 'state|last exit'"
echo "On the first run macOS asks whether 'oura' may use Bluetooth: allow it."
echo "(System Settings → Privacy & Security → Bluetooth if you missed the prompt.)"
