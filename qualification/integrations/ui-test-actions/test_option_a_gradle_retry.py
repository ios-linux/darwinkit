"""Regression tests for Option A Gradle transient HTTP 429/503 failure classification."""

from pathlib import Path
import subprocess
import tempfile
import unittest


GRADLE_SCRIPT = Path(__file__).parents[1] / "option-a/gradle"


def extract_transient_classifier():
    lines = GRADLE_SCRIPT.read_text().splitlines()
    start = next(i for i, l in enumerate(lines) if l.startswith("is_transient_repository_failure()"))
    end = next(i for i in range(start + 1, len(lines)) if lines[i] == "}")
    return "\n".join(lines[start:end + 1])


class TestOptionAGradleRetry(unittest.TestCase):
    def _classify(self, log_text):
        fn_src = extract_transient_classifier()
        with tempfile.NamedTemporaryFile("w", suffix=".log", delete=True) as handle:
            handle.write(log_text)
            handle.flush()
            result = subprocess.run(
                ["bash", "-c", f"{fn_src}\nis_transient_repository_failure \"$1\"", "_", handle.name],
                capture_output=True,
                text=True,
                check=False,
            )
            return result.returncode == 0

    def test_gradle_9_single_line_429_is_transient(self):
        log = """* What went wrong:
Execution failed for task ':app:shared:compileKotlinIosArm64'.
> Could not resolve all files for configuration ':app:shared:iosArm64CompileKlibraries'.
   > Could not resolve org.jetbrains.kotlin:kotlin-stdlib:2.4.21.
     Required by:
         project :app:shared
      > Could not get resource 'https://repo.maven.apache.org/maven2/org/jetbrains/kotlin/kotlin-stdlib/2.4.21/kotlin-stdlib-2.4.21.pom'.
         > Could not GET 'https://repo.maven.apache.org/maven2/org/jetbrains/kotlin/kotlin-stdlib/2.4.21/kotlin-stdlib-2.4.21.pom'. Received status code 429 from server: Too Many Requests
   > There are 2 more failures with identical causes.

* Try:
> Run with --stacktrace option to get the stack trace.
"""
        self.assertTrue(self._classify(log))

    def test_gradle_8_split_line_503_is_transient(self):
        log = """* What went wrong:
Execution failed for task ':composeApp:compileKotlinIosArm64'.
> Could not resolve all files for configuration ':composeApp:iosArm64CompileKlibraries'.
   > Could not GET 'https://repo.maven.apache.org/maven2/example/lib/1.0/lib-1.0.pom'.
      > Received status code 503 from server: Service Unavailable

* Try:
> Run with --info
"""
        self.assertTrue(self._classify(log))

    def test_genuine_404_or_compile_error_is_not_transient(self):
        not_found = """* What went wrong:
Execution failed for task ':app:shared:compileKotlinIosArm64'.
> Could not resolve all files for configuration ':app:shared:iosArm64CompileKlibraries'.
   > Could not GET 'https://repo.maven.apache.org/maven2/missing/lib/1.0/lib-1.0.pom'. Received status code 404 from server: Not Found

* Try:
> Run with --info
"""
        self.assertFalse(self._classify(not_found))

        compile_err = """* What went wrong:
Execution failed for task ':app:shared:linkReleaseFrameworkIosArm64'.
> Compilation finished with errors

* Try:
> Run with --info
"""
        self.assertFalse(self._classify(compile_err))


if __name__ == "__main__":
    unittest.main()
