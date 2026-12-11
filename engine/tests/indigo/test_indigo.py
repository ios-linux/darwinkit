"""The Indigo messages x86Sim sends Apple's SimulatorHID (host/indigohid/indigo.h) are byte for byte the ones Xcode's
SimulatorKit builds: indigo_cases.c replays the cases of mac/indigodump.m through indigo.h on Linux and its output must
equal goldens.txt (indigodump's output on a Mac with Xcode 27.2; timestamps zeroed). Offline, needs cc.
    python3 tests/indigo/test_indigo.py
Refresh the goldens (a Mac, $X86SIM_MAC): tests/indigo/mac/refresh.sh"""
import os, shutil, subprocess, tempfile, unittest

HERE = os.path.dirname(os.path.abspath(__file__))


def table(text):
    return dict(l.split(" ", 1) for l in text.splitlines() if " " in l)


class IndigoGoldens(unittest.TestCase):
    def test_same_bytes_as_simulatorkit(self):
        d = tempfile.mkdtemp(prefix="indigo-")
        try:
            exe = os.path.join(d, "cases")
            cc = os.environ.get("CC") or shutil.which("cc") or shutil.which("clang") or "gcc"
            subprocess.run([cc, "-O1", "-Wall", "-Werror", "-o", exe, os.path.join(HERE, "indigo_cases.c")], check=True)
            ours = table(subprocess.run([exe], capture_output=True, text=True, check=True).stdout)
        finally:
            shutil.rmtree(d, ignore_errors=True)
        with open(os.path.join(HERE, "goldens.txt")) as f:
            apple = table(f.read())
        self.assertEqual(sorted(apple), sorted(ours), "the cases differ from indigodump.m's")
        for k in apple:
            with self.subTest(case=k):
                self.assertEqual(apple[k], ours[k])


if __name__ == "__main__":
    unittest.main()
