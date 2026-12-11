plugins { kotlin("multiplatform") }
kotlin {
    listOf(iosArm64(), iosSimulatorArm64(), iosX64()).forEach {
        it.binaries.framework { baseName = "Probe"; isStatic = true }
        it.binaries.framework("dynamic") { baseName = "ProbeDynamic"; isStatic = false }
    }
    sourceSets.commonMain.dependencies { implementation(project(":native-lib")) }
}
