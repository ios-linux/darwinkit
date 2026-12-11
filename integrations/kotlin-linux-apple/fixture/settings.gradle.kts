pluginManagement {
    repositories { gradlePluginPortal(); mavenCentral() }
    plugins {
        id("org.jetbrains.kotlin.multiplatform") version System.getenv("KOTLIN_VERSION")
    }
}
dependencyResolutionManagement { repositories { mavenCentral() } }
rootProject.name = "xtool-cinterop-probe"
include(":native-lib", ":app-shared")
