#!/bin/sh
# Build SpaceGrove and install it system-wide.
#   sh scripts/install.sh            full build (terminal, GUI and web)
#   sh scripts/install.sh --headless terminal and web only, for servers without a display
#   sh scripts/install.sh --service  also enable the web interface as a systemd service
set -eu
cd "$(dirname "$0")/.."
PREFIX="${PREFIX:-/usr/local}"
FEATURES=""
SERVICE=0
for a in "$@"; do
    case "$a" in
        --headless) FEATURES="--no-default-features --features web" ;;
        --service) SERVICE=1 ;;
        *) echo "unknown option $a" >&2; exit 2 ;;
    esac
done
# shellcheck disable=SC2086
cargo build --release $FEATURES
SUDO=""
[ "$(id -u)" -ne 0 ] && SUDO="sudo"
BIN="$PREFIX/bin/spacegrove"
$SUDO install -Dm755 target/release/spacegrove "$BIN"
$SUDO install -Dm644 packaging/spacegrove.desktop "$PREFIX/share/applications/spacegrove.desktop"
$SUDO install -Dm644 assets/icon.png "$PREFIX/share/icons/hicolor/256x256/apps/spacegrove.png"
# pkexec checks the executable path written in the policy.
sed "s#/usr/bin/spacegrove#$BIN#" packaging/io.github.pablosoage.spacegrove.policy |
    $SUDO tee /usr/share/polkit-1/actions/io.github.pablosoage.spacegrove.policy >/dev/null
if [ "$SERVICE" -eq 1 ]; then
    sed "s#/usr/bin/spacegrove#$BIN#" packaging/spacegrove-web.service |
        $SUDO tee /etc/systemd/system/spacegrove-web.service >/dev/null
    $SUDO systemctl daemon-reload
    $SUDO systemctl enable --now spacegrove-web
    echo "Web interface: http://127.0.0.1:8087"
fi
echo "Installed $BIN"
