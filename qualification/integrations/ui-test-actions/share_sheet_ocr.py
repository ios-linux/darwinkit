"""Read rendered Share sheet labels with normalized screenshot coordinates."""

import csv
from io import StringIO
from pathlib import Path
import struct
import subprocess
from tempfile import TemporaryDirectory


def read_share_sheet_text(screenshot, scale=1):
    with TemporaryDirectory(prefix="share-ocr-") as work:
        source = screenshot
        if scale != 1:
            from PIL import Image

            source = Path(work) / "enlarged.png"
            with Image.open(screenshot) as frame:
                frame.resize((frame.width * scale, frame.height * scale), Image.Resampling.LANCZOS).save(source)
        with source.open("rb") as stream:
            width, height = struct.unpack(">II", stream.read(24)[16:24])
        tsv = subprocess.check_output(
            ["tesseract", str(source), "stdout", "-l", "eng", "--psm", "11", "tsv"],
            text=True, timeout=20,
        )
    lines = {}
    for word in csv.DictReader(StringIO(tsv), delimiter="\t"):
        if word["level"] == "5" and word["text"].strip():
            key = tuple(word[field] for field in ("page_num", "block_num", "par_num", "line_num"))
            lines.setdefault(key, []).append(word)
    labels = []
    for words in lines.values():
        left = min(int(word["left"]) for word in words)
        right = max(int(word["left"]) + int(word["width"]) for word in words)
        top = min(int(word["top"]) for word in words)
        bottom = max(int(word["top"]) + int(word["height"]) for word in words)
        labels.append({
            "text": " ".join(word["text"].strip() for word in words),
            "x": (left + right) / (2 * width), "y": (top + bottom) / (2 * height),
        })
    return labels
