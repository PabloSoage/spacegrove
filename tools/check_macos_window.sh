#!/bin/bash
# Opens the window on macOS, reads it by accessibility and takes screenshots. For the CI.
#
#   tools/check_macos_window.sh target/release/spacegrove out-folder
set -u
bin=$1 out=$2
mkdir -p "$out"
t=/tmp/spacegrove-window
mkdir -p "$t/big folder" && head -c 30000000 /dev/zero >"$t/big folder/zeros.bin"
"$bin" gui "$t" >"$out/window.log" 2>&1 &
pid=$!
trap 'kill $pid 2>/dev/null; rm -rf "$t"' EXIT
sleep 8
kill -0 $pid || { echo "the window closed"; cat "$out/window.log"; exit 1; }
screencapture -x "$out/1-window.png"
cat >"$out/ax.js" <<'J'
function run(argv) {
  const p = Application("System Events").processes.whose({ unixId: Number(argv[0]) })[0];
  p.frontmost = true;
  delay(0.5);
  const w = p.windows[0];
  const all = w.entireContents();
  const r = ["window " + w.name() + " " + w.size()];
  let button = null;
  for (const e of all) {
    let role = "", name = "";
    try { role = e.role(); } catch (_) {}
    for (const k of ["title", "value", "description"]) { try { name = name || String(e[k]() || ""); } catch (_) {} }
    if (role === "AXButton" && name === argv[1]) button = e;
    if (name && name !== "null") r.push(role + ": " + name);
  }
  if (argv[1]) { if (button) { button.actions["AXPress"].perform(); r.push("pressed " + argv[1]); } else r.push("no button " + argv[1]); }
  return r.join("\n");
}
J
# The window describes itself only after somebody asks: the first answers are empty.
for _ in 1 2 3 4 5; do
    osascript -l JavaScript "$out/ax.js" $pid Scan >"$out/ax.txt" 2>&1
    grep -q "pressed Scan" "$out/ax.txt" && break
    sleep 2
done
head -60 "$out/ax.txt"
sleep 3
screencapture -x "$out/2-after-scan.png"
kill -0 $pid || { echo "the window closed after the scan"; exit 1; }
grep -q "big folder" "$out/ax.txt" && grep -q "pressed Scan" "$out/ax.txt" || { echo "the window does not show the folder"; exit 1; }
echo "window ok"
