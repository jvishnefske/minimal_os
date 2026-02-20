#![no_std]
#![no_main]

mod syscall;
mod console;
mod net;
mod command;
mod telemetry;

use embassy_executor::Executor;
use static_cell::StaticCell;

// ---------------------------------------------------------------------------
// Entry point (PID 1)
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn _start() -> ! {
    // 1. Mount essential virtual filesystems
    mount_filesystems();

    // 2. Initialize console (open /dev/console, set up fd 0/1/2)
    console::init();

    // 3. Print boot banner
    kprintln!("===================================");
    kprintln!("  minimal-os 0.1.0 (aarch64)");
    kprintln!("  Raspberry Pi Init System");
    kprintln!("===================================");
    kprintln!();

    // 4. Initialize networking
    kprint!("Initializing network... ");
    match net::init_network() {
        Ok(()) => kprintln!("ok"),
        Err(e) => kprintln!("failed ({})", e),
    }

    // 5. Start Embassy executor with async tasks
    static EXECUTOR: StaticCell<Executor> = StaticCell::new();
    let executor = EXECUTOR.init(Executor::new());
    executor.run(|spawner| {
        spawner.spawn(console_task()).unwrap();
        spawner.spawn(command_server_task()).unwrap();
        spawner.spawn(telemetry_server_task()).unwrap();
    })
}

// ---------------------------------------------------------------------------
// Filesystem mounting
// ---------------------------------------------------------------------------

/// Mount /proc, /sys, and /dev so that telemetry and device access work.
fn mount_filesystems() {
    // Create mount points (best effort — they may already exist in the initrd).
    mkdirat(b"/proc\0");
    mkdirat(b"/sys\0");
    mkdirat(b"/dev\0");

    // mount -t proc proc /proc
    syscall::mount(
        b"proc\0".as_ptr(),
        b"/proc\0".as_ptr(),
        b"proc\0".as_ptr(),
        syscall::MS_NOSUID | syscall::MS_NODEV | syscall::MS_NOEXEC,
        core::ptr::null(),
    );

    // mount -t sysfs sysfs /sys
    syscall::mount(
        b"sysfs\0".as_ptr(),
        b"/sys\0".as_ptr(),
        b"sysfs\0".as_ptr(),
        syscall::MS_NOSUID | syscall::MS_NODEV | syscall::MS_NOEXEC,
        core::ptr::null(),
    );

    // mount -t devtmpfs devtmpfs /dev
    syscall::mount(
        b"devtmpfs\0".as_ptr(),
        b"/dev\0".as_ptr(),
        b"devtmpfs\0".as_ptr(),
        syscall::MS_NOSUID,
        core::ptr::null(),
    );
}

/// Create a directory (best effort, ignore errors).
fn mkdirat(path: *const u8) {
    // SYS_MKDIRAT = 34 on aarch64
    unsafe {
        syscall::syscall3(34, syscall::AT_FDCWD as usize, path as usize, 0o755);
    }
}

// ---------------------------------------------------------------------------
// Embassy async tasks
// ---------------------------------------------------------------------------

#[embassy_executor::task]
async fn console_task() {
    console::run_console_prompt();
}

#[embassy_executor::task]
async fn command_server_task() {
    net::run_command_server(5555);
}

#[embassy_executor::task]
async fn telemetry_server_task() {
    net::run_telemetry_server(5556);
}

// ---------------------------------------------------------------------------
// Panic handler
// ---------------------------------------------------------------------------

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    kprintln!();
    kprintln!("!!! KERNEL PANIC !!!");
    kprintln!("{}", info);
    loop {
        // Low-power wait on aarch64 — halts the core until an event.
        unsafe { core::arch::asm!("wfe") };
    }
}
