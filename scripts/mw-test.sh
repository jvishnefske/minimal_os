#!/usr/bin/env bash
# Boot the middleware multicall binary `mw` as PID 1 (through an `init`
# symlink), let its init start its shell on the serial console, and drive
# the shell and the embedded coreutils applets with a script.
#
#   scripts/mw-test.sh ARCH MW [EMBASSY_DEMO]
#
# MW is the static *-unknown-linux-none `mw` executable for ARCH (middleware
# flake outputs `mw` and `mw-aarch64`). With EMBASSY_DEMO (apps-ARCH's
# bin/embassy-demo), the shell also runs embassy-demo's checks and drives its
# command loop through a pipe and a redirect. Exits 0 if every expected line
# appeared and the kernel powered off cleanly.
set -uo pipefail

arch=$1 mw=$2 embassy=${3:-}
cd "$(dirname "$0")/.." || exit 2
out=target/mos/$arch
mkdir -p "$out"

applets=(sh mount umount basename cat chmod chown cp cut date df dirname du echo env false head
    hostname id kill ln ls mkdir mktemp mv nproc printf pwd readlink realpath rm rmdir seq sleep
    sort stat sync tail tee touch tr true uname uniq wc whoami yes)
entries=("/bin/mw=$mw" "/sbin/init->../bin/mw")
for a in "${applets[@]}"; do entries+=("/bin/$a->mw"); done
if [[ -n $embassy ]]; then
    entries+=("/bin/embassy-demo=$embassy" '/etc/embassy-script:=echo redirected into embassy\nuptime\nquit\n')
fi
entries+=('/etc/mw-init.conf:=run=sh\nrespawn=never\n' '/etc/passwd:=root:x:0:0:root:/root:/bin/sh\n' '/etc/group:=root:x:0:\n' /tmp/ /root/)
cargo run --quiet --release -p xtask -- initramfs "$out/mw.cpio" "${entries[@]}" || exit 2

# SIGUSR2 asks mw init to power the machine off; the shell then exits so
# init does not have to wait out its shutdown grace period
# Every expected line below is something only a command's output contains,
# never the terminal's echo of the typed script.
script='echo hello from mw sh | tr a-z A-Z
uname -s -m
mkdir -p /tmp/a/b
echo some data > /tmp/a/b/file
cat /tmp/a/b/file | tr a-z A-Z
ls /tmp/a/b
cp /tmp/a/b/file /tmp/copy
wc -c /tmp/copy
seq 1 5 | sort -r | head -n 2 | tr "\n" " "
echo
cat /proc/mounts | head -n 3
id
date +%Y > /tmp/year
ls /bin | wc -l
false || echo recovered | tr a-z A-Z
'
# embassy-demo started by mw's shell: its own checks, then its command loop
# fed through a pipe and from a file
embassy_script='embassy-demo | tail -n 1 | tr a-z A-Z
echo echo piped into embassy | embassy-demo shell | tr a-z A-Z
embassy-demo shell < /etc/embassy-script | tr a-z A-Z
'
embassy_expect='EMBASSY-DEMO: ALL OK
PIPED INTO EMBASSY
EMBASSY-DEMO SHELL: END OF INPUT
REDIRECTED INTO EMBASSY
EMBASSY-DEMO SHELL: BYE'
[[ -n $embassy ]] && script+=$embassy_script
script+='kill -USR2 1
exit
'
log=$out/mw.log
fifo=$out/mw.in
rm -f "$fifo"
mkfifo "$fifo"
timeout "${MOS_TIMEOUT:-180}" scripts/qemu.sh "$arch" "$out/kernel" "$out/mw.cpio" "init=/sbin/init" <"$fifo" >"$log" 2>&1 &
qemu=$!
exec 3>"$fifo"
# type the script once the shell prompt is there, so that the terminal's
# echo of the input does not interleave with init's messages
for _ in $(seq 1 600); do
    grep -qF 'mw$ ' "$log" && break
    kill -0 "$qemu" 2>/dev/null || break
    sleep 0.2
done
printf '%s' "$script" >&3
wait "$qemu"
status=$?
exec 3>&-
rm -f "$fifo"
cat "$log"

fail=0
[[ $status == 0 ]] || { echo "FAIL: exit status $status" && fail=1; }
while IFS= read -r line; do
    grep -qF -- "$line" "$log" || { echo "FAIL: missing: $line" && fail=1; }
done <<EOF
mw init: base filesystems mounted, console adopted
HELLO FROM MW SH
Linux $arch
SOME DATA
10 /tmp/copy
5 4
proc /proc proc rw 0 0
uid=0(root) gid=0(root)
RECOVERED
mw init: shutting down (power off)
[mos] reboot: power off
${embassy:+$embassy_expect}
EOF
[[ $fail == 0 ]] && echo "mw-test $arch: ok"
exit "$fail"
