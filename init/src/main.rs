#![no_std]
#![no_main]

mod syscall;
mod console;
mod net;
mod command;
mod telemetry;
mod rt;

use embassy_executor::Executor;
use static_cell::StaticCell;

// ---------------------------------------------------------------------------
// Filesystem mounting
// ---------------------------------------------------------------------------

/// Create a directory at `path` (null-terminated) using the mkdirat syscall.
/// Errors are silently ignored (the directory may already exist).
fn mkdirat(path: *const u8, mode: u32) {
    const SYS_MKDIRAT: usize = 34;
    unsafe {
        syscall::syscall3(SYS_MKDIRAT, syscall::AT_FDCWD as usize, path as usize, mode as usize);
    }
}

/// Mount essential virtual filesystems required by a Linux userspace.
///
/// Mounts:
/// - `proc`     on `/proc`
/// - `sysfs`    on `/sys`
/// - `devtmpfs` on `/dev`
///
/// Mount points are created if they do not already exist. Errors from both
/// mkdir and mount are silently ignored -- some filesystems may already be
/// mounted by the kernel before init runs.
fn mount_filesystems() {
    // Ensure mount points exist (ignore errors if they already do).
    mkdirat(b"/proc\0".as_ptr(), 0o755);
    mkdirat(b"/sys\0".as_ptr(), 0o755);
    mkdirat(b"/dev\0".as_ptr(), 0o755);

    // Mount proc on /proc
    syscall::mount(
        b"proc\0".as_ptr(),
        b"/proc\0".as_ptr(),
        b"proc\0".as_ptr(),
        syscall::MS_NOSUID | syscall::MS_NODEV | syscall::MS_NOEXEC,
        core::ptr::null(),
    );

    // Mount sysfs on /sys
    syscall::mount(
        b"sysfs\0".as_ptr(),
        b"/sys\0".as_ptr(),
        b"sysfs\0".as_ptr(),
        syscall::MS_NOSUID | syscall::MS_NODEV | syscall::MS_NOEXEC,
        core::ptr::null(),
    );

    // Mount devtmpfs on /dev
    syscall::mount(
        b"devtmpfs\0".as_ptr(),
        b"/dev\0".as_ptr(),
        b"devtmpfs\0".as_ptr(),
        syscall::MS_NOSUID,
        core::ptr::null(),
    );
}

// ---------------------------------------------------------------------------
// Embassy async tasks
// ---------------------------------------------------------------------------

#[embassy_executor::task]
async fn console_task() {
    // Run the interactive console prompt.
    // This blocks in a loop reading from stdin.
    console::run_console_prompt();
}

#[embassy_executor::task]
async fn command_server_task() {
    // Run TCP command server on port 5555.
    net::run_command_server(5555);
}

#[embassy_executor::task]
async fn telemetry_server_task() {
    // Run TCP telemetry server on port 5556.
    net::run_telemetry_server(5556);
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn _start() -> ! {
    // 1. Mount essential filesystems
    mount_filesystems();

    // 2. Initialize console
    console::init();

    // 3. Print boot banner
    kprintln!("===================================");
    kprintln!("  minimal-os 0.1.0 (aarch64)");
    kprintln!("  Raspberry Pi Init System");
    kprintln!("===================================");
    kprintln!("");

    // 4. Initialize networking
    kprint!("Initializing network... ");
    match net::init_network() {
        Ok(()) => kprintln!("ok"),
        Err(e) => kprintln!("failed ({})", e),
    }

    // 5. Start Embassy executor with tasks
    static EXECUTOR: StaticCell<Executor> = StaticCell::new();
    let executor = EXECUTOR.init(Executor::new());
    executor.run(|spawner| {
        spawner.spawn(console_task()).unwrap();
        spawner.spawn(command_server_task()).unwrap();
        spawner.spawn(telemetry_server_task()).unwrap();
    })
}

// ---------------------------------------------------------------------------
// Panic handler
// ---------------------------------------------------------------------------

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    kprintln!("\n!!! KERNEL PANIC !!!");
    kprintln!("{}", info);
    // Halt -- wait-for-event in a loop (low power on aarch64).
    loop {
        unsafe { core::arch::asm!("wfe") };
    }
}
