//! embassy on minimal_os: the embassy executor, timers and synchronisation
//! primitives on rust-std (`*-unknown-linux-none`), run as an ordinary
//! static program on the kernel.
//!
//! What it exercises underneath: embassy's std executor parks its thread on
//! a `Condvar` (a futex wait) and is woken by the pender (a futex wake, from
//! this thread or another); embassy-time's std driver is a second thread that
//! waits on a `Condvar` with a timeout (a futex wait with a deadline, read
//! against `CLOCK_MONOTONIC`); a third thread blocks in `read` on standard
//! input and hands lines to an async task.
//!
//! `embassy-demo` runs the checks below and prints one line each, then
//! `embassy-demo: all ok` and exits with status 0, or names the first
//! failure and exits with status 1.
//!
//! `embassy-demo shell` serves a small command loop on standard input
//! instead (`help` lists the commands) until `quit` or end of input.

#![forbid(unsafe_code)]

use std::io::BufRead;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Instant as StdInstant;

use embassy_executor::{Executor, Spawner};
use embassy_futures::select::{Either, select};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Ticker, Timer, with_timeout};

type Mutex = CriticalSectionRawMutex;

/// How far a timer may fire late before the check fails. Generous: QEMU's
/// TCG on a loaded host delivers ticks late, and the point is that timers
/// fire in order and not early, not that they are punctual.
const SLACK: Duration = Duration::from_millis(1500);

static NUMBERS: Channel<Mutex, u32, 4> = Channel::new();
static FROM_THREAD: Signal<Mutex, u32> = Signal::new();
static FINISHED: Channel<Mutex, (u32, Duration), 16> = Channel::new();
static LINE_READY: Signal<Mutex, ()> = Signal::new();
static RESULT: Signal<Mutex, Result<(), String>> = Signal::new();

fn check(name: &str, ok: bool, detail: String) -> Result<(), String> {
    if ok {
        println!("embassy-demo: {name}: ok ({detail})");
        Ok(())
    } else {
        Err(format!("{name}: {detail}"))
    }
}

/// A one-shot timer fires no earlier than asked, by both clocks.
async fn timer_check() -> Result<(), String> {
    let (t0, s0) = (Instant::now(), StdInstant::now());
    Timer::after_millis(50).await;
    let (e, s) = (t0.elapsed(), s0.elapsed());
    let ok = e >= Duration::from_millis(50) && s.as_millis() >= 50 && e < Duration::from_millis(50) + SLACK;
    check("timer", ok, format!("50 ms asked, {} ms by embassy, {} ms by std", e.as_millis(), s.as_millis()))
}

/// A ticker keeps its period: 20 ticks of 10 ms take at least 200 ms.
async fn ticker_check() -> Result<(), String> {
    let t0 = Instant::now();
    let mut ticker = Ticker::every(Duration::from_millis(10));
    for _ in 0..20 {
        ticker.next().await;
    }
    let e = t0.elapsed();
    let ok = e >= Duration::from_millis(200) && e < Duration::from_millis(200) + SLACK;
    check("ticker", ok, format!("20 ticks of 10 ms in {} ms", e.as_millis()))
}

#[embassy_executor::task]
async fn producer() {
    for n in 1..=100 {
        NUMBERS.send(n).await;
    }
}

/// A bounded channel between two tasks, with back-pressure (4 slots for
/// 100 values): every value arrives once, in order.
async fn channel_check(spawner: Spawner) -> Result<(), String> {
    spawner.spawn(producer().map_err(|e| format!("spawn: {e:?}"))?);
    let (mut sum, mut in_order, mut last) = (0u32, true, 0u32);
    for _ in 0..100 {
        let n = NUMBERS.receive().await;
        in_order &= n == last + 1;
        last = n;
        sum += n;
    }
    check("channel", sum == 5050 && in_order, format!("100 values through 4 slots, sum {sum}, in order {in_order}"))
}

/// A std thread wakes the parked executor: the signal comes from another
/// thread after a blocking sleep, so the executor's thread must be woken
/// out of its futex wait.
async fn thread_wake_check() -> Result<(), String> {
    let t0 = StdInstant::now();
    let worker = std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(30));
        FROM_THREAD.signal(42);
    });
    let v = with_timeout(Duration::from_secs(5), FROM_THREAD.wait()).await;
    let joined = worker.join().is_ok();
    let ms = t0.elapsed().as_millis();
    check("thread-wake", v == Ok(42) && joined && ms >= 30, format!("value {v:?} from a std thread after {ms} ms"))
}

/// Timeouts and selection: a future that never completes times out, and
/// the earlier of two timers wins a select.
async fn select_check() -> Result<(), String> {
    let t0 = Instant::now();
    let timed_out = with_timeout(Duration::from_millis(30), core::future::pending::<()>()).await.is_err();
    let first = matches!(select(Timer::after_millis(10), Timer::after_secs(10)).await, Either::First(()));
    let e = t0.elapsed();
    check(
        "select",
        timed_out && first && e < Duration::from_millis(40) + SLACK,
        format!("timeout {timed_out}, earlier timer first {first}, {} ms", e.as_millis()),
    )
}

#[embassy_executor::task(pool_size = 16)]
async fn sleeper(id: u32, start: Instant) {
    // 16 tasks asleep at once, due in the reverse of their spawn order
    Timer::at(start + delay_of(id)).await;
    FINISHED.send((id, start.elapsed())).await;
}

fn delay_of(id: u32) -> Duration {
    Duration::from_millis(u64::from(16 - id) * 5)
}

/// Sixteen tasks share the one executor and the one time driver: each
/// timer wakes its own task, none before it is due, and the last due is
/// the last to finish.
async fn tasks_check(spawner: Spawner) -> Result<(), String> {
    let start = Instant::now();
    for id in 0..16 {
        spawner.spawn(sleeper(id, start).map_err(|e| format!("spawn: {e:?}"))?);
    }
    let mut seen = [false; 16];
    let (mut early, mut last) = (Vec::new(), None);
    for _ in 0..16 {
        let (id, at) = FINISHED.receive().await;
        seen[id as usize] = true;
        if at < delay_of(id) {
            early.push(id);
        }
        last = Some(id);
    }
    let all = seen.iter().all(|s| *s);
    check("tasks", all && early.is_empty() && last == Some(0), format!("16 timers, all woke {all}, early {early:?}, last {last:?}"))
}

#[embassy_executor::task]
async fn checks(spawner: Spawner) {
    let result = async {
        timer_check().await?;
        ticker_check().await?;
        channel_check(spawner).await?;
        thread_wake_check().await?;
        select_check().await?;
        tasks_check(spawner).await
    }
    .await;
    RESULT.signal(result);
}

/// Standard input, one line at a time, from a std thread that blocks in
/// `read`: each line goes into a std channel and raises [`LINE_READY`] for
/// the async side; `None` at end of input.
fn spawn_reader() -> mpsc::Receiver<Option<String>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(l) = line else { break };
            if tx.send(Some(l)).is_err() {
                return;
            }
            LINE_READY.signal(());
        }
        let _ = tx.send(None);
        LINE_READY.signal(());
    });
    rx
}

/// The next line from the reader thread, waiting on [`LINE_READY`] while
/// there is none; `None` at end of input.
async fn next_line(rx: &mpsc::Receiver<Option<String>>) -> Option<String> {
    loop {
        match rx.try_recv() {
            Ok(line) => return line,
            Err(mpsc::TryRecvError::Disconnected) => return None,
            Err(mpsc::TryRecvError::Empty) => LINE_READY.wait().await,
        }
    }
}

/// The command loop of `embassy-demo shell`: each command is served by the
/// async task, so `sleep` waits on an embassy timer while the reader thread
/// stays blocked in `read`.
#[embassy_executor::task]
async fn shell(lines: mpsc::Receiver<Option<String>>, ticks: Arc<AtomicU32>) {
    let start = Instant::now();
    println!("embassy-demo shell: ready");
    loop {
        let Some(line) = next_line(&lines).await else {
            println!("embassy-demo shell: end of input");
            break;
        };
        let mut words = line.split_whitespace();
        match (words.next(), words.next()) {
            (None, _) => {}
            (Some("help"), _) => println!("commands: echo WORDS, sleep MS, uptime, ticks, quit"),
            (Some("echo"), _) => println!("{}", line.trim_start().strip_prefix("echo").unwrap_or("").trim()),
            (Some("sleep"), Some(ms)) => match ms.parse::<u64>() {
                Ok(ms) => {
                    let t0 = Instant::now();
                    Timer::after_millis(ms).await;
                    println!("slept {ms} ms ({} ms)", t0.elapsed().as_millis());
                }
                Err(_) => println!("sleep: not a number: {ms}"),
            },
            (Some("uptime"), _) => println!("up {} ms", start.elapsed().as_millis()),
            (Some("ticks"), _) => println!("ticks {}", ticks.load(Ordering::Relaxed)),
            (Some("quit"), _) => {
                println!("embassy-demo shell: bye");
                break;
            }
            (Some(cmd), _) => println!("{cmd}: unknown command"),
        }
    }
    RESULT.signal(Ok(()));
}

/// A background task that keeps running while the shell waits for input.
#[embassy_executor::task]
async fn heartbeat(ticks: Arc<AtomicU32>) {
    let mut ticker = Ticker::every(Duration::from_millis(100));
    loop {
        ticker.next().await;
        ticks.fetch_add(1, Ordering::Relaxed);
    }
}

#[embassy_executor::task]
async fn waiter(done: Arc<AtomicBool>, outcome: Arc<std::sync::Mutex<Option<Result<(), String>>>>) {
    let r = RESULT.wait().await;
    if let Ok(mut o) = outcome.lock() {
        *o = Some(r);
    }
    done.store(true, Ordering::Release);
}

fn main() {
    let shell_mode = std::env::args().nth(1).as_deref() == Some("shell");
    let done = Arc::new(AtomicBool::new(false));
    let outcome = Arc::new(std::sync::Mutex::new(None));
    let executor: &'static mut Executor = Box::leak(Box::new(Executor::new()));
    let (d, o) = (done.clone(), outcome.clone());
    executor.run_until(
        move |spawner| {
            spawner.spawn(waiter(d, o).expect("one waiter"));
            if shell_mode {
                let ticks = Arc::new(AtomicU32::new(0));
                let lines = spawn_reader();
                spawner.spawn(heartbeat(ticks.clone()).expect("one heartbeat"));
                spawner.spawn(shell(lines, ticks).expect("one shell"));
            } else {
                spawner.spawn(checks(spawner).expect("one checks task"));
            }
        },
        || done.load(Ordering::Acquire),
    );
    let result = outcome.lock().ok().and_then(|mut o| o.take());
    match result {
        Some(Ok(())) if shell_mode => {}
        Some(Ok(())) => println!("embassy-demo: all ok"),
        Some(Err(e)) => {
            println!("embassy-demo: FAIL {e}");
            std::process::exit(1);
        }
        None => {
            println!("embassy-demo: FAIL no result");
            std::process::exit(1);
        }
    }
}
