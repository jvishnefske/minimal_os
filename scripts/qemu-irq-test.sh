#!/usr/bin/env bash
# Boot the kernel under QEMU and prove that console input reaches a blocked
# reader through the UART receive interrupt. Needs `scripts/build.sh ARCH`
# first.
#
#   scripts/qemu-irq-test.sh ARCH
#
# QEMU's serial input is a FIFO this script holds open, so the host decides
# when bytes arrive. How the test tells interrupt-driven input from polled
# input:
#
#   1. The bytes are sent only after the guest (/bin/irqtest) has printed a
#      marker and then been left alone for a second, so it is blocked in
#      read(), ppoll() or epoll_pwait() when they arrive. The guest checks
#      this itself: each wait must have lasted at least 500 ms.
#   2. /proc/interrupts must show the uart interrupt count rising, and the
#      bytes the interrupt handler took from the UART (RXB) must equal the
#      bytes sent, with none dropped.
#   3. The negative control: booted with mos.console_irq=off (the receive
#      interrupt stays disabled) the same kind of line is never delivered or
#      echoed, although at least 1000 timer interrupts pass while the guest
#      waits. The guest waits its full 3 s and the script checks it was
#      still waiting a second after the bytes were sent. Nothing polls the
#      console: without the interrupt there is no input.
set -uo pipefail

arch=$1
cd "$(dirname "$0")/.." || exit 2
out=target/mos/$arch
fail=0
tmp=$(mktemp -d)
qemu_pid=
name=
log=
ok=1
sent=0

# on any exit: stop the one job this script started (timeout passes the
# signal on to QEMU) and remove the FIFOs
trap '[[ -n $qemu_pid ]] && kill "$qemu_pid" 2>/dev/null; rm -rf "$tmp"' EXIT

bad() {
    local why=$1
    echo "FAIL $name: $why"
    ok=0
}

# start NAME "CMDLINE": boot in the background, serial input from fd 3
start() {
    local cmdline=$2
    name=$1 log=$out/$name.log ok=1 sent=0
    local fifo=$tmp/$name.fifo
    mkfifo "$fifo"
    # read-write: opening does not block, and QEMU never sees end of file
    exec 3<>"$fifo"
    : >"$log"
    timeout "${MOS_TIMEOUT:-120}" scripts/qemu.sh "$arch" "$out/kernel" "$out/test.cpio" "$cmdline" <"$fifo" >"$log" 2>&1 3>&- &
    qemu_pid=$!
}

# wait_for MARKER: until the guest has printed it (or QEMU is gone)
wait_for() {
    local marker=$1 i
    for ((i = 0; i < 600; i++)); do
        grep -qF -- "$marker" "$log" && return 0
        kill -0 "$qemu_pid" 2>/dev/null || break
        sleep 0.1
    done
    grep -qF -- "$marker" "$log" && return 0
    bad "never printed: $marker"
    return 1
}

# after MARKER LINE: once the guest has printed MARKER and has been blocked
# for a second, send LINE (and a newline) down the serial line
after() {
    local marker=$1 line=$2
    wait_for "$marker" || return 1
    sleep 1
    printf '%s\n' "$line" >&3
    sent=$((sent + ${#line} + 1))
}

# finish STATUS: wait for QEMU; expected substrings on stdin
finish() {
    local want=$1 status line
    wait "$qemu_pid"
    status=$?
    qemu_pid=
    exec 3>&-
    [[ $status == "$want" ]] || bad "exit status $status, expected $want"
    while IFS= read -r line; do
        grep -qF -- "$line" "$log" || bad "missing: $line"
    done
}

# counter NAME: the count on the line named NAME in the last
# /proc/interrupts dump of the log. A line is "LABEL: COUNT  NAME" (the
# totals) or "LABEL: COUNT  TRIGGER  NAME" (an interrupt line, TRIGGER being
# edge or level); the trigger is not part of the name.
counter() {
    local name=$1
    tr -d '\r' <"$log" | awk -v want="$name" '
        /^irqtest: (before|after)$/ { v = ""; next }
        {
            i = index($0, ":")
            if (!i) next
            rest = substr($0, i + 1)
            sub(/^ +/, "", rest)
            n = rest
            sub(/ .*/, "", n)
            label = rest
            sub(/^[0-9]+ +/, "", label)
            sub(/^(edge|level) +/, "", label)
            if (n ~ /^[0-9]+$/ && label == want) v = n
        }
        END { print v }'
}

verdict() {
    if [[ $ok == 1 ]]; then
        echo "PASS $name"
    else
        fail=1
        cat "$log"
    fi
}

# a reader blocked in read(), ppoll() and epoll_pwait() wakes on the interrupt
start irq-wake "init=/bin/irqtest -- wake"
after "irqtest: ready read" irq-read && after "irqtest: ready poll" irq-poll && after "irqtest: ready epoll" irq-epoll
finish 0 <<'EOF'
irqtest: read got "irq-read"
irqtest: poll got "irq-poll"
irqtest: epoll got "irq-epoll"
irqtest: uart irqs
[mos] power off: exit status 0
EOF
uart=$(counter uart) timer=$(counter timer) rxb=$(counter "uart bytes received") rxd=$(counter "uart bytes dropped")
spurious=$(counter spurious) unknown=$(counter unknown)
echo "irq-wake: uart=$uart timer=$timer rx_bytes=$rxb dropped=$rxd spurious=$spurious unknown=$unknown (sent $sent bytes)"
[[ -n $uart && $uart -gt 0 ]] || bad "no uart interrupts counted"
[[ -n $timer && $timer -gt 0 ]] || bad "no timer interrupts counted"
[[ $rxb == "$sent" ]] || bad "the UART handler received '$rxb' bytes, $sent were sent"
[[ $rxd == 0 ]] || bad "dropped bytes: '$rxd'"
[[ $spurious == 0 ]] || bad "spurious interrupts in a normal boot: '$spurious'"
[[ $unknown == 0 ]] || bad "interrupts on unknown lines in a normal boot: '$unknown'"
verdict

# the negative control: with the receive interrupt off the bytes never arrive
start irq-masked "mos.console_irq=off init=/bin/irqtest -- silent"
if after "irqtest: ready silent" never-seen; then
    # the bytes must sit in the UART while the guest still waits: a second
    # after sending them, the guest's 3 s wait must not be over
    sleep 1
    if grep -qF "irqtest: after" "$log" || ! kill -0 "$qemu_pid" 2>/dev/null; then
        bad "the guest stopped waiting before the bytes had been there for a second"
    fi
fi
finish 0 <<'EOF'
irqtest: silent: no input in
[mos] power off: exit status 0
EOF
grep -qF never-seen "$log" && bad "console input was delivered or echoed with the receive interrupt off"
uart=$(counter uart) spurious=$(counter spurious) unknown=$(counter unknown)
echo "irq-masked: $(tr -d '\r' <"$log" | grep -F 'irqtest: silent:' | tail -n 1)"
[[ $uart == 0 ]] || bad "uart interrupts with the receive interrupt off: '$uart'"
[[ $spurious == 0 && $unknown == 0 ]] || bad "spurious '$spurious' or unknown '$unknown' interrupts in a normal boot"
verdict

[[ $fail == 0 ]] && echo "qemu-irq-test $arch: ok"
exit "$fail"
