// darwinkit fixture (xtool#41): Kotlin 2.5 Swift Export consumed by an xtool.yml v2 Swift host on Linux
pluginManagement {
    repositories { gradlePluginPortal(); mavenCentral() }
    plugins { id("org.jetbrains.kotlin.multiplatform") version System.getenv("KOTLIN_VERSION") }
}
dependencyResolutionManagement { repositories { mavenCentral() } }
rootProject.name = "darwinkit-swift-export"
include(":shared")
