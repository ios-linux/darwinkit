plugins { kotlin("multiplatform") }
kotlin {
    iosArm64()
    iosSimulatorArm64()
    iosX64()
    swiftExport {
        moduleName = "Shared"
        flattenPackage = "dev.darwinkit.shared"
    }
}
