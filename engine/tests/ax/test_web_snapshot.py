"""DOM walker unit test. Run with pytest and Playwright WebKit installed."""
import json
from pathlib import Path

from playwright.sync_api import sync_playwright


def test_masked_names_and_values():
    source = (Path(__file__).resolve().parents[2] / "host/simax/simax.m").read_text()
    block = source.split("static NSString* const kDomWalker = @", 1)[1].split('"})()";', 1)[0]
    walker = "".join(json.loads(line.strip()) for line in block.splitlines()
                     if line.strip().startswith('"')) + "})()"
    with sync_playwright() as playwright:
        browser = playwright.webkit.launch()
        page = browser.new_page()
        page.set_content("""
        <div id="outer" role="heading"><span id="edit" contenteditable
             style="-webkit-text-security:disc">editor-marker</span></div>
        <input id="search" type="search" style="-webkit-text-security:disc" value="search-marker">
        <input id="password" type="password" value="password-marker">
        <output id="result" role="status">Result <span contenteditable
             style="-webkit-text-security:disc">output-marker</span></output>
        <h2 id="h">Sign in <input type="password" value="heading-marker"></h2>
        <input id="account" aria-labelledby="h">
        <input id="plain" aria-labelledby="outer" value="ordinary">
    """)
        snapshot = page.evaluate(walker.replace("%@", "true"))
        browser.close()
    rows = {row["id"]: row for row in json.loads(snapshot)["items"] if "id" in row}
    for ident in ("edit", "search", "password"):
        assert rows[ident]["role"] == "securefield"
        assert "value" not in rows[ident]
    assert all(marker not in snapshot for marker in ("editor-marker", "search-marker", "password-marker"))
    assert rows["plain"]["value"] == "ordinary"
    assert rows["result"]["label"] == "Result"
    assert "value" not in rows["result"]
    assert "output-marker" not in snapshot
    assert rows["h"]["label"] == rows["account"]["label"] == "Sign in"
    assert "heading-marker" not in snapshot
