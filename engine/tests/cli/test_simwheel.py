"""The wheel / touchpad gesture every viewer shares (host/indigohid/wheel.h, built here on Linux with
tests/cli/simwheel_harness.c on a virtual clock). Offline: nothing
runs on a phone. Needs cc.
    python3 tests/cli/test_simwheel.py"""
import os, shutil, subprocess, sys, tempfile, unittest

HERE = os.path.dirname(os.path.abspath(__file__))

BIN = None


def setUpModule():
    global BIN
    d = tempfile.mkdtemp(prefix="simwheel-")
    BIN = os.path.join(d, "harness")
    cc = os.environ.get("CC") or shutil.which("cc") or shutil.which("clang") or "gcc"
    subprocess.run([cc, "-O1", "-Wall", "-Werror", "-o", BIN, os.path.join(HERE, "simwheel_harness.c"), "-lm"], check=True)


def tearDownModule():
    shutil.rmtree(os.path.dirname(BIN), ignore_errors=True)


def run(*lines, kind="finger", screen=(400, 800)):
    """the harness's output for these input lines: [(ms, "touch down 0.5 0.5"), ...], ms from the first command"""
    src = "kind %s\nscreen %g %g\n" % (kind, screen[0], screen[1]) + "".join(l + "\n" for l in lines)
    out = subprocess.run([BIN], input=src, capture_output=True, text=True, check=True).stdout
    rows = [l.split(" ", 1) for l in out.splitlines()]
    return [(int(t) - 1000, rest) for t, rest in rows]


def texts(rows):
    return [r for _, r in rows]


def ys(rows):
    return [round(float(r.split()[3]), 4) for r in texts(rows) if r.startswith("touch move")]


class Finger(unittest.TestCase):
    def test_notch_moves_in_steps_then_holds_and_lifts(self):
        r = run("wheel notch 0 1 0.5 0.5", "run")       # a notch down at the middle of a 400 x 800 pt screen
        self.assertEqual(texts(r)[0], "touch down 0.50000 0.50000")
        self.assertEqual(texts(r)[-1], "touch up 0.50000 0.42500")   # 40 pt + the slop (20 pt) up
        moves = ys(r)
        travel = moves[:moves.index(0.425) + 1]
        self.assertGreaterEqual(len(travel), 4)          # in steps, not a jump
        self.assertTrue(all(a - b <= 12.01 / 800 or a - b <= (a - 0.425) / 3 + 1e-4 for a, b in
                            zip([0.5] + travel, travel)), travel)   # 12 pt a frame (or a third of what's left)
        self.assertEqual(moves[len(travel):], [0.4263, 0.425] * 3)  # held still, jittering ~1 pt: no fling
        frames = [t for t, x in r if x.startswith("touch move")]
        self.assertTrue(all(b - a >= 16 for a, b in zip(frames, frames[1:])), frames)
        # the hold begins 140 ms after the scroll, the lift 6 frames later
        self.assertGreaterEqual(frames[len(travel)], 140)
        self.assertEqual(r[-1][0] - frames[len(travel)], 6 * 16)

    def test_scroll_during_the_hold_carries_on(self):
        r = run("wheel notch 0 1 0.5 0.5", "wait 160", "wheel notch 0 1 0.5 0.5", "run")
        self.assertEqual(texts(r)[-1], "touch up 0.50000 0.37500")   # the same finger moved on, no new slop
        self.assertEqual(sum(x.startswith("touch down") for x in texts(r)), 1)

    def test_starts_off_the_edges_and_regrabs(self):
        # touchpad px up at the bottom left corner: put down at (0.1, 0.85), not an edge gesture; moved down past 0.92,
        # lifted there and put down again where it began
        r = run(*["wheel px 0 -10 0 0.99 400 800"] * 30, "run")
        self.assertEqual(texts(r)[0], "touch down 0.10000 0.85000")
        t = texts(r)
        ups = [i for i, x in enumerate(t) if x.startswith("touch up")]
        self.assertGreaterEqual(len(ups), 5)             # 300 pt + slops over rooms of 56 pt
        for i in ups[:-1]:
            self.assertEqual(t[i - 1:i + 2], ["touch move 0.10000 0.92000", "touch up 0.10000 0.92000",
                                              "touch down 0.10000 0.85000"])
        self.assertTrue(all(0.85 <= y <= 0.9213 for y in ys(r)))

    def test_touchpad_px_follow_the_picture(self):
        # 30 px on a picture 400 px tall of an 800 pt screen: 60 pt, + the slop
        r = run("wheel px 0 30 0.5 0.5 200 400", "run")
        self.assertEqual(texts(r)[-1], "touch up 0.50000 0.40000")

    def test_horizontal(self):
        r = run("wheel px 20 0 0.5 0.5 400 800", "run")   # right: the finger goes left, 20 pt + the slop
        self.assertEqual(texts(r)[-1], "touch up 0.40000 0.50000")

    def test_touchpad_end_lifts_moving(self):
        r = run("wheel px 0 30 0.5 0.5 400 800", "wheel end", "run")
        self.assertEqual(texts(r)[-1], "touch up 0.50000 0.43750")   # 30 pt + the slop, at once when caught up
        self.assertNotIn(0.4387, ys(r))                   # no hold before it: UIKit flings
        self.assertLess(r[-1][0], 140)

    def test_lift_at_once(self):
        r = run("wheel notch 0 1 0.5 0.5", "wheel lift", "run")
        self.assertEqual(texts(r), ["touch down 0.50000 0.50000", "touch up 0.50000 0.50000"])

    def test_bad_and_empty(self):
        r = run("wheel notch 0 0 0.5 0.5", "wheel px 0 3 0.5 0.5", "wheel lines 1 1 0 0", "run")
        self.assertEqual(texts(r), ["bad wheel px 0 3 0.5 0.5", "bad wheel lines 1 1 0 0"])


class Others(unittest.TestCase):
    def test_watch_crown(self):
        r = run("wheel notch 0 1 0 0", "wheel px 0 -20 0 0 200 240", "wheel px 5 0 0 0 200 240", "run", kind="crown")
        # phased as DeviceHub's: Began, a Changed per host event (40 a notch, a touchpad's px one for one), Ended
        self.assertEqual(texts(r), ["scroll crown 1 0.000 0.000", "scroll crown 2 0.000 40.000",
                                    "scroll crown 2 0.000 -20.000", "scroll crown 4 0.000 0.000"])
        self.assertEqual(r[-1][0], 140)

    def test_tv_arrows(self):
        r = run("wheel notch 0 1 0 0", "wheel px -30 0 0 0 960 540", "wheel px -30 0 0 0 960 540", "run", kind="tv")
        self.assertEqual(texts(r), ["key 0x51", "key 0x50"])

    def test_pointer_scroll(self):
        r = run("wheel notch 0 1 0.5 0.5", "wheel px 0 54 0.5 0.5 960 540", "wheel end", "run", kind="pointer",
                screen=(1280, 720))
        self.assertEqual(texts(r), ["at 0.50000 0.50000", "scroll pointer 1 0.000 0.000", "scroll pointer 2 0.000 40.000",
                                    "scroll pointer 2 0.000 72.000", "scroll pointer 4 0.000 0.000"])

    def test_none(self):
        self.assertEqual(run("wheel notch 0 1 0.5 0.5", "run", kind="none"), [])


if __name__ == "__main__":
    unittest.main()
