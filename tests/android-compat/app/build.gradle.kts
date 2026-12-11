plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("org.jetbrains.kotlin.plugin.compose")
}

// The API level native code is built for; build.sh reads the same property.
val graftMinSdk = (property("graft.minSdk") as String).toInt()

// The ABIs packaged in the APK, mapped to the Rust target build.sh needs for
// each. The JNI bridge must have been built for every packaged ABI; restrict
// the list with e.g. `-Pgraft.abis=x86_64` to build for an emulator only.
val rustTargetsByAbi = mapOf(
    "arm64-v8a" to "aarch64-linux-android",
    "x86_64" to "x86_64-linux-android",
)
val graftAbis = ((findProperty("graft.abis") as String?) ?: rustTargetsByAbi.keys.joinToString(","))
    .split(",")
    .map { it.trim() }
    .filter { it.isNotEmpty() }
require(graftAbis.isNotEmpty() && rustTargetsByAbi.keys.containsAll(graftAbis)) {
    "graft.abis must be a comma-separated subset of ${rustTargetsByAbi.keys}, got $graftAbis"
}

android {
    namespace = "com.graft.test"
    compileSdk = 35

    defaultConfig {
        applicationId = "com.graft.test"
        minSdk = graftMinSdk
        targetSdk = 35
        versionCode = 1
        versionName = "1.0"

        ndk {
            abiFilters += graftAbis
        }
    }

    buildFeatures {
        compose = true
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlinOptions {
        jvmTarget = "17"
    }
}

// Without the JNI bridge the APK still assembles, and then fails at runtime
// with UnsatisfiedLinkError on the ABIs that lack it. Fail the build instead.
val verifyJniLibs = tasks.register("verifyJniLibs") {
    val jniLibsDir = layout.projectDirectory.dir("src/main/jniLibs").asFile
    val abis = graftAbis
    val targets = rustTargetsByAbi
    doLast {
        val missing = abis.filter { !File(jniLibsDir, "$it/libgraft_android_jni.so").isFile }
        if (missing.isNotEmpty()) {
            val commands = missing.joinToString("\n") { "    TARGET=${targets[it]} ./build.sh --jni" }
            throw GradleException(
                "libgraft_android_jni.so has not been built for: ${missing.joinToString()}.\n" +
                    "Build it from tests/android-compat with:\n$commands\n" +
                    "or package fewer ABIs, e.g. -Pgraft.abis=x86_64."
            )
        }
    }
}
tasks.named("preBuild") { dependsOn(verifyJniLibs) }

dependencies {
    implementation("androidx.activity:activity-compose:1.9.3")
    implementation("androidx.compose.material3:material3:1.3.1")
    implementation("androidx.compose.ui:ui:1.7.6")
    implementation("androidx.compose.foundation:foundation:1.7.6")
}
