//! JNI bridge for the Graft Android test app.
//!
//! Exposes a single JNI function that runs the full VFS round-trip test suite
//! and returns results as a string to Kotlin.
//!
//! The suite runs at most once per process: every runtime it creates registers
//! a SQLite VFS that is never unregistered, so rerunning it (for example when
//! the activity is recreated) would leak another set of runtimes and open
//! databases. Later calls return the cached result.

extern crate static_assertions;

use std::any::Any;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use graft::core::commit_hash::CommitHash;
use graft::core::page::Page;
use graft::core::page_count::PageCount;
use graft::core::{CommitHashBuilder, LogId};
use graft::local::fjall_storage::FjallStorage;
use graft::remote::{Remote, RemoteConfig};
use graft::rt::runtime::Runtime;
use graft::{lsn, pageidx};
use graft_sqlite::vfs::GraftVfs;
use jni::JNIEnv;
use jni::objects::{JObject, JString};
use jni::sys::jstring;
use rusqlite::Connection;
use sqlite_plugin::vfs::{RegisterOpts, register_static};

/// The suite's output, computed by the first call into the bridge.
static SUITE_OUTPUT: OnceLock<String> = OnceLock::new();

/// Name of the directory, inside the app's cache directory, that holds the
/// suite's databases. It is emptied when the suite starts.
const TEMP_ROOT_NAME: &str = "graft-test";

struct TestRuntime {
    runtime: Runtime,
    remote: Arc<Remote>,
    vfs_name: Option<CString>,
    temp_root: PathBuf,
}

impl TestRuntime {
    fn new_memory(temp_root: &Path) -> Self {
        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        Self::with_remote(remote, temp_root)
    }

    fn with_remote(remote: Arc<Remote>, temp_root: &Path) -> Self {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        // An app process has no TMPDIR, so the platform temporary directory is
        // /data/local/tmp, which an app cannot write to. Create the database
        // under the app's cache directory instead. The registered VFS keeps
        // the storage open for the life of the process; the directory is
        // removed when the next process starts the suite.
        let storage_dir = tempfile::Builder::new()
            .prefix("db-")
            .tempdir_in(temp_root)
            .expect("failed to create a database directory in the app cache")
            .keep();
        let storage = Arc::new(FjallStorage::open(&storage_dir).unwrap());
        let runtime = Runtime::new(tokio_rt.handle().clone(), remote.clone(), storage, None);

        // The runtime must outlive the VFS registered against it, which is
        // never unregistered, so leak it. The suite runs once per process.
        std::mem::forget(tokio_rt);

        TestRuntime {
            runtime,
            remote,
            vfs_name: None,
            temp_root: temp_root.to_path_buf(),
        }
    }

    fn spawn_peer(&self) -> Self {
        Self::with_remote(self.remote.clone(), &self.temp_root)
    }

    fn ensure_vfs(&mut self) -> &str {
        let runtime = &self.runtime;
        let vfs_name = self.vfs_name.get_or_insert_with(|| {
            let mut bytes = [0u8; 16];
            for byte in bytes.iter_mut() {
                *byte = rand::random::<u8>() % 26 + b'a';
            }
            let name = CString::new(bytes.to_vec()).unwrap();
            register_static(
                name.clone(),
                GraftVfs::new(runtime.clone()),
                RegisterOpts { make_default: false },
            )
            .expect("failed to register VFS");
            name
        });
        vfs_name.to_str().unwrap()
    }

    fn open_sqlite(&mut self, dbname: &str, remote: Option<LogId>) -> Connection {
        let vfs = self.ensure_vfs();
        let conn = Connection::open(format!("file:{dbname}?vfs={vfs}")).unwrap();
        if let Some(remote) = remote {
            conn.pragma(None, "graft_clone", remote.serialize(), |_| Ok(()))
                .unwrap();
        }
        conn
    }
}

fn graft_pragma(conn: &Connection, suffix: &str) {
    let pragma = format!("graft_{suffix}");
    conn.pragma_query(None, &pragma, |_| Ok(())).unwrap();
}

fn run_test(name: &str, f: impl FnOnce() -> Result<String, String>) -> (bool, String) {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(Ok(detail)) => (true, format!("[PASS] {name}: {detail}")),
        Ok(Err(detail)) => (false, format!("[FAIL] {name}: {detail}")),
        Err(payload) => (
            false,
            format!("[FAIL] {name}: panic: {}", panic_message(payload.as_ref())),
        ),
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
    if let Some(message) = payload.downcast_ref::<&str>() {
        message
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message
    } else {
        "unknown panic payload"
    }
}

/// Empties and recreates the directory that holds the suite's databases.
fn prepare_temp_root(cache_dir: &Path) -> Result<PathBuf, String> {
    let temp_root = cache_dir.join(TEMP_ROOT_NAME);
    match std::fs::remove_dir_all(&temp_root) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("failed to clear {}: {err}", temp_root.display())),
    }
    std::fs::create_dir_all(&temp_root)
        .map_err(|err| format!("failed to create {}: {err}", temp_root.display()))?;
    Ok(temp_root)
}

fn run_all_tests(cache_dir: &Path) -> String {
    let mut lines = vec!["=== Graft Android VFS Test ===".to_string(), String::new()];

    let temp_root = match prepare_temp_root(cache_dir) {
        Ok(temp_root) => temp_root,
        Err(detail) => {
            lines.push(format!("[FAIL] Prepare temporary directory: {detail}"));
            lines.push(String::new());
            lines.push("SOME TESTS FAILED".into());
            return lines.join("\n");
        }
    };
    let temp_root = temp_root.as_path();

    let mut passed = 0u32;
    let mut total = 0u32;

    // Test 1: Basic VFS round-trip
    {
        let (ok, line) = run_test("VFS basic round-trip", || {
            let mut rt = TestRuntime::new_memory(temp_root);
            let conn = rt.open_sqlite("basic", None);
            conn.execute_batch(
                "CREATE TABLE t (id INTEGER PRIMARY KEY, val TEXT);
                 INSERT INTO t VALUES (1, 'hello');
                 INSERT INTO t VALUES (2, 'world');
                 INSERT INTO t VALUES (3, 'graft');",
            )
            .map_err(|e| e.to_string())?;

            let count: i64 = conn
                .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
                .map_err(|e| e.to_string())?;
            if count != 3 {
                return Err(format!("expected 3, got {count}"));
            }

            let val: String = conn
                .query_row("SELECT val FROM t WHERE id=2", [], |r| r.get(0))
                .map_err(|e| e.to_string())?;
            if val != "world" {
                return Err(format!("expected 'world', got '{val}'"));
            }

            Ok("3 rows inserted and read back".into())
        });
        if ok {
            passed += 1;
        }
        total += 1;
        lines.push(line);
    }

    // Test 2: Push/pull sync
    {
        let (ok, line) = run_test("Push/pull sync", || {
            let remote = LogId::random();
            let mut rt1 = TestRuntime::new_memory(temp_root);
            let conn1 = rt1.open_sqlite("sync1", Some(remote.clone()));
            conn1
                .execute_batch(
                    "CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance REAL);
                 INSERT INTO accounts VALUES (1, 100.0);
                 INSERT INTO accounts VALUES (2, 200.0);",
                )
                .map_err(|e| e.to_string())?;
            graft_pragma(&conn1, "push");

            let mut rt2 = rt1.spawn_peer();
            let conn2 = rt2.open_sqlite("sync2", Some(remote));
            graft_pragma(&conn2, "pull");

            let bal: f64 = conn2
                .query_row("SELECT balance FROM accounts WHERE id=2", [], |r| r.get(0))
                .map_err(|e| e.to_string())?;
            if bal != 200.0 {
                return Err(format!("expected 200.0, got {bal}"));
            }

            Ok("data synced between two nodes".into())
        });
        if ok {
            passed += 1;
        }
        total += 1;
        lines.push(line);
    }

    // Test 3: CommitHash generation and verification
    {
        let (ok, line) = run_test("CommitHash generation and verification", || {
            let log = LogId::random();
            let lsn = lsn!(1);
            let vol_pages = PageCount::new(9);
            let commit_pages = PageCount::new(3);

            let page1 = Page::test_filled(0x11);
            let page2 = Page::test_filled(0x22);
            let page3 = Page::test_filled(0x33);

            let build = |middle: &Page| {
                let mut builder = CommitHashBuilder::new(log.clone(), lsn, vol_pages, commit_pages);
                builder.write_page(pageidx!(1), &page1);
                builder.write_page(pageidx!(5), middle);
                builder.write_page(pageidx!(9), &page3);
                builder.build()
            };

            let hash1 = build(&page2);
            if hash1 != build(&page2) {
                return Err("same inputs should produce the same hash".into());
            }
            if hash1 == build(&Page::test_filled(0xFF)) {
                return Err("different data should produce a different hash".into());
            }

            // The base58 encoding must decode back to the same hash.
            let encoded = hash1.pretty();
            let decoded: CommitHash = encoded
                .parse()
                .map_err(|err| format!("failed to parse '{encoded}': {err}"))?;
            if decoded != hash1 {
                return Err(format!("'{encoded}' decoded to a different hash"));
            }
            if build(&Page::test_filled(0xFF)).pretty() == encoded {
                return Err("different hashes should encode differently".into());
            }

            Ok("hash determinism, tamper detection, and serialization".into())
        });
        if ok {
            passed += 1;
        }
        total += 1;
        lines.push(line);
    }

    // Test 4: SQLite data integrity across push/pull
    {
        let (ok, line) = run_test("SQLite data integrity across push/pull", || {
            let remote_log = LogId::random();
            let mut rt = TestRuntime::new_memory(temp_root);
            let conn = rt.open_sqlite("integrity", Some(remote_log.clone()));

            conn.execute_batch(
                "PRAGMA journal_mode = MEMORY;
                 CREATE TABLE data (id INTEGER PRIMARY KEY, payload TEXT NOT NULL);",
            )
            .map_err(|e| e.to_string())?;

            // Insert enough rows to span multiple pages
            for i in 0..100 {
                conn.execute(
                    "INSERT INTO data VALUES (?1, ?2)",
                    rusqlite::params![i, "x".repeat(150)],
                )
                .map_err(|e| e.to_string())?;
            }
            graft_pragma(&conn, "push");

            let mut rt2 = rt.spawn_peer();
            let conn2 = rt2.open_sqlite("integrity_peer", Some(remote_log));
            graft_pragma(&conn2, "pull");

            let count: i64 = conn2
                .query_row("SELECT COUNT(*) FROM data", [], |r| r.get(0))
                .map_err(|e| e.to_string())?;
            if count != 100 {
                return Err(format!("expected 100 rows, got {count}"));
            }

            let payload: String = conn2
                .query_row("SELECT payload FROM data WHERE id = 50", [], |r| r.get(0))
                .map_err(|e| e.to_string())?;
            if payload != "x".repeat(150) {
                return Err("payload mismatch".into());
            }

            Ok(format!("{count} rows verified after push/pull"))
        });
        if ok {
            passed += 1;
        }
        total += 1;
        lines.push(line);
    }

    lines.push(String::new());
    lines.push(format!("Results: {passed}/{total} tests passed"));
    if passed == total {
        lines.push("ALL TESTS PASSED".into());
    } else {
        lines.push("SOME TESTS FAILED".into());
    }

    lines.join("\n")
}

/// Raises a Java `RuntimeException`, unless an exception is already pending.
fn throw_runtime_exception(env: &mut JNIEnv, message: &str) {
    if !env.exception_check().unwrap_or(true) {
        // If throwing fails there is nothing further to do: the caller still
        // receives null.
        let _ = env.throw_new("java/lang/RuntimeException", message);
    }
}

/// Runs the suite on first use and returns its output. Returns an error
/// message if the arguments cannot be read or the suite itself panics.
fn suite_output(env: &mut JNIEnv, cache_dir: &JString) -> Result<&'static str, String> {
    if let Some(output) = SUITE_OUTPUT.get() {
        return Ok(output);
    }

    let cache_dir: String = env
        .get_string(cache_dir)
        .map_err(|err| format!("failed to read the cache directory argument: {err}"))?
        .into();

    let output = std::panic::catch_unwind(|| {
        SUITE_OUTPUT.get_or_init(|| {
            // Initialize precept (no-op dispatcher for test)
            let _ = precept::init(&precept::dispatch::noop::NoopDispatch);
            precept::fault::disable_all();
            run_all_tests(Path::new(&cache_dir))
        })
    })
    .map_err(|payload| format!("test suite panicked: {}", panic_message(payload.as_ref())))?;
    Ok(output)
}

/// JNI entry point called from Kotlin: `GraftBridge.runTests(cacheDir)`.
///
/// `cacheDir` is the app's cache directory (`Context.getCacheDir()`); the
/// suite creates its databases beneath it. Returns a string with the test
/// results, or null with a Java exception pending if the bridge itself fails.
/// Nothing here may panic: unwinding out of an `extern "system"` function
/// aborts the process.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_graft_test_GraftBridge_runTests(
    mut env: JNIEnv,
    _this: JObject,
    cache_dir: JString,
) -> jstring {
    let output = match suite_output(&mut env, &cache_dir) {
        Ok(output) => output,
        Err(message) => {
            throw_runtime_exception(&mut env, &message);
            return std::ptr::null_mut();
        }
    };

    match env.new_string(output) {
        Ok(java_string) => java_string.into_raw(),
        Err(err) => {
            // An allocation failure leaves its own exception pending
            // (e.g. OutOfMemoryError); keep it and return null.
            throw_runtime_exception(&mut env, &format!("failed to create result string: {err}"));
            std::ptr::null_mut()
        }
    }
}
