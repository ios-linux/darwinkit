"""Verify that a device screenshot contains the expected Compose state color."""

import sys
from itertools import groupby

from PIL import Image


if sys.argv[2] == "resources":
    with Image.open(sys.argv[1]) as screenshot:
        sample = screenshot.convert("RGB").resize((160, 160))
    pixels = sample.load()

    def similar(pixel, expected):
        return all(abs(actual - wanted) <= 14 for actual, wanted in zip(pixel, expected))

    for name, color in {"badge_left": (237, 42, 155), "badge_right": (25, 188, 219)}.items():
        matching_pixels = sum(similar(pixels[x, y], color) for x in range(160) for y in range(160))
        print(f"{name}_pixels={matching_pixels}")
        if matching_pixels < 380:
            raise SystemExit(f"Too few pixels for the bundled image's {name}")

    glyph = (49, 135, 25)
    glyph_columns = [sum(similar(pixels[x, y], glyph) for y in range(160)) >= 8 for x in range(160)]
    glyph_bars = [sum(1 for _ in run) for filled, run in groupby(glyph_columns) if filled]
    print(f"font_glyph_bar_widths={glyph_bars}")
    if len(glyph_bars) != 3 or min(glyph_bars) < 2:
        raise SystemExit("The bundled font did not draw its three-bar glyph")
    sys.exit(0)

expected, coverage = {
    "before": ((133, 209, 178), 0.6),
    "after": ((218, 145, 108), 0.6),
    "animation-idle": ((97, 55, 168), 0.035),
    "animation-completed": ((27, 139, 225), 0.035),
    "keyboard": ((230, 239, 239), 0.55),
}[sys.argv[2]]
with Image.open(sys.argv[1]) as screenshot:
    pixels = list(screenshot.convert("RGB").resize((20, 20)).getdata())

matched = sum(all(abs(actual - wanted) <= 12 for actual, wanted in zip(pixel, expected))
              for pixel in pixels)
print(f"compose_{sys.argv[2]}_background_matches={matched}/{len(pixels)}")
if matched < len(pixels) * coverage:
    raise SystemExit(f"The expected Compose color did not cover {coverage:.1%} of the screenshot")
