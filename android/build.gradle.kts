plugins { id("com.android.application") version "9.2.1" }

val core = file(System.getenv("LUMEN_CORE_ROOT") ?: "..").canonicalFile
val nativeOut = file(System.getenv("CARGO_TARGET_DIR") ?: core.resolve("target"))
android {
    namespace = "org.lumen"
    compileSdk = 35
    ndkVersion = "27.1.12297006"
    defaultConfig {
        minSdk = 35
        targetSdk = 35
        versionCode = 3 // Leave it. Android takes an older app back only with the same code, or the pairings are lost.
        versionName = "0.11"
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
        ndk { abiFilters += listOf("arm64-v8a", "x86_64") }
        externalNativeBuild.cmake {
            arguments += listOf("-DCORE=$core", "-DRUST_LIBS=$nativeOut", "-DANDROID_SUPPORT_FLEXIBLE_PAGE_SIZES=ON")
        }
    }
    externalNativeBuild.cmake {
        path = file("CMakeLists.txt")
        version = "3.22.1"
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}
dependencies {
    implementation("androidx.core:core-ktx:1.15.0")
    testImplementation("junit:junit:4.13.2")
    androidTestImplementation("androidx.test:runner:1.6.2")
    androidTestImplementation("androidx.test.ext:junit:1.2.1")
}
