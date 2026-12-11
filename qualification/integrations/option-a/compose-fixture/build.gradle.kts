plugins {
    kotlin("multiplatform") version "2.4.20"
    kotlin("plugin.compose") version "2.4.20"
    id("org.jetbrains.compose") version "1.12.0"
}

val graphics = providers.gradleProperty("qualificationComposeSheet").orNull == "true"
val cInterop = providers.gradleProperty("qualificationCInterop").orNull == "true"

kotlin {
    iosSimulatorArm64 {
        binaries.framework {
            baseName = "ComposeProbe"
            isStatic = true
            binaryOption("bundleId", "org.ioslinuxqualification.compose.shared")
        }
        if (cInterop) {
            compilations.getByName("main").cinterops.create("qualificationNative") {
                val headers = project.file("src/nativeInterop/cinterop")
                definitionFile.set(headers.resolve("qualification.def"))
                compilerOpts("-I${headers.absolutePath}")
            }
        }
    }
    sourceSets {
        commonMain.dependencies {
            implementation(compose.animation)
            implementation(compose.foundation)
            implementation(compose.runtime)
            implementation(compose.ui)
            implementation(compose.components.resources)
        }
        getByName("iosSimulatorArm64Main").apply {
            if (cInterop) kotlin.srcDir("src/qualificationInterop/kotlin")
            if (graphics) {
                kotlin.srcDir("src/qualificationSheet/kotlin")
                dependencies { implementation("org.jetbrains.compose.material3:material3:1.12.0-alpha03") }
            }
        }
    }
}
