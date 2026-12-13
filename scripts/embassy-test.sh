#!/usr/bin/env bash
# Run apps/embassy-demo (embassy's executor, timers and channels on
# rust-std) on the kernel under QEMU:
#
#   checks         the program's own checks (timers, a ticker, a bounded
#                  channel, a std thread waking the executor, timeouts and
#                  select, 16 tasks on one time driver)
#   shell-file     its command loop with standard input from a file
#   shell-console  its command loop on the serial console, typed from the
#                  host: input arrives through the UART receive interrupt
#                  to a std thread blocked in read(2) while the executor
#                  waits on its timers
#
#   scripts/embassy-test.sh ARCH APPS_DIR
#
# APPS_DIR holds the executables (`nix build .#apps-ARCH`, bin/). Prints one
# line per case and a summary; exits 1 if a case failed.
set -uo pipefail

arch=$1 apps=$2
cd "$(dirname "$0")/.." || exit 2
apps=$(realpath "$apps")
out=target/mos/$arch
log=$PWD/$out/embassy-test
mkdir -p "$log"
[[ $arch == x86_64 ]] && triple=x86_64-unknown-none || triple=aarch64-unknown-none-softfloat

script='help
echo hello from embassy
sleep 300
ticks
uptime
nope
quit
'
entries=(
    "/bin/mos-run=target/$triple/release/mos-run"
    "/bin/embassy-demo=$apps/embassy-demo"
    "/etc/embassy-script:=${script//$'\n'/\\n}"
    /tmp/
)
cargo run --quiet --release -p xtask -- initramfs "$out/embassy.cpio" "${entries[@]}" || exit 2

pass=0 fail=0 failed=()

# verdict LABEL STATUS WANT: compare the exit status and look for every
# expected line (on standard input) in the case's log; a line starting
# with "=" must match a whole line of the log
verdict() {
    local label=$1 status=$2 want=$3 missing="" line
    while IFS= read -r line; do
        [[ -z $line ]] && continue
        if [[ $line == =* ]]; then
            tr -d '\r' <"$log/$label.log" | grep -qxF -- "${line#=}" || { missing=$line && break; }
        elif ! grep -qF -- "$line" "$log/$label.log"; then
            missing=$line && break
        fi
    done
    if [[ $status == "$want" && -z $missing ]]; then
        pass=$((pass + 1))
        printf 'PASS %s\n' "$label"
    else
        fail=$((fail + 1))
        failed+=("$label")
        if [[ $status != "$want" ]]; then
            printf 'FAIL %s: exit status %s, expected %s\n' "$label" "$status" "$want"
        else
            printf 'FAIL %s: missing %s\n' "$label" "$missing"
        fi
    fi
}

# boot CMDLINE LABEL: one boot with standard input from /dev/null
boot() {
    local cmdline=$1 label=$2
    timeout "${MOS_TIMEOUT:-120}" scripts/qemu.sh "$arch" "$out/kernel" "$out/embassy.cpio" "$cmdline" </dev/null >"$log/$label.log" 2>&1
}

boot "init=/bin/mos-run -- /bin/embassy-demo" checks
verdict checks $? 0 <<'EOF'
embassy-demo: timer: ok
embassy-demo: ticker: ok
embassy-demo: channel: ok
embassy-demo: thread-wake: ok
embassy-demo: select: ok
embassy-demo: tasks: ok
embassy-demo: all ok
[run] exit code=0
[mos] power off: exit status 0
EOF

# Lines only a command's output contains, never the console's echo of the
# typed script.
shell_expect='embassy-demo shell: ready
commands: echo WORDS, sleep MS, uptime, ticks, quit
=hello from embassy
slept 300 ms
ticks
up
nope: unknown command
embassy-demo shell: bye
[run] exit code=0
[mos] power off: exit status 0'

boot "init=/bin/mos-run -- --stdin /etc/embassy-script /bin/embassy-demo shell" shell-file
verdict shell-file $? 0 <<<"$shell_expect"

# The console case types the script once the program is ready, as a
# terminal user would, so the kernel's tty sees it arrive byte by byte.
fifo=$out/embassy.in
rm -f "$fifo"
mkfifo "$fifo"
timeout "${MOS_TIMEOUT:-120}" scripts/qemu.sh "$arch" "$out/kernel" "$out/embassy.cpio" \
    "init=/bin/mos-run -- /bin/embassy-demo shell" <"$fifo" >"$log/shell-console.log" 2>&1 &
qemu=$!
exec 3>"$fifo"
for _ in $(seq 1 600); do
    grep -qF 'embassy-demo shell: ready' "$log/shell-console.log" && break
    kill -0 "$qemu" 2>/dev/null || break
    sleep 0.2
done
printf '%s' "$script" >&3
wait "$qemu"
status=$?
exec 3>&-
rm -f "$fifo"
verdict shell-console "$status" 0 <<<"$shell_expect"

printf 'embassy-test %s: %d passed, %d failed%s\n' "$arch" "$pass" "$fail" "${failed:+ (${failed[*]})}"
[[ $fail == 0 ]]
