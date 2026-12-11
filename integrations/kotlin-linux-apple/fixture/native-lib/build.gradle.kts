import java.nio.file.Files

plugins { kotlin("multiplatform") }
val inputs = file("src/nativeInterop/cinterop")
val staged = file(System.getenv("XTOOL_WORK"))
kotlin {
    listOf(iosArm64(), iosSimulatorArm64(), iosX64()).forEach { t ->
        listOf("pair", "apple").forEach { binding ->
            t.compilations.getByName("main").cinterops.create(binding) {
                definitionFile.set(inputs.resolve("$binding.def"))
                compilerOpts("-I$inputs")
                if (binding == "apple") {
                    val cache = Files.createTempDirectory(staged.toPath(), "${t.name}-apple-modules")
                    compilerOpts("-fmodules", "-fblocks", "-fmodules-cache-path=$cache", "-Xclang", "-fallow-pch-with-different-modules-cache-path")
                }
                extraOpts("-libraryPath", staged.resolve(t.konanTarget.name).absolutePath)
            }
        }
    }
}
