plugins {
    kotlin("multiplatform") version "2.2.21"
    kotlin("plugin.compose") version "2.2.21"
    id("org.jetbrains.compose") version "1.9.3"
}

val qualificationCInterop = providers.gradleProperty("qualificationCInterop").orNull == "true"
val qualificationCInteropKlib = providers.gradleProperty("qualificationCInteropKlib").orNull
val qualificationCInteropSourceSet = providers.gradleProperty("qualificationCInteropSourceSet").orElse("iosArm64Main")
val qualificationObjcInterop = providers.gradleProperty("qualificationObjcInterop").orNull == "true"
val qualificationThirdPartyInterop = providers.gradleProperty("qualificationThirdPartyInterop").orNull == "true"
val qualificationComposeUiTest = providers.gradleProperty("qualificationComposeUiTest").orNull == "true"
val qualificationResources = providers.gradleProperty("qualificationResources").orNull == "true"
val qualificationComposeSheet = providers.gradleProperty("qualificationComposeSheet").orNull == "true"

kotlin {
    jvm("desktop")
    iosArm64()
    iosSimulatorArm64()

    targets.withType<org.jetbrains.kotlin.gradle.plugin.mpp.KotlinNativeTarget>().configureEach {
        this.binaries.framework {
            baseName = "ComposeProbe"
            isStatic = true
        }
        if (qualificationCInterop) {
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
            if (qualificationResources) implementation(compose.components.resources)
        }
        commonTest.dependencies {
            implementation(kotlin("test"))
        }
        if (qualificationComposeUiTest) {
            getByName("iosSimulatorArm64Test").apply {
                kotlin.srcDir("src/qualificationComposeUiTest/kotlin")
                dependencies { implementation("org.jetbrains.compose.ui:ui-test:1.9.3") }
            }
        }
        getByName("desktopMain").dependencies { implementation(compose.desktop.currentOs) }
        if (qualificationComposeSheet) {
            for (targetSourceSet in listOf("iosArm64Main", "iosSimulatorArm64Main")) {
                getByName(targetSourceSet).apply {
                    kotlin.srcDir("src/qualificationSheet/kotlin")
                    dependencies { implementation(compose.material3) }
                }
            }
        }
        if (qualificationResources) {
            getByName("iosArm64Main").kotlin.srcDir("src/qualificationResources/kotlin")
            getByName("iosSimulatorArm64Main").kotlin.srcDir("src/qualificationResources/kotlin")
        }
        if (qualificationCInterop) {
            getByName("iosArm64Main").kotlin.srcDir("src/qualificationInterop/kotlin")
            getByName("iosSimulatorArm64Main").kotlin.srcDir("src/qualificationInterop/kotlin")
        }
        if (qualificationCInteropKlib != null) {
            getByName(qualificationCInteropSourceSet.get()).apply {
                val interopSources = when {
                    qualificationObjcInterop -> "qualificationObjcInterop"
                    qualificationThirdPartyInterop -> "qualificationThirdPartyInterop"
                    else -> "qualificationInterop"
                }
                kotlin.srcDir("src/$interopSources/kotlin")
                dependencies { implementation(files(qualificationCInteropKlib)) }
            }
        }
    }
}

if (qualificationResources) {
    compose.resources {
        packageOfResClass = "qualification.resources"
        customDirectory(
            sourceSetName = "commonMain",
            directoryProvider = provider { layout.projectDirectory.dir("src/qualificationResources/composeResources") },
        )
    }
}

compose.desktop {
    application { mainClass = "qualification.DesktopProbeKt" }
}
