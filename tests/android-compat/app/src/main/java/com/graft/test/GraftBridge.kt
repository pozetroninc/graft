package com.graft.test

import android.util.Log
import java.io.File

/**
 * JNI bridge to the Graft Rust library.
 *
 * The native library (libgraft_android_jni.so) exports a single function
 * that runs the full VFS round-trip test suite and returns results as a string.
 */
object GraftBridge {
    init {
        System.loadLibrary("graft_android_jni")
    }

    /**
     * Run the Graft VFS test suite, creating its databases under [cacheDir]
     * (the app's cache directory; native code has no other writable temporary
     * directory). The native side runs the suite once per process and returns
     * the same result on later calls.
     *
     * Returns a multiline string with pass/fail results for each test. Throws
     * if the bridge itself fails.
     */
    external fun runTests(cacheDir: String): String?
}

/**
 * Runs the native suite at most once per process and caches its output, so
 * recreating the activity (e.g. on rotation) shows the first run's result
 * instead of starting another suite.
 */
object TestSuite {
    private var output: String? = null

    @Synchronized
    fun run(cacheDir: File): String {
        output?.let { return it }
        val result = try {
            GraftBridge.runTests(cacheDir.absolutePath)
                ?: "ERROR: the native test suite returned no result"
        } catch (e: Exception) {
            describe(e)
        } catch (e: LinkageError) {
            // The native library is missing from the APK or failed to load
            // (UnsatisfiedLinkError, ExceptionInInitializerError, ...).
            describe(e)
        }
        // Also log the result so it can be read without the screen:
        //   adb logcat -s GraftTest
        result.lineSequence().forEach { Log.i("GraftTest", it) }
        output = result
        return result
    }

    private fun describe(e: Throwable): String =
        "ERROR: ${e.javaClass.simpleName}: ${e.message}\n\n${e.stackTraceToString()}"
}
