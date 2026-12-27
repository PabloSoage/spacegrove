#!/bin/bash
# Checks the "As administrator" button of the window on Linux: a real login session, a polkit
# agent, the password typed in its dialog. Needs root and changes the system (it adds a user),
# so it is meant for the CI.
#
#   sudo tools/check_pkexec.sh /usr/bin/spacegrove out-folder
#
# Packages: xvfb openbox xdotool imagemagick lxpolkit at-spi2-core gir1.2-atspi-2.0 python3-gi dbus-x11
set -u
here=$(cd "$(dirname "$0")" && pwd)
if [ "${1:-}" != --inside ]; then
    bin=$(realpath "$1") out=$(realpath -m "$2") user=spacegrove-check data=/srv/spacegrove-check
    mkdir -p "$out" "$data/open" "$data/secret"
    head -c 3000000 /dev/zero >"$data/open/seen.bin"
    head -c 50000000 /dev/zero >"$data/secret/hidden.bin"
    chmod 700 "$data/secret"
    password=$(openssl rand -hex 12)
    rule=/etc/polkit-1/rules.d/00-spacegrove-check.rules
    # The dialog would offer every administrator, and choose another one.
    echo "polkit.addAdminRule(function() { return ['unix-user:$user']; });" >$rule
    chmod a+r $rule
    useradd -m -s /bin/bash -G sudo "$user"
    echo "$user:$password" | chpasswd
    install -m 600 -o "$user" /dev/null "/home/$user/password"
    printf %s "$password" >"/home/$user/password"
    install -d -o "$user" "/home/$user/out"
    install -m 755 "$here/check_pkexec.sh" "$here/check_pkexec.py" "/home/$user/"
    # PAMName opens a logind session, which is what polkit agents register for.
    systemd-run --wait --collect --pipe -p PAMName=login -p User="$user" -p RuntimeMaxSec=150 \
        env -u XDG_CONFIG_HOME -u XDG_CACHE_HOME dbus-run-session -- bash "/home/$user/check_pkexec.sh" --inside "$bin" "/home/$user/out" "$data"
    status=$?
    cp "/home/$user/out/"* "$out/"
    chmod a+r "$out/"*
    loginctl terminate-user "$user" 2>/dev/null
    sleep 1
    userdel -r "$user" 2>/dev/null
    rm -rf "$data" $rule
    exit $status
fi
bin=$2 out=$3 data=$4
cd ~ || exit 1
echo "session ${XDG_SESSION_ID:-none}, $(id -un)"
export DISPLAY=:77 LIBGL_ALWAYS_SOFTWARE=1
Xvfb $DISPLAY -screen 0 1280x800x24 >/dev/null 2>&1 &
sleep 2
openbox >/dev/null 2>&1 &
gdbus call --session -d org.a11y.Bus -o /org/a11y/bus -m org.freedesktop.DBus.Properties.Set \
    org.a11y.Status IsEnabled '<true>' >/dev/null
gdbus call --session -d org.a11y.Bus -o /org/a11y/bus -m org.freedesktop.DBus.Properties.Get \
    org.a11y.Status IsEnabled
lxpolkit >"$out/agent.log" 2>&1 &
sleep 1
"$bin" gui "$data" >"$out/window.log" 2>&1 &
python3 check_pkexec.py "$out"
status=$?
kill $(jobs -p) 2>/dev/null
exit $status
