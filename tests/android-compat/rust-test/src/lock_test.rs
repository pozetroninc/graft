//! Test that proves fjall's database lock works across processes on Android.
//!
//! The parent opens a fjall database (acquiring its exclusive lock) and runs a
//! second copy of itself against the same path, which must fail with
//! `fjall::Error::Locked`. The parent then closes the database and runs
//! another child, which must now open it. The second step catches a lock that
//! reports `Locked` for every existing database, or one that is never
//! released.

use std::env;
use std::path::Path;
use std::process::{Child, Command, ExitCode};
use std::time::{Duration, Instant};

use graft::local::fjall_storage::{FjallStorage, FjallStorageErr};

/// How long a child may run before the test fails. Opening a database takes
/// well under a second; a child that is still running after this long is
/// treated as blocked on the lock.
const CHILD_TIMEOUT: Duration = Duration::from_secs(30);

/// How often the parent checks whether a child has exited.
const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(20);

const CHILD_EXPECT_LOCKED: &str = "--child-expect-locked";
const CHILD_EXPECT_OPEN: &str = "--child-expect-open";

/// Exit codes used by the child processes.
const CHILD_EXIT_OK: u8 = 0;
const CHILD_EXIT_WRONG_OUTCOME: u8 = 1;
const CHILD_EXIT_WRONG_ERROR: u8 = 2;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();

    match args.get(1).map(String::as_str) {
        None => run_parent(),
        Some(mode @ (CHILD_EXPECT_LOCKED | CHILD_EXPECT_OPEN)) if args.len() == 3 => {
            run_child(mode, Path::new(&args[2]))
        }
        Some(_) => {
            eprintln!(
                "usage: {} [{CHILD_EXPECT_LOCKED}|{CHILD_EXPECT_OPEN} <path>]",
                args[0]
            );
            ExitCode::from(CHILD_EXIT_WRONG_ERROR)
        }
    }
}

/// Child process: open the database at `db_path` and compare the outcome with
/// what the parent expects.
fn run_child(mode: &str, db_path: &Path) -> ExitCode {
    let expect_locked = mode == CHILD_EXPECT_LOCKED;
    eprintln!("[child] Opening database at {} ({mode})", db_path.display());

    match FjallStorage::open(db_path) {
        Ok(_) if expect_locked => {
            eprintln!("[child] FAIL: opened a database that another process holds open");
            ExitCode::from(CHILD_EXIT_WRONG_OUTCOME)
        }
        Ok(_) => {
            eprintln!("[child] PASS: opened the released database");
            ExitCode::from(CHILD_EXIT_OK)
        }
        Err(FjallStorageErr::FjallErr(fjall::Error::Locked)) if expect_locked => {
            eprintln!("[child] PASS: open failed with fjall::Error::Locked");
            ExitCode::from(CHILD_EXIT_OK)
        }
        Err(FjallStorageErr::FjallErr(fjall::Error::Locked)) => {
            eprintln!("[child] FAIL: database is still locked after the parent closed it");
            ExitCode::from(CHILD_EXIT_WRONG_OUTCOME)
        }
        Err(err) => {
            eprintln!("[child] FAIL: unexpected error (not a lock error): {err:?}");
            ExitCode::from(CHILD_EXIT_WRONG_ERROR)
        }
    }
}

fn run_parent() -> ExitCode {
    println!("=== File Lock Cross-Process Test ===");
    println!();

    match parent_checks() {
        Ok(()) => {
            println!();
            println!("=== Lock Test PASSED ===");
            ExitCode::SUCCESS
        }
        Err(detail) => {
            println!("[parent] FAIL: {detail}");
            println!();
            println!("=== Lock Test FAILED ===");
            ExitCode::FAILURE
        }
    }
}

fn parent_checks() -> Result<(), String> {
    // A fresh directory per run, removed when `temp_dir` is dropped, so
    // concurrent runs cannot delete or reuse each other's database.
    let temp_dir = tempfile::Builder::new()
        .prefix("graft-lock-test-")
        .tempdir()
        .map_err(|err| format!("could not create a temporary directory: {err}"))?;
    let db_path = temp_dir.path().join("db");

    println!(
        "[parent] Opening fjall database at {} (acquires lock)...",
        db_path.display()
    );
    let storage =
        FjallStorage::open(&db_path).map_err(|err| format!("could not open database: {err:?}"))?;
    println!("[parent] Database opened and lock acquired");

    println!("[parent] Spawning a child that must fail with Locked...");
    run_child_process(CHILD_EXPECT_LOCKED, &db_path)?;
    println!("[parent] PASS: child could not open the locked database");

    println!("[parent] Closing the database (releases lock)...");
    drop(storage);

    println!("[parent] Spawning a child that must open the database...");
    run_child_process(CHILD_EXPECT_OPEN, &db_path)?;
    println!("[parent] PASS: child opened the database after the lock was released");

    Ok(())
}

/// Runs this executable as a child in `mode` against `db_path` and requires it
/// to exit successfully within `CHILD_TIMEOUT`.
fn run_child_process(mode: &str, db_path: &Path) -> Result<(), String> {
    let self_exe = env::current_exe()
        .map_err(|err| format!("could not determine the test executable path: {err}"))?;

    // The child inherits stdout/stderr, so its output is interleaved with the
    // parent's and no pipe can fill up while the parent waits.
    let mut child = Command::new(&self_exe)
        .arg(mode)
        .arg(db_path)
        .spawn()
        .map_err(|err| format!("could not spawn child process: {err}"))?;

    let Some(exit_code) = wait_with_timeout(&mut child, CHILD_TIMEOUT)? else {
        // Best effort: the child may have exited since the last poll.
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!(
            "child ({mode}) did not exit within {} seconds; is it blocked on the lock?",
            CHILD_TIMEOUT.as_secs()
        ));
    };

    match exit_code {
        Some(code) if code == i32::from(CHILD_EXIT_OK) => Ok(()),
        Some(code) if code == i32::from(CHILD_EXIT_WRONG_OUTCOME) => Err(format!(
            "child ({mode}) saw the wrong lock state; the lock is NOT working"
        )),
        Some(code) if code == i32::from(CHILD_EXIT_WRONG_ERROR) => Err(format!(
            "child ({mode}) failed with an error other than Locked"
        )),
        Some(code) => Err(format!("child ({mode}) exited with unexpected code {code}")),
        None => Err(format!("child ({mode}) was terminated by a signal")),
    }
}

/// Waits up to `timeout` for `child` to exit. Returns `Ok(None)` on timeout,
/// otherwise the child's exit code (which is `None` if a signal killed it).
fn wait_with_timeout(child: &mut Child, timeout: Duration) -> Result<Option<Option<i32>>, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let status = child
            .try_wait()
            .map_err(|err| format!("could not wait for child process: {err}"))?;
        if let Some(status) = status {
            return Ok(Some(status.code()));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(CHILD_POLL_INTERVAL);
    }
}
