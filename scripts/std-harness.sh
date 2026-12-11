#!/usr/bin/env bash
# Run the example programs of jvishnefske/rust-std (static *-unknown-linux-none
# executables) on the kernel under QEMU and check what they print, with the
# expectations of rust-std's own harness (harness/tests/examples.rs).
#
#   scripts/std-harness.sh ARCH EXAMPLES_DIR [BUSYBOX]
#
# EXAMPLES_DIR holds the executables (`nix build .#rust-std-examples-ARCH`,
# bin/). BUSYBOX, if given, is a static busybox for ARCH, installed as the
# sh, echo, cat and kill that some examples spawn (rust-std's harness uses
# the host's). Each case boots the kernel once. Standard output and standard
# error both arrive on the serial console, so every expectation is matched
# against the combined text.
#
# With MOS_HOST=1 the same cases run on the host's Linux instead (x86_64
# natively, aarch64 under qemu-aarch64): the baseline to compare with.
# Expectations starting with "guest: " describe the guest's configuration
# (/etc, one CPU, no zoneinfo) and are skipped there.
#
# Prints one line per case and a summary; exits 1 if a case failed.
set -uo pipefail

arch=$1 examples=$2 busybox=${3:-}
cd "$(dirname "$0")/.." || exit 2
examples=$(realpath "$examples")
out=target/mos/$arch
host=${MOS_HOST:-}
log=$PWD/$out/std-harness${host:+-host}
mkdir -p "$log"

if [[ -n $host ]]; then
    hostdir=$(mktemp -d)
    trap 'rm -rf "$hostdir"' EXIT
    printf '1\n2\n39\n' >"$hostdir/stdin-ok"
    printf '1\nnope\n' >"$hostdir/stdin-bad"
    runner=()
    [[ $arch == "$(uname -m)" ]] || runner=("qemu-$arch")
else
    [[ $arch == x86_64 ]] && triple=x86_64-unknown-none || triple=aarch64-unknown-none-softfloat
    entries=("/bin/mos-run=target/$triple/release/mos-run")
    for f in "$examples"/*; do entries+=("/bin/$(basename "$f")=$f"); done
    if [[ -n $busybox ]]; then
        entries+=("/bin/busybox=$busybox" "/bin/sh->busybox" "/bin/echo->busybox" "/bin/cat->busybox" "/bin/kill->busybox")
    fi
    entries+=(
        '/etc/passwd:=root:x:0:0:root:/root:/bin/sh\n'
        '/etc/group:=root:x:0:\n'
        '/etc/hosts:=127.0.0.1 localhost\n::1 localhost\n'
        '/etc/stdin-ok:=1\n2\n39\n'
        '/etc/stdin-bad:=1\nnope\n'
        /tmp/ /root/
    )
    cargo run --quiet --release -p xtask -- initramfs "$out/std.cpio" "${entries[@]}" || exit 2
fi

pass=0 fail=0 failed=()

# Run one case on the host: the guest paths in the command are mapped to
# the examples and a scratch directory.
run_host() {
    local label=$1 env=$2 cmd=$3 stdin=/dev/null
    local -a words envw
    eval "words=($cmd)" # the commands are the literals below
    if [[ ${words[0]} == --stdin ]]; then
        stdin=$hostdir/${words[1]#/etc/}
        words=("${words[@]:2}")
    fi
    words=("${words[@]/#\/bin\//$examples/}")
    words=("${words[@]/#\/tmp\//$hostdir/}")
    read -ra envw <<<"$env"
    # the outer redirection silences bash's report of a child killed by a signal
    { (cd "$hostdir" && env -i PATH="$PATH" "${envw[@]}" timeout 60 "${runner[@]}" "${words[@]}" <"$stdin" >"$log/$label.log" 2>&1); } 2>/dev/null
}

# t LABEL STATUS "ENV WORDS" "PROGRAM AND ARGS"; expected substrings on stdin
t() {
    local label=$1 want=$2 env=$3 cmd=$4 status missing="" line
    if [[ -n $host ]]; then
        run_host "$label" "$env" "$cmd"
    else
        timeout "${MOS_TIMEOUT:-120}" scripts/qemu.sh "$arch" "$out/kernel" "$out/std.cpio" \
            "PATH=/bin $env init=/bin/mos-run -- $cmd" </dev/null >"$log/$label.log" 2>&1
    fi
    status=$?
    while IFS= read -r line; do
        if [[ $line == "guest: "* ]]; then
            [[ -n $host ]] && continue
            line=${line#guest: }
        fi
        [[ -z $line ]] && continue
        if ! grep -qF -- "$line" "$log/$label.log"; then missing=$line && break; fi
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

t hello 0 "" "/bin/hello" <<'EOF'
Hello, world!
sum of [1, 2, 3, 4, 5] = 15
EOF

t args-env 0 "RUST_STD_TEST=orig HOME=/from/env" '/bin/args-env one "two words"' <<'EOF'
args: ["one", "two words"]
RUST_STD_TEST=Ok("orig")
after set: "changed"
after remove: true
cwd absolute: true
cpu feature detected: true
home: Some("/from/env")
EOF

# with an empty $HOME: the /etc/passwd entry of the user
t args-env-passwd 0 "HOME=" "/bin/args-env" <<'EOF'
guest: home: Some("/root")
EOF

t fs 0 "" "/bin/fs /tmp/fs" <<'EOF'
lines: ["line one", "line two", "line three"]
seek+read: "one"
len=29 is_file=true is_dir=false
read_link: "hello.txt"
read_dir: ["b", "hello.txt", "link"]
missing: kind=NotFound msg=No such file or directory (os error 2)
stem=Some("libfoo.so") ext=Some("1")
components: [CurDir, Normal("a"), ParentDir, Normal("b"), Normal("c")]
join: /a/b.txt
canonicalize a/chain2: "a/hello.txt"
canonicalize a/./b/../chain2: "a/hello.txt"
canonicalize a/dirlink/: "a/b/c"
canonicalize a/dirlink/..: "a/b"
canonicalize a/dirlink/../../a//b/c/: NotFound
canonicalize a/abs/c/moved.txt: "a/b/c/moved.txt"
canonicalize a/hello.txt/: NotADirectory
canonicalize a/hello.txt/..: NotADirectory
canonicalize a/chain2/: NotADirectory
canonicalize a/dangling: NotFound
canonicalize a/loop1: FilesystemLoop
canonicalize a/missing/..: NotFound
canonicalize a/b/c/../../../a/b: "a/b"
canonicalize relative: Some("a/b/c/moved.txt")
canonicalize root: "/" empty: Err(NotFound)
cleaned up: true
EOF

t kcopy 0 "" "/bin/kcopy /tmp/kcopy" <<'EOF'
file->file: copied=300000 ok=true
file->file offset+take: copied=200000 ok=true
file->append: copied=300000 ok=true
file->devnull: copied=300000
pipe->pipe: copied=300000 ok=true
pipe->file: copied=300000 ok=true
child->file: copied=300000 ok=true
child status: exit status: 0
file->tcp: copied=300000 ok=true
file->unix->file: copied=300000 ok=true
EOF

t threads 0 "" "/bin/threads" <<'EOF'
mutex total: 80000
names: ["worker-0", "worker-1", "worker-2", "worker-3", "worker-4", "worker-5", "worker-6", "worker-7"]
main tls counter untouched: 0
main thread name: Some("main")
tls dtor ran: 1
mpsc received: 400 sum=619800
sync_channel sum: 1225
condvar ready: true
condvar timed out: true
rwlock: [0, 1, 2, 3]
scoped sum: 10
lazy: 10 45
once: init
parked and unparked
slept enough: true
parallelism > 0: true
pthread ids: stable=true distinct=true into=true
no stack leak: true
EOF

t process 7 "" "/bin/process" <<'EOF'
echo: status=exit status: 0 stdout="hello from echo\n"
sh: code=Some(3) stdout="out\n" stderr="err\n"
env+cwd: "bar\n/\n"
cat: "piped through cat" exit status: 0
spawn error: NotFound
killed: success=false code=None
EOF

t net 0 "" "/bin/net" <<'EOF'
tcp echo: "HELLO TCP\n"
tcp echo: "SECOND\n"
udp: "ping" from a: true
refused: ConnectionRefused
dns: Uncategorized
EOF

t resolve 0 "" "/bin/resolve localhost nonexistent.invalid a..b" <<'EOF'
localhost: Ok([127.0.0.1
nonexistent.invalid: Err(Uncategorized) failed to lookup address information
a..b: Err(Uncategorized) failed to lookup address information: Name does not resolve
EOF

t collections 0 "" "/bin/collections" <<'EOF'
("the", 3)
intersection: [5, 6, 7]
big: len=50000 v[400]=160000
alloc stress: kept=6667 big_sum=73400320
aligned box ok: true
EOF

# a panic with panic=abort ends in SIGABRT: 128 + 6
t panic 134 "" "/bin/panic" <<'EOF'
about to panic
panicked at examples/src/bin/panic.rs
index out of bounds: the len is 0 but the index is 11
EOF

t stdin 0 "" "--stdin /etc/stdin-ok /bin/stdin" <<'EOF'
total: 42
EOF

t stdin-bad 1 "" "--stdin /etc/stdin-bad /bin/stdin" <<'EOF'
Error: "bad number \"nope\"
EOF

t stack-overflow-main 134 "" "/bin/stack-overflow main" <<'EOF'
thread 'main' (
) has overflowed its stack
fatal runtime error: stack overflow
EOF

t stack-overflow-thread 134 "" "/bin/stack-overflow thread" <<'EOF'
thread 'deep' (
) has overflowed its stack
fatal runtime error: stack overflow
EOF

# other faults keep their default action: SIGSEGV, 128 + 11
t stack-overflow-segv 139 "" "/bin/stack-overflow segv" <<'EOF'
crashing: segv
EOF

t stack-overflow-kill 139 "" "/bin/stack-overflow kill" <<'EOF'
crashing: kill
EOF

# the guest has one CPU
t parallelism 0 "" "/bin/parallelism" <<'EOF'
guest: 1
EOF

t backtrace 0 "" "/bin/backtrace" <<'EOF'
status: true
frames > 3: true
has backtrace::inner_frame: true
has backtrace::outer_frame: true
has backtrace::main: true
has file:line: true
inner before outer: true
EOF

t backtrace-panic 134 "RUST_BACKTRACE=1" "/bin/backtrace panic" <<'EOF'
index out of bounds: the len is 0 but the index is 12
stack backtrace:
core::panicking::panic_bounds_check
: backtrace::panicking_frame
: backtrace::main
examples/src/bin/backtrace.rs:20:
EOF

t backtrace-full 134 "RUST_BACKTRACE=full" "/bin/backtrace panic" <<'EOF'
]::rt::lang_start_internal
]::start::start
 - _start
EOF

t unwind 134 "" "/bin/unwind" <<'EOF'
strategy unwind: false
boom at the bottom
EOF

# standard input is a file, as it is not a terminal in rust-std's harness
t clib 0 "CLIB_TEST=hello" "--stdin /etc/stdin-ok /bin/clib" <<'EOF'
isatty 0 errno 25
sysconf pagesize 4096
sysconf cpus>0 true
sysconf bogus -1 errno 22
syscall getpid true
getpid true
mmap 42 munmap 0
signal handled true
sem 3 waits
fork exec status 5 out "from-exec\n"
poll 1 revents 1
epoll 1 data 7
dl_iterate_phdr phnum>0 true
dl_iterate_phdr objects 1
getenv hello
getenv missing true
putenv put
fstat 0 size 5
statvfs 0 bsize>0 true
getmntent some true root true
eventfd 5
tcgetattr -1 errno 25
socket listen true accepting 1
math 2.718282 1024 0 0.785398 3
malloc realloc true calloc true memalign 0 0
pthread_mutex 0 16 0 0
strerror_r 0 No such file or directory short 34 No 
lseek 1 5 errno 9
getsockname 0 port>0 true peer -1
gmtime_r 2023-11-14 22:13:20 wday 2 yday 317 UTC
localtime_r posix 09:13 isdst 1 gmtoff 39600 AEDT
guest: localtime_r file 22:13 isdst 0 gmtoff 0 UTC
guest: gethostname mos
guest: getpwuid_r root 0 /root
guest: getpwnam uid 0
getpwuid_r small 34
guest: getgrgid_r root 0
EOF

t clib-more 0 "CLIB_MORE=1" "--stdin /etc/stdin-ok /bin/clib-more" <<'EOF'
strchr o, world strrchr orld strstr world strstr-miss NULL
strcmp -1 0 strncasecmp 0 strncpy [97, 98, 0, 0, 0, 85] strnlen 3 memchr 5
strerror No such file or directory strsignal Segmentation fault
ctype a true space true 7 true -1 0 toupper Q
strtol -31 rest z big true erange true strtoul 511
snprintf 78 [-42|   ab|ff  |003.1|Z|18446744073709551615|(null)|%|1.235e+04|0.0001|0x1234]
snprintf truncated 8 long-
fputs stdout
pthread_key main 7 thread 0 dtor 99 delete 0
pthread_rwlock 16 0 0
pthread_getattr_np main true thread (true, true) true
pthread_atfork log 11 child exit 42
files mkdir 0 rename 0 link 0 readlink 1 realpath true mkfifo 0 readdir [".", "..", "b", "c", "f", "l"] rmdir 0 missing -1 errno 2
session getsid true getpgid true ttyname_r 9 tcgetpgrp -1 errno 9
cfmakeraw iflag 0x0 lflag 0x0 cflag 0x30
lfs64 true 0 true
select 0 1 time true
getgrouplist first 12345 n true short -1 true
langinfo UTF-8 Wednesday Dec %a %b %e %H:%M:%S %Y
iconv open true copy true left 1 2big true other true
environ 1 popcount 64
sscanf 4 31 42 word! x n 17 none -1 stop 1 7
pthread_once ran 1 [0, 0, 0, 0] again 1
getauxval 4096 0 nanosleep 0 true
sched_setaffinity 0
flock 0 0 bad -1 9
ppoll 0 1 revents 1
if_nametoindex lo 1 none 0 19
sendmmsg 2 3 5 recvmmsg 2 one three
setuid 0 threads -1 11 fork child Some(0) joined 0
perror: No such file or directory
EOF

t sandbox 0 "" "/bin/sandbox" <<'EOF'
before open
open: ok
EOF

t fortify 0 "" "/bin/fortify" <<'EOF'
guard_set true
tcb_main true
tcb_thread true
memcpy 0123456789abcdef
strcat hello, world
snprintf 11 42-abcd
sprintf 4 beef
fdelt 0 15
EOF

for how in memcpy sprintf fdelt; do
    t "fortify-$how" 134 "" "/bin/fortify $how" <<'EOF'
*** buffer overflow detected ***: terminated
EOF
done

t time 0 "" "/bin/time" <<'EOF'
monotonic: true
realtime plausible: true
elapsed after sleep: true
thread clock: true
EOF

t smoke 0 "FOO=bar" "/bin/smoke" <<'EOF'
thread sum 6, main count 0
condvar 4
readdir ["f.txt", "link", "sub"]
canonicalize true
child status exit status: 7 out "child got \"ping\" FOO=Some(\"bar\")"
sh Some(3) "via PATH\n"
missing Err(NotFound)
tcp echo "hello"
udp6 Ok(1)
localhost Ok(
unix pair "uds"
EOF

echo "std-harness $arch${host:+ (host Linux)}: $pass passed, $fail failed${failed:+ (${failed[*]})}"
[[ $fail == 0 ]]
