"""Build the original three-bar glyph used in the Compose resource fixture."""

import sys
from pathlib import Path

from fontTools.fontBuilder import FontBuilder
from fontTools.pens.ttGlyphPen import TTGlyphPen


output = Path(sys.argv[1])
output.parent.mkdir(parents=True, exist_ok=True)

bars = TTGlyphPen(None)
for left in (40, 240, 440):
    bars.moveTo((left, 20))
    bars.lineTo((left, 760))
    bars.lineTo((left + 115, 760))
    bars.lineTo((left + 115, 20))
    bars.closePath()

builder = FontBuilder(1000, isTTF=True)
builder.setupGlyphOrder([".notdef", "marker"])
builder.setupCharacterMap({0xE000: "marker"})
builder.setupGlyf({".notdef": TTGlyphPen(None).glyph(), "marker": bars.glyph()})
builder.setupHorizontalMetrics({".notdef": (600, 0), "marker": (600, 40)})
builder.setupHorizontalHeader(ascent=820, descent=-180)
builder.setupNameTable({
    "familyName": "Compose Qualification Marker",
    "styleName": "Regular",
    "uniqueFontIdentifier": "ComposeQualificationMarker-1",
    "fullName": "Compose Qualification Marker",
    "psName": "ComposeQualificationMarker-Regular",
})
builder.setupOS2(sTypoAscender=820, sTypoDescender=-180, usWinAscent=820, usWinDescent=180)
builder.setupPost()
builder.font["head"].created = 3_786_825_600
builder.font["head"].modified = builder.font["head"].created
builder.save(output)
