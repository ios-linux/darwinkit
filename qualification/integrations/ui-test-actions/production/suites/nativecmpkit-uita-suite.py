#!/usr/bin/env python3
"""Source-pinned NativeCmpKit Showcase acceptance draft for GitHub Actions."""
import argparse
import ast
from hashlib import sha256
from io import BytesIO
import json
import os
import re
import subprocess
import sys
import time
import traceback
from pathlib import Path

from qualification_uita import Blocked, Device, UITA_PIN, ci_only, dump, gate_summary, reply_result, restart_app

WEB_INITIAL = {"label": "NativeCmpKit WebView Demo", "role": "text"}
WEB_SECOND = {"label": "NativeCmpKit Second Page", "role": "text"}
WEB_SECOND_BTN = {"label": "Load second HTML page", "role": "button"}

APP = "io.github.apdelrahman1911.nativecmpkit.sample"
SOURCE = "8e12f50ca9902290c211dd0908575dfc9bb5ac34"

# A case can prove a behavior, or record initial render while a fixture is needed
# for the acceptance assertion. Fixture cases remain blocked without the profile.
CASES = {}


def case(key, route, steps, fixture=None):
    CASES[key] = (route, steps, fixture)


def rendered(key, route, *labels, fixture):
    case(key, route, [("scroll", label) for label in labels], fixture)


case("home-search-miss", None, [
    ("text", "#home.search", "QA_NoComponent_04"),
    ("visible", "~No components match"),
])
case("showcase-counter", "Showcase", [
    ("tap", "Clicked 0"), ("visible", "Clicked 1"),
])
case("showcase-buttons-icons-disabled", "Showcase", [
    ("visible", "Clicked 0"), ("tap", "Clicked 0"), ("visible", "Clicked 1"),
    ("visible", "Create"), ("visible", "AdaptiveIconButton"),
    ("visible", "Favorite"), ("visible", "Share"), ("visible", "Add"),
])
case("showcase-alert", "Showcase", [
    ("tap", "Overlays"), ("tap", "Show Alert Dialog"), ("visible", "Showcase Dialog"),
    ("scope-tap", "Ok"), ("gone", "Showcase Dialog"),
])
case("showcase-sheet", "Showcase", [
    ("tap", "Overlays"), ("tap", "Show Bottom Sheet"), ("visible", "Example Toggle"),
    ("evidence", "open"), ("tap", "Dismiss"), ("gone", "Example Toggle"),
])
case("showcase-topbar-about-source-share", "Showcase", [
    ("tap", "Share showcase"),
    ("visible", "This is an action preview. No link was copied or shared."),
    ("evidence", "share-preview"), ("scope-tap", "Ok"),
    ("gone", "This is an action preview. No link was copied or shared."),
    ("tap", "More options"), ("visible", "About NativeCmpKit"), ("visible", "View Source"),
    ("scope-tap", "About NativeCmpKit"),
    ("visible", "~NativeCmpKit is an independent Kotlin Multiplatform library"),
    ("scope-tap", "Ok"), ("gone", "~NativeCmpKit is an independent Kotlin Multiplatform library"),
    ("tap", "More options"), ("scope-tap", "View Source"),
    ("visible", "github.com/NativeCmpKit/NativeCmpKit"),
    ("scope-tap", "Ok"), ("gone", "github.com/NativeCmpKit/NativeCmpKit"),
    ("tap", "Back"), ("visible", "#home.search"),
])
case("navigation-pop-resets-button", "Adaptive Buttons", [
    ("tap", "Clicked 0 times"), ("visible", "Clicked 1 times"),
    ("evidence", "clicked"),
    ("tap", "Back"), ("visible", "#home.search"),
    ("scroll", "#home.entry.Button"), ("tap", "#home.entry.Button"),
    ("visible", "Clicked 0 times"), ("gone", "Clicked 1 times"),
])
case("button-counter", "Adaptive Buttons", [
    ("tap", "Clicked 0 times"), ("visible", "Clicked 1 times"),
])
case("button-variants", "Adaptive Buttons", [
    ("visible", "Clicked 0 times"), ("tap", "Clicked 0 times"), ("visible", "Clicked 1 times"),
    ("scroll", "Favorite"), ("visible", "Favorite"), ("visible", "Add"),
    ("scroll", "Buttons with Icons"), ("visible", "Create New"),
    ("scroll", "Cupertino Buttons (all platforms)"),
    ("scroll", "Filled"), ("visible", "Filled"),
    ("scroll", "Bordered"), ("visible", "Bordered"),
    ("scroll", "Plain"), ("visible", "Plain"),
])
case("click-single-double-hold", "Adaptive Clickable", [
    ("tap", "Tap me"), ("visible", "Clicks: 1 · Long: 0 · Double: 0"),
    ("command", "element.click", {"selector": {"label": "Tap me", "visible": True}, "count": 2}),
    ("visible", "Clicks: 1 · Long: 0 · Double: 1"),
    ("command", "element.click", {"selector": {"label": "Tap me", "visible": True}, "hold_ms": 700}),
    ("visible", "Clicks: 1 · Long: 1 · Double: 1"),
])
case("dialog-single", "Adaptive Alert Dialog", [
    ("scroll", "Show Single Button Dialog"), ("gone", "Got it"),
    ("tap", "Show Single Button Dialog"), ("visible", "Single Button"),
    ("visible", "This dialog only has a confirm button."), ("gone", "Cancel"),
    ("gone", "Ok"), ("evidence", "open"), ("scope-tap", "Got it"),
    ("gone", "Single Button"), ("gone", "Got it"), ("visible", "Show Single Button Dialog"),
])
case("dialog-standard-cancel", "Adaptive Alert Dialog", [
    ("tap", "Show Alert Dialog"), ("visible", "Alert Dialog"),
    ("scope-tap", "Cancel"), ("gone", "Alert Dialog"),
    ("tap", "Show Alert Dialog"), ("visible", "Alert Dialog"),
    ("scope-tap", "Ok"), ("gone", "Alert Dialog"),
])
case("dialog-text-input", "Adaptive Alert Dialog", [
    ("tap", "Show Text Field Dialog"), ("visible", "Enter Name"),
    ("text", "Name", "QA Typing 123"), ("visible", {"value": "QA Typing 123"}),
    ("evidence", "typed"), ("scope-tap", "Confirm"), ("gone", "Enter Name"),
])
case("dialog-complex-progress-actionsheet", "Adaptive Alert Dialog", [
    ("scroll", "Show Progress Dialog"), ("tap", "Show Progress Dialog"),
    ("visible", "Preparing preview"), ("evidence", "progress"),
    ("scope-tap", "Close"), ("gone", "Preparing preview"), ("visible", "Progress dialog dismissed"),
    ("scroll", "Show Complex Dialog"), ("tap", "Show Complex Dialog"),
    ("visible", "Alert Dialog"), ("visible", "Remove"), ("evidence", "complex"),
    ("scope-tap", "Remove"), ("gone", "Remove"), ("gone", "Alert Dialog"),
    ("scroll", "Show ActionSheet"), ("tap", "Show ActionSheet"),
    ("visible", "Alert Dialog"), ("visible", {"label": "Remove", "enabled": False}),
    ("evidence", "actionsheet"), ("scope-tap", "Cancel"), ("gone", "Alert Dialog"),
])
case("sheet-close-callback", "Adaptive Bottom Sheet", [
    ("tap", "Show Bottom Sheet"), ("visible", "Close"), ("evidence", "open"),
    ("tap", "Close"), ("visible", "Sheet dismissals: 1"), ("gone", "Close"),
])
case("sheet-detents-nested-alert-gesture", "Adaptive Bottom Sheet", [
    ("visible", "Large detent only"), ("tap", "Show Bottom Sheet"),
    ("visible", "Allow swipe to hide: on"), ("tap", "Allow swipe to hide: on"),
    ("visible", "Allow swipe to hide: off"),
    ("tap", "Show Alert Dialog"), ("visible", "Alert Dialog"), ("evidence", "nested-alert"),
    ("scope-tap", "Ok"), ("gone", "Alert Dialog"),
    # Verify confirmValueChange vetoes Close while Allow swipe to hide is off,
    # then re-enable hide and confirm Close dismisses the sheet cleanly.
    ("scope-tap", "Close"), ("visible", "Allow swipe to hide: off"),
    ("scope-tap", "Allow swipe to hide: off"), ("visible", "Allow swipe to hide: on"),
    ("scope-tap", "Close"), ("visible", "Sheet dismissals: 1"), ("gone", "Close"),
])
case("dropdown-section-actions", "Adaptive Drop Down", [
    ("scroll", "Sectioned drop down menu"), ("gone", "Archive"),
    ("tap", "Sectioned drop down menu"), ("visible", "Open"), ("visible", "Edit"),
    ("visible", "Archive"), ("visible", "Delete"), ("evidence", "menu"),
    ("scope-tap", "Archive"), ("gone", "Archive"), ("scroll", "Archived!"),
    ("visible", "Archived!"),
])
case("dropdown-variants", "Adaptive Drop Down", [
    ("scroll", "Simple drop down menu"), ("tap", "Simple drop down menu"),
    ("visible", "Copy"), ("visible", "Share"), ("visible", "Delete"),
    ("visible", {"label": "Archive (disabled)", "enabled": False}), ("evidence", "simple-menu"),
    ("scope-tap", "Copy"), ("gone", "Copy"), ("visible", "Copied!"),
    ("tap", "More options"), ("visible", "Edit"), ("visible", "Duplicate"),
    ("scope-tap", "Duplicate"), ("gone", "Duplicate"), ("visible", "Duplicated!"),
])
case("navigation-topbar", "Adaptive Top Bar", [
    ("visible", "Last action: No top-bar action"),
    ("tap", "Share"), ("visible", "Last action: Share tapped"),
    ("tap", "More"), ("visible", "Last action: More tapped"),
    ("tap", "Favorite"), ("visible", "Last action: Favorite tapped"),
    ("tap", "Back"), ("visible", "#home.search"),
])
case("navigation-toolbar", "Adaptive Toolbar", [
    ("visible", "Tap a toolbar button"),
    ("tap", "Forward"), ("visible", "Forward tapped"),
    ("tap", "Bookmark"), ("visible", "Bookmark tapped"),
    ("tap", "Share"), ("visible", "Share tapped"),
    ("tap", "Flexible Space"), ("tap", "Fixed Space"),
    ("tap", "Forward"), ("visible", "Forward tapped"),
])
ICON_SEARCH = {"role": "textfield"}
case("icons-search", "Cupertino Icons", [
    ("visible", ICON_SEARCH), ("visible", "All"),
    ("text", ICON_SEARCH, "QA_NoIcon_04"), ("visible", "~No icons found for"),
    ("evidence", "no-match"), ("tap", "Clear"), ("gone", "~No icons found for"),
    ("text", ICON_SEARCH, "conversation_bubble"),
    ("visible", "1 icons"),
    ("visible", "conversation_bubble"), ("evidence", "filtered"),
    ("tap", "Clear"), ("gone", "1 icons"),
])
case("geo-math", "Geo Maths", [
    ("scroll", "Distance (0,0) to (0,1)"), ("scroll", "~111.19"),
    ("scroll", "Bearing (0,0) to (0,1)"), ("scroll", "90.0 degrees"),
    ("scroll", "Bearing (0,0) to (1,0)"), ("scroll", "0.0 degrees"),
])
case("glass-button", "Liquid Glass", [
    ("tap", "Glass click 0"), ("visible", "Glass click 1"),
    ("scroll", "Glass bordered"), ("scroll", "Glass plain"),
    ("scroll", "Glass disabled"),
])
rendered("limitations", "Known Limitations", fixture="Assert tracked unavailable paths are disclosed")
case("webview-load-html", "Web View", [
    ("visible", WEB_INITIAL), ("visible", "~Finished · errors 0"),
    ("scroll", WEB_SECOND_BTN), ("tap", WEB_SECOND_BTN), ("visible", WEB_SECOND),
    ("visible", "Second deterministic page"), ("visible", "~Finished · errors 0"),
    ("gone", WEB_INITIAL),
])
case("webview-navigation-js", "Web View", [
    ("visible", "~No cookie operation"), ("visible", "JavaScript: on"),
    ("scroll", WEB_SECOND_BTN), ("tap", WEB_SECOND_BTN), ("visible", WEB_SECOND),
    ("scroll", "Evaluate JavaScript title"), ("tap", "Evaluate JavaScript title"),
    ("visible", "~JS: NativeCmpKit Second Page · Second deterministic page"),
])
case("webview-reload", "Web View", [
    ("scroll", WEB_SECOND_BTN), ("tap", WEB_SECOND_BTN), ("visible", WEB_SECOND),
    ("visible", "~Finished · errors 0"), ("evidence", "second-page"),
    ("scroll", "Reload"),
    ("command", "element.click", {"selector": {"label": "Reload", "visible": True}, "settle": "off"}),
    ("visible", "~Loading · errors 0"), ("visible", "~Finished · errors 0"),
    # WKWebView.loadHTMLString(..., baseURL: nil) maps to about:blank, so reload()
    # navigates back to an empty about:blank document; verify reload cleared the page
    # and the WebView remains healthy when reloading the deterministic HTML page.
    ("gone", WEB_SECOND),
    ("scroll", WEB_SECOND_BTN), ("tap", WEB_SECOND_BTN), ("visible", WEB_SECOND),
    ("visible", "~Finished · errors 0"),
])
case("webview-invalid-recovery", "Web View", [
    ("visible", "~Finished · errors 0"), ("scroll", "Load invalid URL"), ("tap", "Load invalid URL"),
    ("visible", "~errors 1"), ("evidence", "invalid"),
    ("scroll", WEB_SECOND_BTN), ("tap", WEB_SECOND_BTN), ("visible", WEB_SECOND),
    ("visible", "~Finished · errors 0"),
])
case("webview-cookies", "Web View", [
    ("visible", "~No cookie operation"), ("tap", "Set and read cookie"),
    ("visible", "~nativecmpkit=1"), ("evidence", "cookie-roundtrip"),
    ("tap", "Clear cookies"), ("visible", "~Cookies cleared"), ("gone", "~nativecmpkit=1"),
])
case("webview-javascript-toggle", "Web View", [
    ("visible", "JavaScript: on"), ("scroll", "Evaluate JavaScript title"), ("tap", "Evaluate JavaScript title"),
    ("visible", "~JS: NativeCmpKit WebView Demo"),
    ("scroll", "JavaScript: on"), ("tap", "JavaScript: on"), ("visible", "JavaScript: off"),
    ("scroll", "Evaluate JavaScript title"), ("tap", "Evaluate JavaScript title"), ("visible", "~JS: null"),
    ("gone", "~JS: NativeCmpKit WebView Demo"), ("evidence", "disabled"),
    ("scroll", "JavaScript: off"), ("tap", "JavaScript: off"), ("visible", "JavaScript: on"),
    ("scroll", WEB_SECOND_BTN), ("tap", WEB_SECOND_BTN), ("visible", WEB_SECOND),
    ("scroll", "Evaluate JavaScript title"), ("tap", "Evaluate JavaScript title"),
    ("visible", "~JS: NativeCmpKit Second Page"),
])
case("files-picker-cancel", "File Picker", [
    ("scroll", "No files selected"), ("visible", "No files selected"),
    ("scroll", "Pick Files"), ("tap", "Pick Files"), ("scope-visible", "Cancel"),
    ("evidence", "picker"), ("scope-tap", "Cancel"), ("scope-gone", "Cancel"),
    ("scroll", "No files selected"), ("visible", "No files selected"),
    ("gone", "~Files picked ("),
])
case("contacts-picker-cancel", "Contacts Picker & OTP", [
    ("scroll", "Pick one contact"), ("visible", "Contact result: No result yet"),
    ("tap", "Pick one contact"), ("scope-visible", "Cancel"), ("evidence", "picker"),
    ("scope-tap", "Cancel"), ("scope-gone", "Cancel"),
    ("visible", "Contact result: Cancelled"),
])
case("sample-sms-parser", "Contacts Picker & OTP", [
    ("scroll", "Parsed code: 123456"),
    ("text", "#contacts-otp.sample-sms", "Your one-time code is 045678."),
    ("visible", "Parsed code: 045678"),
    ("text", "#contacts-otp.sample-sms", "The total is 123456 USD."),
    ("visible", "Parsed code: No matching code"),
])
case("contacts-otp-ios-unsupported", "Contacts Picker & OTP", [
    ("scroll", "Start OTP retrieval"),
    ("visible", "#contacts-otp.otp-capabilities"),
    ("tap", "Start OTP retrieval"),
    ("visible", "~OTP result: Unsupported"),
])
PHYSICAL_CASES = {}
for key, title, fixture in (
    ("camera-capture", "Camera Picker", "Actual device camera capture with permission granted"),
    ("wifi", "Physical Wi-Fi & Local Network", "Two devices and controlled Bonjour on same LAN"),
    ("bluetooth", "Physical Bluetooth Verification", "Real BLE hardware and reset consent"),
    ("apns", "Physical APNs Verification", "Entitled/unentitled device builds and sanitized callbacks"),
    ("wk-camera", "Physical WebView Camera Verification", "Owned trusted HTTPS fixture and an actual camera"),
):
    name = "physical-" + key
    PHYSICAL_CASES[name] = fixture
    rendered(name, title, fixture=fixture)

SOURCE_EXCLUSIONS = {
    "map": "Adaptive Map", "fab": "Adaptive Expandable FAB", "media": "standalone Media",
    "notifications": "standalone Notifications", "swiftui-preview": "Hello World SwiftUI preview",
}
for key, title in SOURCE_EXCLUSIONS.items():
    case(key, title, [], "out-of-scope")


# These journeys are pinned to SOURCE. Each mapped row must have its own
# observable outcome; opening a route or dismissing an empty picker is not
# evidence of successful selection, export or preview.
def require(condition, description):
    if not condition:
        raise AssertionError(description)


def rect(device, query):
    bounds = device.wait(query)["bounds"]
    require(bounds["width"] > 0 and bounds["height"] > 0, "Missing visible control bounds")
    return bounds


def inside(bounds, width, height):
    return (0 <= bounds["x"] < bounds["x"] + bounds["width"] <= width
            and 0 <= bounds["y"] < bounds["y"] + bounds["height"] <= height)


def tap_point(device, x, y):
    device.command("pointer.click", x=x, y=y, settle="off")


def verify_viewport(device, window_class):
    device._retry_read(lambda: device.ui.screenshot(), deadline_s=25.0)
    viewport = device._retry_read(lambda: device.command("device.info"), deadline_s=25.0)["viewport"]
    width, height = viewport["width"], viewport["height"]
    require(width < height and (width >= 700 if window_class == "tablet" else 0 < width <= 500),
            "Portrait viewport does not match the requested Showcase window class")
    return viewport


def tablet_popover(device, view, capture):
    message = "This is a native alert dialog from NativeCmpKit"
    device.scroll("Show ActionSheet")
    device.wait(message, absent=True)
    capture("before")
    device.tap("Show ActionSheet")
    device.wait(message)
    ok = rect(device, {"label": "Ok", "enabled": True})
    remove = rect(device, {"label": "Remove", "enabled": False})
    device.wait("Cancel", absent=True)
    width, height = view["width"], view["height"]
    for button in (ok, remove):
        require(inside(button, width, height)
                and abs(button["x"] + button["width"] / 2 - width / 2) <= width / 4
                and button["y"] + button["height"] < height * 0.8,
                "Action-sheet buttons are not inside a centered tablet presentation")
    capture("popover")
    # The pinned sample anchors the popover to the center. Tap the outer
    # margin, away from its controls and the system gesture edges.
    tap_point(device, 24, height // 2)
    device.wait(message, absent=True)
    device.wait("Ok", absent=True)
    device.wait("Remove", absent=True)
    device.wait("Show ActionSheet")
    capture("after")


def enter_home_search(device, value):
    # Ensure #home.search is visible (e.g. after scrolling to WebView), then replace text
    # with focus-settle retries on transient HTTP 422/503/504 or unverified replacement.
    if len(device.nodes("#home.search")) != 1:
        device.scroll("#home.search", top_margin=0, bottom_margin=0)
    result = device.text("#home.search", value, verify=True, method="native")
    require(result.get("verified") is True, "Home search replacement was not verified")


def open_home_entry(device, entry, view, *, search_active=False):
    search_nodes = device.nodes("#home.search")
    search_box = (search_nodes[0].get("bounds") or {}) if len(search_nodes) == 1 else {}
    top_margin = (search_box.get("y", 0) + search_box.get("height", 0) + 40) if search_box else 220
    height = view["height"] if view else device.command("device.info")["viewport"]["height"]
    top_pct = min(40, max(28, int((top_margin + 12) * 100 / height)))
    if search_active:
        scroll_kwargs = {
            "top_margin": top_margin,
            "bottom_margin": max(140, int(height * 0.44)),
            "swipe_start": 54,
            "swipe_end": top_pct,
            "max_swipes": 6,
        }
    else:
        scroll_kwargs = {
            "top_margin": top_margin,
            "bottom_margin": 140,
            "swipe_start": 72,
            "swipe_end": max(36, top_pct),
            "max_swipes": 14,
        }
    for attempt in range(3):
        if attempt and not device.nodes("#home.search"):
            return
        device.scroll(entry, **scroll_kwargs)
        time.sleep(0.35)
        try:
            device.tap(entry)
        except Exception as error:
            retryable = isinstance(error, RuntimeError) or getattr(error, "status", None) in (404, 409, 503, 504)
            if not retryable or attempt == 2:
                raise
            time.sleep(0.6)
            continue
        try:
            device.wait("#home.search", absent=True, seconds=10 if attempt < 2 else 30)
            return
        except RuntimeError:
            if attempt == 2:
                raise
            time.sleep(0.6)


def home_entry_selectors(source):
    screen_file, = (source / "sample/common/src/commonMain/kotlin").glob("*/navigation/Screen.kt")
    titles = dict(re.findall(r'^    (\w+)\(\s*title = "([^"]+)"', screen_file.read_text(), re.M))
    entries = {}
    for screen_name, title in titles.items():
        if screen_name == "Home":
            continue
        selector = "#home.banner.showcase" if screen_name == "Showcase" else f"#home.entry.{screen_name}"
        entries[title] = selector
        if screen_name == "Showcase":
            entries["Showcase"] = selector
    return entries


def tablet_home(device, view, capture):
    button_entry = "#home.entry.Button"
    web_entry = "#home.entry.WebView"
    search = "#home.search"
    count = "~component screens"
    initial_count = device.wait(count)["label"]
    device.wait(web_entry, absent=True)
    capture("before")
    device.scroll(web_entry)
    require(inside(rect(device, web_entry), **view), "Scrolled Home card is clipped")
    capture("scrolled")

    enter_home_search(device, "UI Components")
    filtered_count = device.wait(count)["label"]
    require(filtered_count != initial_count and not filtered_count.startswith("0 "),
            "Category query did not narrow the component index")
    device.wait(web_entry, absent=True)
    enter_home_search(device, "Adaptive Buttons")
    device.scroll(button_entry)
    require(inside(rect(device, button_entry), **view), "Filtered Home card is clipped")
    capture("filtered")
    device.tap(button_entry)
    device.wait("Clicked 0 times")
    device.tap("Clicked 0 times")
    device.wait("Clicked 1 times")
    device.tap("Back")
    device.wait(search)
    for attempt in range(3):
        try:
            device.scroll(button_entry)
            device.tap(button_entry)
            device.wait("Clicked 0 times", seconds=10 if attempt < 2 else 20)
            break
        except Exception as exc:
            status = getattr(exc, "status", None)
            if attempt == 2 or not (isinstance(exc, RuntimeError) or status in (404, 409, 422, 503, 504)):
                raise
            time.sleep(0.4)
    device.wait("Clicked 1 times", absent=True)
    capture("after")


def scaffold_tab(device, label, view, seconds=12.0):
    # The same label can belong to the native title, the Compose body and
    # the UITabBar item. Disambiguate by position instead of a global index.
    deadline = time.monotonic() + seconds
    while True:
        matches = []
        for node in device.nodes(label):
            box = node["bounds"]
            if box["y"] >= view["height"] * 0.8 and inside(box, **view):
                matches.append(box)
        if len(matches) == 1:
            return matches[0]
        if time.monotonic() >= deadline:
            require(len(matches) == 1, "Expected exactly one bottom tab with usable bounds")
        time.sleep(0.35)


def tablet_scaffold(device, view, capture):
    back = rect(device, "Back")
    body_query = "~This demonstrates AdaptiveScaffold"
    body = rect(device, body_query)
    tabs = [scaffold_tab(device, label, view) for label in ("Home", "Favorites", "Settings")]
    require(inside(back, **view) and inside(body, **view)
            and back["y"] + back["height"] < body["y"]
            and body["y"] + body["height"] < min(box["y"] for box in tabs)
            and tabs[0]["x"] < view["width"] / 3 and tabs[2]["x"] > view["width"] / 2,
            "Tablet scaffold does not place usable content between its bars")
    capture("before")
    for label, box in zip(("Favorites", "Settings"), tabs[1:]):
        tap_point(device, box["x"] + box["width"] // 2, box["y"] + box["height"] // 2)
        # The body copy is invariant, but the body heading must update
        # independently of the native bar items.
        deadline = time.monotonic() + 15
        while not any(abs(node["bounds"]["y"] - body["y"]) < 96
                      and inside(node["bounds"], **view) for node in device.nodes(label)):
            require(time.monotonic() < deadline, "Scaffold content did not follow tab selection")
            time.sleep(0.25)
        capture(label.lower())
    capture("after")


def tablet_sheet(device, view, capture):
    device.wait("Sheet dismissals: 0")
    device.wait("Close", absent=True)
    before = capture("before")
    device.tap("Show Bottom Sheet")
    device.wait("Allow swipe to hide: on")
    close = rect(device, "Close")
    row = rect(device, "Item 0")
    require(inside(close, **view) and inside(row, **view)
            and row["width"] >= view["width"] / 2,
            "Tablet sheet does not expose its wide, unclipped content")
    require(before is not None, "Missing closed-sheet evidence")
    deadline = time.monotonic() + 15
    while True:
        opened = capture("open")
        require(opened is not None, "Missing open-sheet evidence")
        if opened != before:
            break
        require(time.monotonic() < deadline, "Open sheet never produced a distinct frame")
        time.sleep(0.5)
    device.wait("Allow swipe to hide: on")
    device.click("Close", scope="all")
    device.wait("Close", absent=True)
    device.wait("Sheet dismissals: 1")
    capture("after")


def drag_slider(device, box, before, after):
    inset = 12
    start = box["x"] + inset
    span = box["width"] - inset * 2
    require(span > 0, "Slider thumb has no usable travel")
    y = box["y"] + box["height"] // 2
    device.command("pointer.drag", x=start + round(span * before), y=y,
                   end_x=start + round(span * after), end_y=y, settle="off")


def stepped_slider(device, _view, capture):
    label = "Discrete 0..5 (4 steps)"
    device.scroll(label)
    device.wait(f"{label} — 2 / 5")
    box = rect(device, label)
    capture("before")
    previous = 2
    for position, expected in ((0, 0), (0.76, 4), (1, 5)):
        drag_slider(device, box, previous / 5, position)
        device.wait(f"{label} — {expected} / 5")
        previous = expected
    capture("after")


def custom_and_disabled_slider(device, _view, capture):
    custom = "Custom range 0..100"
    disabled = {"label": "Disabled", "enabled": False}
    device.scroll(custom)
    device.wait(f"{custom} — 40 / 100")
    capture("before")
    drag_slider(device, rect(device, custom), 0.4, 1)
    device.wait(f"{custom} — 100 / 100")
    capture("custom-maximum")
    device.scroll(disabled)
    device.wait("Disabled — 40%")
    drag_slider(device, rect(device, disabled), 0.4, 0.9)
    device.wait("Disabled — 40%")
    device.wait(disabled)
    capture("after")


def _wait_any(device, query, *, seconds=25, scope="active"):
    """Wait until at least one accessibility node matches `query` (tolerating BFCache/DOM duplicates)."""
    deadline = time.monotonic() + seconds
    while True:
        hits = device.nodes(query, scope=scope)
        if hits:
            return hits[0]
        if time.monotonic() >= deadline:
            raise AssertionError(f"Timed out waiting for any node matching {query!r}")
        time.sleep(0.25)


def web_history(device, _view, capture):
    back = "Navigate Back"
    forward = "Navigate Forward"
    in_page_link = {"label": "a link", "role": "link"}
    load_url = {"label": "Load URL", "role": "button"}
    device.wait(WEB_INITIAL)
    device.wait("~Finished · errors 0 · back false")
    device.wait({"label": back, "enabled": False})
    device.wait({"label": forward, "enabled": False})
    capture("before")
    # Apple WKWebView.loadHTMLString unconditionally sets SessionHistoryVisibility::Hidden
    # (WebPageProxy::loadData), so DUMMY_HTML never enters WKBackForwardList. Navigate via
    # the two live URLs on WebViewScreen ("a link" -> nickel, then "Load URL" -> NativeCmpKit)
    # to build a genuine 2-entry WKBackForwardList and exercise back/forward transitions.
    device.scroll(in_page_link)
    device.tap(in_page_link)
    _wait_any(device, "~nickel", seconds=35)
    device.wait("~Finished · errors 0 · back false", seconds=35)
    device.scroll(load_url)
    device.tap(load_url)
    _wait_any(device, "~NativeCmpKit", seconds=35)
    device.wait("~Finished · errors 0 · back true", seconds=35)
    device.wait({"label": back, "enabled": True})
    device.wait({"label": forward, "enabled": False})
    capture("second-page")
    device.tap(back)
    try:
        device.wait({"label": forward, "enabled": True}, seconds=5)
    except RuntimeError:
        if device.nodes({"label": back, "enabled": True}):
            device.tap(back)
        device.wait({"label": forward, "enabled": True}, seconds=20)
    _wait_any(device, "~nickel", seconds=25)
    device.wait("~Finished · errors 0 · back false", seconds=25)
    device.wait({"label": back, "enabled": False})
    device.tap(forward)
    _wait_any(device, "~NativeCmpKit", seconds=35)
    device.wait("~Finished · errors 0 · back true", seconds=35)
    device.wait({"label": forward, "enabled": False})
    device.wait({"label": back, "enabled": True})
    capture("after")


_PHOTO_TILE_LABEL_RE = re.compile(r"\b(photo|image|screenshot|today)\b", re.I)
_PHOTO_UI_CHROME_LABELS = frozenset({
    "pick image", "choose photo", "no images selected", "picked image",
    "photos", "all photos", "photo library", "collections", "library",
    "recents", "moments", "cancel", "add", "clear", "search", "options",
    "filter", "show selected", "continue", "done", "close",
})


def _scope_all_diag(device):
    try:
        all_nodes = device.nodes({}, scope="all")
    except Exception:
        return "scope_all_unavailable"
    owners = sorted({str(n.get("owner_app") or "unknown")[:48] for n in all_nodes})[:8]
    role_counts = {}
    non_app = 0
    cancel_visible = False
    for n in all_nodes:
        role = str(n.get("role") or "unknown")[:24]
        role_counts[role] = role_counts.get(role, 0) + 1
        if n.get("owner_app") and n.get("owner_app") != APP:
            non_app += 1
        if (n.get("label") or "").strip() == "Cancel":
            cancel_visible = True
    top_roles = ",".join(
        f"{k}:{v}" for k, v in sorted(role_counts.items(), key=lambda item: (-item[1], item[0]))[:6]
    )
    return (
        f"total={len(all_nodes)} non_app={non_app} cancel={cancel_visible} "
        f"owners={owners} roles={top_roles}"
    )


def _resolve_view(device, view):
    if isinstance(view, dict) and view.get("width") and view.get("height"):
        return view
    viewport_fn = getattr(device, "_viewport", None)
    if callable(viewport_fn):
        try:
            resolved = viewport_fn()
            if isinstance(resolved, dict) and resolved.get("width") and resolved.get("height"):
                return resolved
        except Exception:
            pass
    return {"width": 393, "height": 852}


def _find_photo_tiles(device, view):
    # Tier 1: exact iOS PhotosUI tile label prefix ("Photo, ...").
    tiles = [
        node for node in device.nodes("~Photo,", scope="all")
        if node.get("enabled", True)
        and (node.get("bounds") or {}).get("width", 0) > 10
        and (node.get("bounds") or {}).get("height", 0) > 10
    ]
    if tiles:
        return tiles

    try:
        all_nodes = device.nodes({}, scope="all")
    except Exception:
        return []
    if not all_nodes:
        return []

    width, height = view["width"], view["height"]
    max_tile_w = max(120, width // 2)
    max_tile_h = max(120, height // 2)

    # Tier 2: broader iOS 27 PhotosUI accessibility label match.
    tier2 = []
    for node in all_nodes:
        if not node.get("enabled", True):
            continue
        box = node.get("bounds") or {}
        w, h = box.get("width", 0), box.get("height", 0)
        if not (40 <= w <= max_tile_w and 40 <= h <= max_tile_h):
            continue
        if node.get("owner_app") == APP and node.get("role") not in ("image", "cell"):
            continue
        lbl = (node.get("label") or "").strip()
        if not lbl or lbl.casefold() in _PHOTO_UI_CHROME_LABELS:
            continue
        if _PHOTO_TILE_LABEL_RE.search(lbl):
            tier2.append(node)
    if tier2:
        return tier2

    # Tier 3: geometric square-ish thumbnail grid cells below PHPicker Cancel chrome.
    cancel_nodes = [
        n for n in all_nodes
        if (n.get("label") or "").strip() == "Cancel"
        and (n.get("bounds") or {}).get("height", 0) > 0
    ]
    if not cancel_nodes:
        return []
    cancel_bottom = min(
        (n["bounds"]["y"] + n["bounds"]["height"]) for n in cancel_nodes
    )
    tier3 = []
    for node in all_nodes:
        if not node.get("enabled", True):
            continue
        if node.get("owner_app") == APP:
            continue
        if node.get("role") not in ("image", "button", "cell", "other"):
            continue
        lbl = (node.get("label") or "").strip()
        if lbl.casefold() in _PHOTO_UI_CHROME_LABELS:
            continue
        box = node.get("bounds") or {}
        w, h = box.get("width", 0), box.get("height", 0)
        if not (55 <= w <= max_tile_w and 55 <= h <= max_tile_w):
            continue
        if box.get("y", 0) < cancel_bottom + 20:
            continue
        ratio = w / h if h else 0
        if 0.5 <= ratio <= 2.0:
            tier3.append(node)
    return tier3


def _fresh_photo_tiles(device, view=None, *, open_button=None, perm_buttons=(), failure_msg="No photo tiles appeared in PHPicker"):
    resolved_view = _resolve_view(device, view)
    tiles = []
    for open_attempt in range(2 if open_button else 1):
        deadline = time.monotonic() + (20 if open_attempt == 0 else 25)
        tapped_nav = set()
        while time.monotonic() < deadline:
            for perm_btn in perm_buttons:
                if device.nodes(perm_btn, scope="all"):
                    try:
                        device.click(perm_btn, scope="all")
                    except Exception:
                        pass
                    time.sleep(0.5)
                    break
            tiles = _find_photo_tiles(device, resolved_view)
            if tiles:
                break
            # Dismiss first-run interstitials or open photo library/album tabs if shown.
            for nav_btn in ("Continue", "Recents", "All Photos", "Moments", "Library"):
                if nav_btn in tapped_nav:
                    continue
                hits = [
                    n for n in device.nodes(nav_btn, scope="all")
                    if n.get("enabled", True) and n.get("owner_app") != APP
                    and (n.get("bounds") or {}).get("width", 0) > 0
                ]
                if hits:
                    tapped_nav.add(nav_btn)
                    try:
                        device.click(nav_btn, scope="all")
                    except Exception:
                        _tap_box(device, hits[0]["bounds"])
                    time.sleep(0.6)
                    break
            time.sleep(0.25)
        if tiles or not open_button:
            break
        if open_attempt == 0:
            if device.nodes("Cancel", scope="all"):
                try:
                    device.click("Cancel", scope="all")
                    device.wait("Cancel", absent=True, seconds=10, scope="all")
                except Exception:
                    pass
            time.sleep(1.5)
            device.tap(open_button)
    require(bool(tiles), f"{failure_msg} ({_scope_all_diag(device)})")
    stock_years = ("2009", "2010", "2011", "2012")
    fresh = [
        node for node in tiles
        if "today" in (node.get("label") or "").casefold()
        or not any(year in (node.get("label") or "") for year in stock_years)
    ]
    ordered = sorted(
        fresh or tiles,
        key=lambda node: (
            "today" in (node.get("label") or "").casefold(),
            (node.get("bounds") or {}).get("y", 0),
            (node.get("bounds") or {}).get("x", 0),
        ),
    )
    return ordered


def _picker_diag(device, *, bounds=None, kind="image"):
    """Zero-PII enum/geometry summary when a remote picker selection fails."""
    try:
        active = device.ui.inspect(scope="active", force_refresh=True).get("result") or {}
        fg = active.get("foreground_app") or ""
        active_nodes = active.get("nodes") or []
    except Exception:
        fg, active_nodes = "", []
    try:
        all_nodes = device.nodes({}, scope="all")
    except Exception:
        all_nodes = []
    remote_owners = sorted({
        str(n.get("owner_app") or "")
        for n in all_nodes
        if n.get("remote") or (n.get("owner_app") and n.get("owner_app") != APP)
    })
    cancel_nodes = [n for n in all_nodes if (n.get("label") or "") == "Cancel"]
    picker_open = bool(cancel_nodes)
    labels = [str(n.get("label") or "") for n in active_nodes]
    if kind == "contact":
        if any("Contact result: Success" in l for l in labels):
            status_kind = "success"
        elif any("Contact result: Cancelled" in l for l in labels):
            status_kind = "cancelled"
        elif any("Contact result: Error" in l for l in labels):
            if any("did not present" in l for l in labels):
                status_kind = "error:not_presented"
            elif any("view controller" in l.lower() for l in labels):
                status_kind = "error:no_vc"
            elif any("read" in l.lower() or "fetch" in l.lower() for l in labels):
                status_kind = "error:read_failed"
            else:
                status_kind = "error"
        elif any("Contact result: No result yet" in l for l in labels):
            status_kind = "none"
        else:
            status_kind = "other"
    else:
        if any("1 image picked:" in l or "2 images picked:" in l for l in labels):
            status_kind = "picked"
        elif any("Ready to export" in l for l in labels):
            status_kind = "ready"
        elif any("No images selected" in l for l in labels):
            status_kind = "none"
        else:
            status_kind = "other"
    return (
        f"fg={fg} remote_owners={remote_owners} picker_open={picker_open} "
        f"status_kind={status_kind} active_nodes={len(active_nodes)} chosen_bounds={bounds}"
    )


def photos_selection(device, view, capture):
    from PIL import Image

    device.scroll("No images selected")
    device.scroll("Pick Image")
    capture("before")
    device.tap("Pick Image")
    # Simulator devices may also contain Apple's stock SampleContent photos (dated 2009-2012)
    # alongside the newly imported fixture. Pick the newly added tile (preferring Today/recent
    # non-stock tiles, else the bottom-right tile) and still verify the #efad42 fixture pixels below.
    ordered = _fresh_photo_tiles(device, view, open_button="Pick Image")
    capture("picker")
    chosen = ordered[-1]
    bounds = chosen["bounds"]
    device.ui.screenshot()
    reply_result(device.ui.action("pointer.click", {
        "x": bounds["x"] + bounds["width"] // 2,
        "y": bounds["y"] + bounds["height"] // 2,
        "settle": "off",
    }), "pointer.click")
    time.sleep(0.58)
    try:
        device.wait("1 image picked:")
    except RuntimeError as exc:
        raise AssertionError(f"{exc} [{_picker_diag(device, bounds=bounds, kind='image')}]") from None
    device.scroll("Picked image")
    preview = rect(device, "Picked image")
    # Confirm the imported photo actually rendered. A content description
    # can appear while the asynchronous image painter is still loading.
    x = preview["x"] + preview["width"] // 2
    y = preview["y"] + preview["height"] // 2
    deadline = time.monotonic() + 15
    while True:
        with Image.open(BytesIO(device.ui.screenshot())) as frame:
            pixel = frame.convert("RGB").getpixel((x, y))
        if max(abs(channel - expected) for channel, expected in zip(pixel, (239, 173, 66))) <= 20:
            break
        require(time.monotonic() < deadline, "Seeded photo pixels did not appear in the preview")
        time.sleep(0.25)
    capture("after")


def _tap_box(device, bounds):
    device.ui.screenshot()
    reply_result(device.ui.action("pointer.click", {
        "x": bounds["x"] + bounds["width"] // 2,
        "y": bounds["y"] + bounds["height"] // 2,
        "settle": "off",
    }), "pointer.click")


def _drag_aligned_switch_on(device, row_label, view):
    device.scroll(row_label, top_margin=80, bottom_margin=200)
    row = rect(device, row_label)
    row_cy = row["y"] + row["height"] / 2
    switches = [
        n for n in device.nodes({"role": "switch"})
        if inside(n["bounds"], **view) and n.get("enabled", True)
        and abs((n["bounds"]["y"] + n["bounds"]["height"] / 2) - row_cy) <= 64
    ]
    require(len(switches) == 1, f"Expected one enabled switch aligned with {row_label}")
    sbox = switches[0]["bounds"]
    sy = sbox["y"] + sbox["height"] // 2
    device.command("pointer.drag", x=sbox["x"] + 6, y=sy,
                   end_x=sbox["x"] + sbox["width"] - 6, end_y=sy, settle="off")
    time.sleep(0.4)


def _click_first_scope_button(device, labels, *, seconds=12.0, capture=None, capture_name="prompt"):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        for candidate in labels:
            hits = [
                n for n in device.nodes(candidate, scope="all")
                if n.get("enabled", True) and n.get("owner_app") != APP
            ]
            if hits:
                if capture is not None:
                    capture(capture_name)
                try:
                    device.click(candidate, scope="all")
                    device.wait(candidate, absent=True, seconds=4, scope="all")
                except Exception:
                    bounds = hits[0].get("bounds") or {}
                    if bounds.get("width", 0) > 0 and bounds.get("height", 0) > 0:
                        _tap_box(device, bounds)
                        try:
                            device.wait(candidate, absent=True, seconds=4, scope="all")
                        except RuntimeError:
                            pass
                return candidate
        time.sleep(0.25)
    return None


def _doc_picker_open_on_my_iphone(device, *, target_prefix="~profile_picture"):
    deadline = time.monotonic() + 18
    while time.monotonic() < deadline:
        if device.nodes(target_prefix, scope="all"):
            return True
        if device.nodes("On My iPhone", scope="all"):
            device.click("On My iPhone", scope="all")
            time.sleep(0.7)
            if device.nodes(target_prefix, scope="all"):
                return True
        time.sleep(0.3)
    return bool(device.nodes(target_prefix, scope="all"))


def phone_photos_multi(device, view, capture):
    device.wait("No images selected")
    capture("before")
    # 1. Cancel path leaves selection empty (allow sheet presentation settle before tapping Cancel).
    device.tap("Pick Image")
    device.wait("Cancel", seconds=18, scope="all")
    time.sleep(1.0)
    clicked_cancel = _click_first_scope_button(device, ("Cancel",), seconds=10.0)
    require(clicked_cancel is not None, f"Could not tap Cancel in PHPicker ({_picker_diag(device, kind='image')})")
    try:
        device.wait("Cancel", absent=True, seconds=10, scope="all")
        device.wait("No images selected")
    except RuntimeError as exc:
        raise AssertionError(f"{exc} [{_picker_diag(device, kind='image')}]") from None
    # 2. Multi-select 2 seeded PNGs and confirm via Add/Done.
    _drag_aligned_switch_on(device, "Select multiple images?", view)
    device.tap("Pick Image")
    ordered = _fresh_photo_tiles(device, view, open_button="Pick Image")
    require(len(ordered) >= 2, "Expected at least 2 seeded photos for multi-select")
    capture("picker")
    for tile in ordered[-2:]:
        _tap_box(device, tile["bounds"])
        time.sleep(0.6)
    clicked_confirm = _click_first_scope_button(device, ("Add", "~Add", "Done"), seconds=12.0)
    require(clicked_confirm is not None, f"PHPicker multi-select confirm button did not appear ({_picker_diag(device, kind='image')})")
    device.wait("Cancel", absent=True, seconds=12, scope="all")
    device.wait("2 images picked:")
    device.scroll("Picked image")
    capture("after")


def phone_camera_fallback(device, view, capture):
    device.wait("Open Camera")
    device.wait("No photo captured")
    capture("before")
    device.tap("Open Camera")
    # Handle Camera TCC alert if not yet granted, then UIImagePickerController PhotoLibrary fallback.
    ordered = _fresh_photo_tiles(
        device,
        view,
        perm_buttons=("Allow", "OK"),
        failure_msg="No photo tiles appeared in simulator Camera photo-library fallback",
    )
    capture("picker")
    _tap_box(device, ordered[-1]["bounds"])
    time.sleep(0.6)
    device.wait("No photo captured", absent=True)
    device.wait("~Name: ")
    device.wait("~Path: /")
    capture("after")


def phone_files_save(device, view, capture):
    device.wait("Choose Photo")
    device.wait({"label": "Export Photo", "enabled": False})
    capture("before")
    device.tap("Choose Photo")
    ordered = _fresh_photo_tiles(device, view, open_button="Choose Photo")
    chosen_bounds = ordered[-1]["bounds"]
    _tap_box(device, chosen_bounds)
    time.sleep(0.6)
    try:
        device.wait("Ready to export")
    except RuntimeError as exc:
        raise AssertionError(f"{exc} [{_picker_diag(device, bounds=chosen_bounds, kind='image')}]") from None
    device.wait({"label": "Export Photo", "enabled": True})
    # 1. Export cancel path (IO-SAVE-002).
    device.tap("Export Photo")
    device.wait("Cancel", seconds=20, scope="all")
    capture("export-sheet")
    device.click("Cancel", scope="all")
    device.wait("Cancel", absent=True, seconds=12, scope="all")
    device.wait("Save cancelled")
    # 2. Export save #1 ("profile_picture") + #2 ("profile_picture_2") into On My iPhone so
    #    subsequent files-picker, files-preview, share-file, and share-multiple-files have 2 real files.
    for idx, fname in enumerate((None, "profile_picture_2")):
        if fname is not None:
            device.text("File name", fname)
            time.sleep(0.3)
        device.tap("Export Photo")
        save_deadline = time.monotonic() + 20
        saved_clicked = False
        while time.monotonic() < save_deadline:
            enabled_save = [
                n for n in device.nodes("Save", scope="all") if n.get("enabled", True)
            ]
            if enabled_save:
                device.click("Save", scope="all")
                saved_clicked = True
                break
            if device.nodes("On My iPhone", scope="all"):
                device.click("On My iPhone", scope="all")
                time.sleep(0.6)
                continue
            time.sleep(0.3)
        require(saved_clicked, f"UIDocumentPicker Save button did not become enabled (export #{idx + 1})")
        device.wait("Save", absent=True, seconds=15, scope="all")
        device.wait("Saved successfully")
    capture("after")


def phone_files_picker_and_directory(device, view, capture):
    device.wait("No files selected")
    capture("before")
    # 1. Single pick + kotlinx-io streaming verification (IO-CTX-001, IO-FILE-001, IO-PICK-001).
    device.tap("Pick Files")
    require(_doc_picker_open_on_my_iphone(device), "Exported profile_picture did not appear in Files")
    capture("picker")
    device.click("~profile_picture", scope="all")
    device.wait("Files picked (1):")
    device.wait("~bytes read in")
    # 2. Filter chip check (IO-PICK-004; avoid "Image" chip which routes to PHPicker).
    device.scroll("PDF")
    device.tap("PDF")
    device.scroll("Pick Files")
    device.tap("Pick Files")
    device.wait("Cancel", seconds=18, scope="all")
    device.click("Cancel", scope="all")
    device.wait("Cancel", absent=True, seconds=10, scope="all")
    device.scroll("All")
    device.tap("All")
    # 3. Multi-select 2 exported files (IO-PICK-002).
    _drag_aligned_switch_on(device, "Select multiple files?", view)
    device.scroll("Pick Files")
    device.tap("Pick Files")
    require(_doc_picker_open_on_my_iphone(device), "Exported files missing in multi-select Files picker")
    device.click("~profile_picture_2", scope="all")
    time.sleep(0.35)
    # Pick the other profile_picture item (non-_2) if distinct, else pick first 2 matching tiles.
    candidates = [
        n for n in device.nodes("~profile_picture", scope="all")
        if "_2" not in (n.get("label") or "")
    ]
    if candidates:
        _tap_box(device, candidates[0]["bounds"])
    else:
        all_tiles = device.nodes("~profile_picture", scope="all")
        require(len(all_tiles) >= 2, "Expected 2 exported profile_picture tiles")
        _tap_box(device, all_tiles[0]["bounds"])
    time.sleep(0.35)
    device.wait("Open", seconds=12, scope="all")
    device.click("Open", scope="all")
    device.wait("Open", absent=True, seconds=12, scope="all")
    device.wait("Files picked (2):")
    # 4. Directory pick (IO-PICK-003).
    device.scroll("Pick Directory")
    device.tap("Pick Directory")
    device.wait("Open", seconds=18, scope="all")
    device.click("Open", scope="all")
    device.wait("Open", absent=True, seconds=12, scope="all")
    device.wait("Files picked (1):")
    device.wait("Directory, not streamed")
    capture("after")


def phone_files_preview(device, _view, capture):
    device.wait("~Preview available: true")
    device.wait("No file selected")
    device.wait({"label": "Preview file", "enabled": False})
    capture("before")
    # 1. Cancel path.
    device.tap("Pick a file")
    device.wait("Cancel", seconds=18, scope="all")
    device.click("Cancel", scope="all")
    device.wait("Cancel", absent=True, seconds=10, scope="all")
    device.wait("File selection cancelled")
    # 2. Pick exported PNG and open QuickLook (SHARE-PREVIEW-001).
    device.tap("Pick a file")
    require(_doc_picker_open_on_my_iphone(device), "Exported profile_picture missing in File Preview picker")
    device.click("~profile_picture", scope="all")
    device.wait("~Selected: profile_picture")
    device.wait({"label": "Preview file", "enabled": True})
    device.tap("Preview file")
    device.wait("Done", seconds=20, scope="all")
    capture("preview")
    device.click("Done", scope="all")
    device.wait("Done", absent=True, seconds=12, scope="all")
    device.wait("Preview result: Dismissed")
    capture("after")


def phone_share_file(device, view, capture):
    device.scroll("Pick a file")
    device.wait({"label": "Share File", "role": "button", "enabled": False})
    capture("before")
    device.tap("Pick a file")
    require(_doc_picker_open_on_my_iphone(device), "Exported profile_picture missing in Share File picker")
    device.click("~profile_picture", scope="all")
    device.wait("~Picked: profile_picture")
    device.wait({"label": "Share File", "role": "button", "enabled": True})
    _phone_share_dismiss(device, view, capture, button_label="Share File", capture_before=False)


def phone_share_multiple_files(device, view, capture):
    device.scroll("Pick up to 3 files")
    device.wait({"label": "Share Multiple Files", "role": "button", "enabled": False})
    capture("before")
    device.tap("Pick up to 3 files")
    require(_doc_picker_open_on_my_iphone(device), "Exported files missing in Share Multiple Files picker")
    device.click("~profile_picture_2", scope="all")
    time.sleep(0.35)
    others = [
        n for n in device.nodes("~profile_picture", scope="all")
        if "_2" not in (n.get("label") or "")
    ]
    if others:
        _tap_box(device, others[0]["bounds"])
    else:
        tiles = device.nodes("~profile_picture", scope="all")
        require(len(tiles) >= 2, "Expected 2 exported files for multi-share")
        _tap_box(device, tiles[0]["bounds"])
    time.sleep(0.35)
    device.wait("Open", seconds=12, scope="all")
    device.click("Open", scope="all")
    device.wait("Open", absent=True, seconds=12, scope="all")
    device.wait("Picked 2 files")
    device.wait({"label": "Share Multiple Files", "role": "button", "enabled": True})
    _phone_share_dismiss(device, view, capture, button_label="Share Multiple Files", capture_before=False)


def phone_navigation_tabs(device, view, capture):
    device.wait("Favorites")
    tabs = [scaffold_tab(device, label, view) for label in ("Home", "Favorite", "Profile")]
    capture("before")
    tap_point(device, tabs[0]["x"] + tabs[0]["width"] // 2, tabs[0]["y"] + tabs[0]["height"] // 2)
    device.wait("Welcome")
    device.scroll("~Dashboard")
    capture("home")
    tap_point(device, tabs[2]["x"] + tabs[2]["width"] // 2, tabs[2]["y"] + tabs[2]["height"] // 2)
    device.wait("ACCOUNT")
    device.wait("Log Out")
    capture("profile")
    device.tap("Back")
    device.wait("#home.search")
    capture("after")


def phone_progress(device, _view, capture):
    for label in ("Default", "60dp", "90dp", "Cupertino Activity Indicator", "Shared eight-spoke spinner"):
        device.wait(label)
    before = capture("before")
    require(before is not None, "Missing initial progress spinner frame")
    deadline = time.monotonic() + 10
    while True:
        time.sleep(0.6)
        after = capture("after")
        if after and after != before:
            return
        require(time.monotonic() < deadline, "Progress indicators did not animate across frames")


def _toggle_row_switch(device, row_label, expected_label, view, *, turn_on):
    row = rect(device, row_label)
    row_cy = row["y"] + row["height"] / 2
    candidates = [
        n for n in device.nodes({"role": "switch"})
        if inside(n["bounds"], **view) and n.get("enabled", True)
        and abs((n["bounds"]["y"] + n["bounds"]["height"] / 2) - row_cy) <= 80
    ]
    require(bool(candidates), f"Expected an enabled switch aligned with {row_label}")
    box = min(
        candidates,
        key=lambda n: abs((n["bounds"]["y"] + n["bounds"]["height"] / 2) - row_cy),
    )["bounds"]
    y = box["y"] + box["height"] // 2
    x0 = box["x"] + 6
    x1 = box["x"] + box["width"] - 6
    if not turn_on:
        x0, x1 = x1, x0
    device.command("pointer.drag", x=x0, y=y, end_x=x1, end_y=y, settle="off")
    try:
        device.wait(expected_label, seconds=4)
    except RuntimeError:
        tap_point(device, box["x"] + box["width"] // 2, y)
        device.wait(expected_label, seconds=10)


def phone_switches(device, view, capture):
    device.wait("Wi-Fi: off")
    device.wait("Notifications: on")
    device.wait("Dark Mode: off")
    device.wait("Cupertino Switch (parity control)")
    capture("before")
    _toggle_row_switch(device, "Wi-Fi: off", "Wi-Fi: on", view, turn_on=True)
    _toggle_row_switch(device, "Notifications: on", "Notifications: off", view, turn_on=False)
    capture("after")


def phone_showcase_progress(device, _view, capture):
    device.scroll("48dp")
    for label in ("Default", "48dp", "Colored"):
        device.wait(label)
    before = capture("before")
    require(before is not None, "Missing initial showcase progress frame")
    deadline = time.monotonic() + 10
    while True:
        time.sleep(0.6)
        after = capture("after")
        if after and after != before:
            return
        require(time.monotonic() < deadline, "Showcase progress indicators did not animate across frames")


def _open_showcase_pickers_tab(device, view):
    device.wait("Clicked 0", seconds=15)
    for attempt in range(3):
        pickers_tab = scaffold_tab(device, "Pickers", view)
        if attempt == 2:
            try:
                device.click("Pickers")
            except Exception:
                _tap_box(device, pickers_tab)
        else:
            _tap_box(device, pickers_tab)
        try:
            device.wait("Tap the button to open the menu", seconds=8 if attempt < 2 else 15)
            return
        except RuntimeError:
            if attempt == 2:
                raise
            time.sleep(0.4)


def phone_showcase_dropdown(device, view, capture):
    _open_showcase_pickers_tab(device, view)
    device.scroll("Context actions")
    row = rect(device, "Context actions")
    row_cy = row["y"] + row["height"] / 2
    capture("before")
    for action, expected in (("Copy", "Copied!"), ("Share", "Shared!")):
        candidates = [
            n for n in device.nodes("More options")
            if inside(n["bounds"], **view)
            and abs((n["bounds"]["y"] + n["bounds"]["height"] / 2) - row_cy) <= 64
        ]
        require(len(candidates) == 1, "Expected one context-actions More options button")
        box = candidates[0]["bounds"]
        for open_attempt in range(2):
            tap_point(device, box["x"] + box["width"] // 2, box["y"] + box["height"] // 2)
            try:
                device.wait("Copy", seconds=8 if open_attempt == 0 else 20)
                break
            except RuntimeError:
                if open_attempt == 1:
                    raise
                time.sleep(0.4)
        device.wait("Share")
        device.wait("Delete")
        device.click(action, scope="all")
        device.wait(action, absent=True)
        device.wait(expected)
    capture("after")


def _advance_picker_wheel(device, target, readout_fn, before):
    if isinstance(target, dict) and "x" in target:
        boxes = [target]
    else:
        ordered = [w["bounds"] if isinstance(w, dict) and "bounds" in w else w for w in target]
        # Prefer minute/day wheel (index 1) first when multiple wheels exist (avoids AM/PM bounce).
        boxes = ([ordered[1], ordered[0]] + ordered[2:]) if len(ordered) >= 2 else ordered
    device.ui.screenshot()
    after = before
    for wbox in boxes:
        cx = int(wbox["x"] + wbox["width"] // 2)
        cy = int(wbox["y"] + wbox["height"] // 2)
        # Adjacent row taps trigger UIPickerTableView animated scroll without verticalScroll contention.
        for dy in (32, -32, 64, -64):
            _tap_box(device, {"x": cx - 4, "y": cy + dy - 4, "width": 8, "height": 8})
            time.sleep(0.55)
            after = readout_fn()
            if after != before:
                return after
        for sy, ey in ((cy + 40, cy - 40), (cy - 40, cy + 40)):
            device.command("pointer.swipe", x=cx, y=sy, end_x=cx, end_y=ey, duration_ms=420, settle="off")
            time.sleep(0.55)
            after = readout_fn()
            if after != before:
                return after
    return after


def phone_showcase_date_time(device, view, capture):
    _open_showcase_pickers_tab(device, view)
    device.scroll("AdaptiveDatePicker", top_margin=80, bottom_margin=260)
    before_date = _section_readout(device, "AdaptiveDatePicker", "Selected:", view)["label"]
    capture("before")
    date_y = rect(device, "AdaptiveDatePicker")["y"]
    days = _calendar_day_buttons(device, view, min_y=date_y)
    require(len(days) >= 5, "Expected visible calendar day buttons under Showcase AdaptiveDatePicker")
    updated = False
    for cand in (days[-3], days[2]):
        b = cand["bounds"]
        tap_point(device, b["x"] + b["width"] // 2, b["y"] + b["height"] // 2)
        time.sleep(0.45)
        after_date = _section_readout(device, "AdaptiveDatePicker", "Selected:", view)["label"]
        if after_date != before_date and "None" not in after_date:
            updated = True
            break
    require(updated, "Showcase AdaptiveDatePicker selection did not update")
    device.scroll("AdaptiveTimePicker", top_margin=80, bottom_margin=320)
    before_time = _section_readout(device, "AdaptiveTimePicker", "Selected:", view)["label"]
    time_y = rect(device, "AdaptiveTimePicker")["y"]
    wheels = _picker_wheels(device, view, min_y=time_y)
    require(bool(wheels), "No UIPickerWheel found under Showcase AdaptiveTimePicker")
    after_time = _advance_picker_wheel(
        device, wheels,
        lambda: _section_readout(device, "AdaptiveTimePicker", "Selected:", view)["label"],
        before_time,
    )
    require(after_time != before_time, "Showcase AdaptiveTimePicker readout did not change after wheel drag")
    capture("after")


def phone_showcase_switches_sliders(device, view, capture):
    device.scroll("AdaptiveSwitch")
    device.wait("Notifications")
    device.wait("Enabled")
    device.scroll("Dark Mode", top_margin=80, bottom_margin=200)
    device.wait("Off")
    capture("before")
    _toggle_row_switch(device, "Dark Mode", "On", view, turn_on=True)
    device.scroll("AdaptiveSlider")
    device.scroll("~Brightness")
    device.scroll("~Volume")
    capture("after")


def phone_slider_variants(device, _view, capture):
    device.wait("Brightness — 50%")
    device.wait("Volume — 75%")
    device.wait("Custom range 0..100 — 40 / 100")
    device.wait("Discrete 0..5 (4 steps) — 2 / 5")
    capture("before")
    drag_slider(device, rect(device, "Brightness"), 0.5, 1.0)
    device.wait("Brightness — 100%")
    drag_slider(device, rect(device, "Volume"), 0.75, 0.0)
    device.wait("Volume — 0%")
    disabled = {"label": "Disabled", "enabled": False}
    device.scroll(disabled)
    device.wait("Disabled — 40%")
    drag_slider(device, rect(device, disabled), 0.4, 0.9)
    device.wait("Disabled — 40%")
    device.wait(disabled)
    capture("after")


def phone_glass_native_fallback(device, view, capture):
    if device.nodes("Liquid Glass requires iOS 26 or newer"):
        device.wait("AdaptiveButton, AdaptiveSwitch and AdaptiveSlider provide the Cupertino fallback on this runtime.")
        capture("before")
        capture("after")
        return
    device.wait("Glass click 0")
    device.wait("Glass bordered")
    device.wait("Glass plain")
    device.wait({"label": "Glass disabled", "enabled": False})
    capture("before")
    device.tap("Glass click 0")
    device.wait("Glass click 1")
    device.scroll("Glass switch: true")
    switches = [
        n for n in device.nodes({"role": "switch"})
        if inside(n["bounds"], **view) and n.get("enabled", True)
    ]
    require(len(switches) == 1, "Expected one enabled LiquidGlassSwitch")
    sbox = switches[0]["bounds"]
    sy = sbox["y"] + sbox["height"] // 2
    device.command("pointer.drag", x=sbox["x"] + sbox["width"] - 6, y=sy,
                   end_x=sbox["x"] + 6, end_y=sy, settle="off")
    try:
        device.wait("Glass switch: false", seconds=4)
    except RuntimeError:
        tap_point(device, sbox["x"] + sbox["width"] // 2, sy)
        device.wait("Glass switch: false", seconds=10)
    device.scroll("Glass slider: 45%")
    sliders = [
        n for n in device.nodes({"role": "slider"})
        if inside(n["bounds"], **view) and n.get("enabled", True)
    ]
    if not sliders:
        sliders = [
            n for n in device.nodes({"role": "adjustable"})
            if inside(n["bounds"], **view) and n.get("enabled", True)
        ]
    require(len(sliders) == 1, "Expected one enabled LiquidGlassSlider")
    drag_slider(device, sliders[0]["bounds"], 0.45, 1.0)
    device.wait("Glass slider: 100%")
    capture("after")


def phone_geo_math(device, _view, capture):
    device.scroll("Distance (0,0) to (0,1)")
    device.wait("~111.19")
    device.scroll("Bearing (0,0) to (0,1)")
    device.wait("90.0 degrees")
    device.scroll("Bearing (0,0) to (1,0)")
    device.wait("0.0 degrees")
    device.scroll("Live tracking: outside this demo")
    device.wait("~The iOS, desktop and web trackers report an unsupported state.")
    capture("before")
    device.tap("Back")
    device.wait("#home.search")
    capture("after")


_SHARE_DISMISS_LABELS = ("Close", "Cancel", "Dismiss", "Done")
_SHARE_SHEET_MARKERS = ("Copy", "Save to Files", "AirDrop", "Print", "Edit Actions...", "Markup", "Add to Reading List")


def _phone_share_dismiss(device, view, capture, *, button_label, capture_before=True):
    btn = {"label": button_label, "role": "button"}
    device.scroll(btn)
    device.wait(btn)
    if capture_before:
        capture("before")
    device.tap(btn)
    dismiss_label = None
    dismiss_hits = []
    sheet_visible = False
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        for candidate in _SHARE_DISMISS_LABELS:
            hits = [
                n for n in device.nodes(candidate, scope="all")
                if n.get("enabled", True) and (n.get("bounds") or {}).get("width", 0) > 0
            ]
            if hits:
                dismiss_label = candidate
                dismiss_hits = hits
                break
        if dismiss_label:
            break
        if any(device.nodes(marker, scope="all") for marker in _SHARE_SHEET_MARKERS):
            sheet_visible = True
            # Give a brief beat for Close/Cancel chrome to appear, then proceed with swipe dismiss.
            time.sleep(0.5)
            for candidate in _SHARE_DISMISS_LABELS:
                hits = [
                    n for n in device.nodes(candidate, scope="all")
                    if n.get("enabled", True) and (n.get("bounds") or {}).get("width", 0) > 0
                ]
                if hits:
                    dismiss_label = candidate
                    dismiss_hits = hits
                    break
            break
        time.sleep(0.25)
    require(
        dismiss_label is not None or sheet_visible,
        f"Native share sheet did not expose Close/Cancel for {button_label} ({_scope_all_diag(device)})",
    )
    capture("sheet")
    if dismiss_label is not None:
        try:
            device.click(dismiss_label, scope="all")
            device.wait(dismiss_label, absent=True, seconds=4, scope="all")
        except Exception:
            _tap_box(device, dismiss_hits[0]["bounds"])
            device.wait(dismiss_label, absent=True, seconds=10, scope="all")
    else:
        resolved = _resolve_view(device, view)
        w, h = resolved["width"], resolved["height"]
        device.command(
            "pointer.swipe",
            x=w // 2,
            y=h * 35 // 100,
            end_x=w // 2,
            end_y=h * 92 // 100,
            duration_ms=420,
            settle="off",
        )
        time.sleep(0.6)
        if not device.nodes("Last result: Dismissed"):
            tap_point(device, w // 2, 60)
            time.sleep(0.5)
    device.scroll("Last result: Dismissed")
    device.wait("Last result: Dismissed")
    capture("after")


def phone_share_text(device, view, capture):
    _phone_share_dismiss(device, view, capture, button_label="Share Text")


def phone_share_url(device, view, capture):
    _phone_share_dismiss(device, view, capture, button_label="Share URL")


def _section_readout(device, section_title, prefix, view):
    title = rect(device, section_title)
    matches = [
        n for n in device.nodes(f"~{prefix}")
        if inside(n["bounds"], **view) and n["bounds"]["y"] >= title["y"]
    ]
    require(bool(matches), f"No readout '{prefix}' below {section_title}")
    return min(matches, key=lambda n: n["bounds"]["y"])


def _calendar_day_buttons(device, view, *, min_y=0, max_y=None, scope=None):
    hi = max_y if max_y is not None else view["height"]
    out = []
    for n in device.nodes({"role": "button"}, scope=scope):
        lbl = (n.get("label") or "").strip()
        box = n.get("bounds") or {}
        if (n.get("enabled", True) and inside(box, **view)
                and min_y <= box["y"] <= hi
                and re.search(r"\b(?:[1-9]|1[0-9]|2[0-8])\b", lbl)
                and box["width"] <= 90 and box["height"] <= 90):
            out.append(n)
    return sorted(out, key=lambda n: (n["bounds"]["y"], n["bounds"]["x"]))


def phone_date_inline(device, view, capture):
    device.scroll("Inline picker", top_margin=80, bottom_margin=260)
    before_lbl = _section_readout(device, "Inline picker", "Selected:", view)["label"]
    capture("before")
    title_y = rect(device, "Inline picker")["y"]
    days = _calendar_day_buttons(device, view, min_y=title_y)
    require(len(days) >= 5, "Expected visible calendar day buttons in Inline picker")
    for candidate in (days[-3], days[2]):
        box = candidate["bounds"]
        tap_point(device, box["x"] + box["width"] // 2, box["y"] + box["height"] // 2)
        time.sleep(0.45)
        after_lbl = _section_readout(device, "Inline picker", "Selected:", view)["label"]
        if after_lbl != before_lbl:
            capture("after")
            return
    raise AssertionError("Inline picker readout did not change after day selection")


def phone_date_compact(device, view, capture):
    device.scroll("Compact picker", top_margin=80, bottom_margin=160)
    readout = _section_readout(device, "Compact picker", "Selected:", view)
    before_lbl = readout["label"]
    row_cy = readout["bounds"]["y"] + readout["bounds"]["height"] / 2
    capture("before")
    pills = [
        n for n in device.nodes({"enabled": True})
        if inside(n["bounds"], **view)
        and abs((n["bounds"]["y"] + n["bounds"]["height"] / 2) - row_cy) <= 48
        and n["bounds"]["x"] > readout["bounds"]["x"] + 20
    ]
    require(bool(pills), "Compact date picker pill not found")
    pbox = max(pills, key=lambda n: n["bounds"]["x"])["bounds"]
    # 1) Open and dismiss outside -> selection unchanged (UI-DATE-002)
    tap_point(device, pbox["x"] + pbox["width"] // 2, pbox["y"] + pbox["height"] // 2)
    time.sleep(0.6)
    days = _calendar_day_buttons(device, view, scope="all")
    require(len(days) >= 5, "Compact popover calendar did not open")
    tap_point(device, 20, view["height"] - 40)
    time.sleep(0.5)
    require(_section_readout(device, "Compact picker", "Selected:", view)["label"] == before_lbl,
            "Dismissing compact popover altered selection")
    # 2) Open again and pick a different day -> selection updates
    tap_point(device, pbox["x"] + pbox["width"] // 2, pbox["y"] + pbox["height"] // 2)
    time.sleep(0.6)
    days = _calendar_day_buttons(device, view, scope="all")
    for cand in (days[-3], days[2]):
        b = cand["bounds"]
        tap_point(device, b["x"] + b["width"] // 2, b["y"] + b["height"] // 2)
        time.sleep(0.45)
        tap_point(device, 20, view["height"] - 40)
        time.sleep(0.45)
        if _section_readout(device, "Compact picker", "Selected:", view)["label"] != before_lbl:
            capture("after")
            return
        tap_point(device, pbox["x"] + pbox["width"] // 2, pbox["y"] + pbox["height"] // 2)
        time.sleep(0.5)
    raise AssertionError("Compact picker selection did not update")


def phone_date_range(device, view, capture):
    device.scroll("Range picker", top_margin=80, bottom_margin=260)
    device.wait("Range: None to None")
    capture("before")
    title_y = rect(device, "Range picker")["y"]
    days = _calendar_day_buttons(device, view, min_y=title_y)
    require(len(days) >= 8, "Expected visible day buttons in Range picker")
    for idx in (3, 6):
        b = days[idx]["bounds"]
        tap_point(device, b["x"] + b["width"] // 2, b["y"] + b["height"] // 2)
        time.sleep(0.45)
    completed = _section_readout(device, "Range picker", "Range:", view)["label"]
    require("None" not in completed, f"Range picker did not populate start and end: {completed}")
    capture("range-complete")
    mid = days[4]["bounds"]
    tap_point(device, mid["x"] + mid["width"] // 2, mid["y"] + mid["height"] // 2)
    time.sleep(0.45)
    restarted = _section_readout(device, "Range picker", "Range:", view)["label"]
    require(restarted != completed, "Tapping inside completed range did not start a new range")
    capture("after")


def _picker_wheels(device, view, *, min_y):
    # simax emits UIAccessibilityTraitAdjustable as role="adjustable" (never "pickerwheel").
    # Requiring height >= 48 excludes horizontal UISliders while matching UIPickerView/UIDatePicker wheels;
    # checking wheel center keeps 216pt wheels near the bottom edge selectable even when bottom clips.
    w_lim = view["width"]
    h_lim = view["height"]
    for role in ("pickerwheel", "adjustable"):
        wheels = []
        for n in device.nodes({"role": role}):
            b = n.get("bounds") or {}
            bw, bh = b.get("width", 0), b.get("height", 0)
            bx, by = b.get("x", 0), b.get("y", 0)
            cy = by + bh / 2
            if bw > 0 and bh >= 48 and 0 <= bx < w_lim and by >= min_y - 20 and min_y <= cy <= h_lim - 16:
                wheels.append(n)
        if wheels:
            return sorted(wheels, key=lambda n: (n["bounds"]["y"], n["bounds"]["x"]))
    return []


def phone_date_wheels(device, view, capture):
    device.scroll("Wheels picker (iOS)", top_margin=80, bottom_margin=380)
    before_lbl = _section_readout(device, "Wheels picker (iOS)", "Selected:", view)["label"]
    capture("before")
    title_y = rect(device, "Wheels picker (iOS)")["y"]
    wheels = _picker_wheels(device, view, min_y=title_y)
    for _ in range(2):
        if wheels:
            break
        gx = max(view["width"] // 2, view["width"] - 10)
        device.command(
            "pointer.swipe", x=gx, y=view["height"] * 76 // 100,
            end_x=gx, end_y=view["height"] * 28 // 100, duration_ms=520, settle="off",
        )
        time.sleep(0.55)
        title_y = rect(device, "Wheels picker (iOS)")["y"]
        wheels = _picker_wheels(device, view, min_y=title_y)
    require(bool(wheels), "No UIPickerWheel found under Wheels picker (iOS)")
    after_lbl = _advance_picker_wheel(
        device, wheels,
        lambda: _section_readout(device, "Wheels picker (iOS)", "Selected:", view)["label"],
        before_lbl,
    )
    require(after_lbl != before_lbl, "Wheels picker readout did not change after wheel drag")
    capture("after")


def phone_time_local_24h(device, view, capture):
    device.wait("Selected time: 19:20")
    capture("before")
    r1 = rect(device, "Selected time: 19:20")
    wheels1 = _picker_wheels(device, view, min_y=r1["y"])
    require(bool(wheels1), "No UIPickerWheel found under default AdaptiveTimePicker")
    after_12 = _advance_picker_wheel(
        device, wheels1,
        lambda: device.wait("~Selected time:")["label"],
        "Selected time: 19:20",
    )
    require(after_12 != "Selected time: 19:20", "Default time picker readout did not change")
    device.scroll("~24-hour state:", top_margin=80, bottom_margin=320)
    r2_node = device.wait("~24-hour state:")
    before_24 = r2_node["label"]
    wheels24 = _picker_wheels(device, view, min_y=r2_node["bounds"]["y"])
    if not wheels24:
        gx = max(view["width"] // 2, view["width"] - 10)
        device.command(
            "pointer.swipe", x=gx, y=view["height"] * 76 // 100,
            end_x=gx, end_y=view["height"] * 28 // 100, duration_ms=520, settle="off",
        )
        time.sleep(0.55)
        r2_node = device.wait("~24-hour state:")
        wheels24 = _picker_wheels(device, view, min_y=r2_node["bounds"]["y"])
    require(bool(wheels24), "No UIPickerWheel found under 24-hour AdaptiveTimePicker")
    after_24 = _advance_picker_wheel(
        device, wheels24,
        lambda: device.wait("~24-hour state:")["label"],
        before_24,
    )
    require(after_24 != before_24, "24-hour time picker readout did not change")
    capture("after")


def _permission_card_controls(device, perm_name, view):
    device.scroll(perm_name, top_margin=80, bottom_margin=320, max_swipes=26)
    for attempt in range(3):
        title = rect(device, perm_name)
        ty = title["y"]
        granted_hits = [
            n for n in device.nodes("~Is permission granted:")
            if inside(n["bounds"], **view) and n["bounds"]["y"] > ty
        ]
        status_hits = [
            n for n in device.nodes("~Status:")
            if inside(n["bounds"], **view) and n["bounds"]["y"] > ty
        ]
        req_hits = [
            n for n in device.nodes("Request permission")
            if inside(n["bounds"], **view) and n["bounds"]["y"] > ty
        ]
        if granted_hits and status_hits and req_hits:
            return (
                min(granted_hits, key=lambda n: n["bounds"]["y"]),
                min(status_hits, key=lambda n: n["bounds"]["y"]),
                min(req_hits, key=lambda n: n["bounds"]["y"]),
            )
        if attempt < 2:
            cx = view["width"] // 2
            device.command(
                "pointer.swipe", x=cx, y=view["height"] * 62 // 100,
                end_x=cx, end_y=view["height"] * 40 // 100, duration_ms=520, settle="off",
            )
            time.sleep(0.55)
    raise RuntimeError(
        f"Permission card controls for {perm_name} not fully visible below y={ty} "
        f"(granted={len(granted_hits)}, status={len(status_hits)}, request={len(req_hits)})"
    )


def _make_storage_permission_journey(perm_name):
    def _run(device, view, capture):
        capture("before")
        granted, status, req_btn = _permission_card_controls(device, perm_name, view)
        require(granted["label"] == "Is permission granted: true", f"{perm_name} not granted on iOS")
        b = req_btn["bounds"]
        tap_point(device, b["x"] + b["width"] // 2, b["y"] + b["height"] // 2)
        time.sleep(0.4)
        granted2, status2, _ = _permission_card_controls(device, perm_name, view)
        require(granted2["label"] == "Is permission granted: true" and "Granted" in status2["label"],
                f"{perm_name} did not remain Granted: {status2['label']}")
        capture("after")
    return _run


_SIMULATOR_PERMISSION_STATUSES = (
    "Granted", "Denied", "DeniedAlways", "Unsupported", "NotDetermined",
    "Restricted", "NotGranted", "Limited",
)


def _make_simulator_permission_journey(perm_name, alert_buttons=("Allow", "OK")):
    def _run(device, view, capture):
        capture("before")
        _granted, _status, req_btn = _permission_card_controls(device, perm_name, view)
        b = req_btn["bounds"]
        tap_point(device, b["x"] + b["width"] // 2, b["y"] + b["height"] // 2)
        _click_first_scope_button(device, alert_buttons, seconds=5.0, capture=capture)
        time.sleep(0.4)
        g2, s2, _ = _permission_card_controls(device, perm_name, view)
        status_lbl = s2["label"]
        require(
            g2["label"] == "Is permission granted: true"
            or any(token in status_lbl for token in _SIMULATOR_PERMISSION_STATUSES),
            f"{perm_name} reported unexpected simulator status: {g2['label']} / {status_lbl}",
        )
        capture("after")
    return _run


def _make_tcc_permission_journey(perm_name, alert_buttons, *, max_prompts=1):
    def _run(device, view, capture):
        before_sha = capture("before")
        granted, _status, req_btn = _permission_card_controls(device, perm_name, view)
        # Let any LazyColumn fling settle before tapping so the click is not eaten as a fling cancel.
        time.sleep(0.55)
        granted, _status, req_btn = _permission_card_controls(device, perm_name, view)
        _tap_box(device, req_btn["bounds"])
        if granted["label"] != "Is permission granted: true":
            clicked_any = False
            for tap_attempt in range(3):
                for step in range(max_prompts):
                    clicked = _click_first_scope_button(
                        device, alert_buttons,
                        seconds=(8.0 if tap_attempt == 0 else 5.0) if step == 0 else 10.0,
                        capture=capture if (step == 0 and not clicked_any) else None,
                    )
                    if clicked is None:
                        break
                    clicked_any = True
                    time.sleep(0.4)
                if clicked_any:
                    break
                g_now, _s_now, req_btn = _permission_card_controls(device, perm_name, view)
                if g_now["label"] == "Is permission granted: true" or tap_attempt == 2:
                    break
                time.sleep(0.55)
                _tap_box(device, req_btn["bounds"])
        deadline = time.monotonic() + 18
        last_status = ""
        while time.monotonic() < deadline:
            g2, s2, _ = _permission_card_controls(device, perm_name, view)
            last_status = s2["label"]
            if g2["label"] == "Is permission granted: true":
                after_sha = capture("after")
                if after_sha and before_sha and after_sha == before_sha:
                    # Already-granted card at top of screen (e.g. Camera pre-granted on iOS 27 Simulator):
                    # verify granted state persists across Home -> Permissions navigation (PERM-STATE-001).
                    device.tap("Back")
                    device.wait("#home.search", seconds=12)
                    capture("returned-home")
                    open_home_entry(device, "#home.entry.Permissions", view)
                    g3, s3, _ = _permission_card_controls(device, perm_name, view)
                    require(
                        g3["label"] == "Is permission granted: true",
                        f"{perm_name} granted state did not persist across navigation ({s3['label']})",
                    )
                    capture("after")
                return
            _click_first_scope_button(device, alert_buttons, seconds=0.5)
            time.sleep(0.3)
        raise AssertionError(
            f"{perm_name} permission did not transition to Granted "
            f"(observed: {last_status}; {_scope_all_diag(device)})"
        )
    return _run


phone_permission_notification = _make_tcc_permission_journey(
    "Notification", ("Allow Notifications", "Allow", "OK")
)


def phone_permission_multiple(device, _view, capture):
    device.wait("Request permissions")
    capture("before")
    device.tap("Request permissions")
    for step in range(3):
        clicked = _click_first_scope_button(
            device, ("Allow", "OK"),
            seconds=10.0 if step == 0 else 4.0,
            capture=capture if step == 0 else None,
        )
        if clicked is None:
            break
        time.sleep(0.4)
    deadline = time.monotonic() + 18
    while time.monotonic() < deadline:
        if device.nodes("All permissions granted: true"):
            capture("after")
            return
        _click_first_scope_button(device, ("Allow", "OK"), seconds=0.5)
        time.sleep(0.3)
    observed = [n.get("label") for n in device.nodes("~All permissions granted:")]
    raise AssertionError(f"Multiple permissions (Camera, RecordAudio) did not become all granted (observed: {observed})")


def phone_date_picker_bounds(device, view, capture):
    device.scroll("Range: Any date")
    device.scroll("From today")
    device.scroll("Weekdays only")
    capture("before")
    device.scroll("From today")
    device.tap("From today")
    device.wait("Range: From today")
    device.scroll("Next 30 days")
    device.tap("Next 30 days")
    device.wait("Range: Next 30 days")
    device.scroll("Weekdays only")
    row = rect(device, "Weekdays only")
    row_cy = row["y"] + row["height"] / 2
    switches = [
        n for n in device.nodes({"role": "switch"})
        if inside(n["bounds"], **view) and n.get("enabled", True)
        and abs((n["bounds"]["y"] + n["bounds"]["height"] / 2) - row_cy) <= 64
    ]
    require(len(switches) == 1, "Expected one enabled switch aligned with Weekdays only")
    sbox = switches[0]["bounds"]
    sy = sbox["y"] + sbox["height"] // 2
    device.command("pointer.drag", x=sbox["x"] + 6, y=sy,
                   end_x=sbox["x"] + sbox["width"] - 6, end_y=sy, settle="off")
    time.sleep(0.4)
    capture("after")


_SAMPLE_CONTACT_NAMES = (
    "Jane Qualification",
    "Kate Bell",
    "John Appleseed",
    "Anna Haro",
    "Daniel Higgins Jr.",
    "David Taylor",
    "Hank Zakroff",
)


def phone_contacts_otp(device, _view, capture):
    device.scroll("Pick one contact")
    device.wait("Contact result: No result yet")
    capture("before")
    picked = False
    for attempt in range(2):
        device.tap("Pick one contact")
        try:
            device.wait("Cancel", seconds=18, scope="all")
        except RuntimeError as exc:
            if attempt == 0 and device.nodes("~Contact result: Error"):
                continue
            raise AssertionError(f"{exc} [{_picker_diag(device, bounds=None, kind='contact')}]") from None
        chosen = None
        chosen_node = None
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            for name in _SAMPLE_CONTACT_NAMES:
                hits = [
                    n for n in device.nodes(f"~{name}", scope="all")
                    if n.get("enabled", True) and (n.get("bounds") or {}).get("width", 0) > 0
                ]
                if hits:
                    chosen = name
                    chosen_node = hits[0]
                    break
            if chosen:
                break
            time.sleep(0.25)
        require(
            chosen is not None,
            f"No synthetic SampleContent contact appeared in CNContactPicker ({_scope_all_diag(device)})",
        )
        capture("picker")
        try:
            device.click(f"~{chosen}", scope="all")
        except Exception:
            _tap_box(device, chosen_node["bounds"])
        try:
            device.wait("~Contact result: Success", seconds=15)
            picked = True
            break
        except RuntimeError as exc:
            if attempt == 0 and device.nodes("~Contact result: Error"):
                continue
            raise AssertionError(f"{exc} [{_picker_diag(device, bounds=chosen_node.get('bounds'), kind='contact')}]") from None
    require(picked, "Contact selection did not return Success")
    # Also exercise picker cancel path cleanly after selection.
    device.tap("Pick one contact")
    device.wait("Cancel", seconds=18, scope="all")
    device.click("Cancel", scope="all")
    device.wait("Cancel", absent=True, seconds=10, scope="all")
    device.wait("Contact result: Cancelled", seconds=15)
    capture("after")


def phone_contacts_picker_cancel(device, _view, capture):
    device.scroll("Pick one contact")
    device.wait("Contact result: No result yet")
    capture("before")
    for attempt in range(2):
        device.tap("Pick one contact")
        device.wait("Cancel", seconds=18, scope="all")
        if attempt == 0:
            capture("picker")
        clicked = _click_first_scope_button(device, ("Cancel",), seconds=10.0)
        require(clicked is not None, f"Could not tap Cancel in CNContactPicker ({_picker_diag(device, kind='contact')})")
        device.wait("Cancel", absent=True, seconds=10, scope="all")
        try:
            device.wait("Contact result: Cancelled", seconds=12)
            capture("after")
            return
        except RuntimeError as exc:
            if attempt == 0 and device.nodes("~Contact result: Error"):
                continue
            raise AssertionError(f"{exc} [{_picker_diag(device, kind='contact')}]") from None


def _cover_rows(row):
    return list(row) if isinstance(row, (list, tuple)) else [row]


TABLET_CASES = {
    "tablet-action-sheet": ("Adaptive Alert Dialog", "UI-ALERT-006", tablet_popover),
    "tablet-home-index": (None, "NAV-004", tablet_home),
    "tablet-scaffold-tabs": ("Adaptive Scaffold", "UI-BAR-008", tablet_scaffold),
    "tablet-sheet": ("Adaptive Bottom Sheet", "UI-SHEET-003", tablet_sheet),
}
PHONE_CASES = {
    "slider-variants": ("Adaptive Slider", "UI-SLIDER-001", phone_slider_variants),
    "slider-stepped-values": ("Adaptive Slider", "UI-SLIDER-002", stepped_slider),
    "slider-range-and-disabled": ("Adaptive Slider", "UI-SLIDER-003", custom_and_disabled_slider),
    "glass-native-fallback": ("Liquid Glass", ("UI-LIQUID-001", "UI-LIQUID-002", "UI-LIQUID-003"),
                              phone_glass_native_fallback),
    "webview-history": ("Web View", "WEB-002", web_history),
    "photos-single-fixture": ("Image Picker", "IO-COIL-001", photos_selection),
    "photos-picker": ("Image Picker", (), phone_photos_multi),
    "camera": ("Camera Picker", "IO-CAMERA-001", phone_camera_fallback),
    "files-save": ("File Saver", ("IO-SAVE-001", "IO-SAVE-002"), phone_files_save),
    "files-picker-and-directory": (
        "File Picker",
        ("IO-CTX-001", "IO-FILE-001", "IO-PICK-001", "IO-PICK-002", "IO-PICK-003", "IO-PICK-004"),
        phone_files_picker_and_directory,
    ),
    "files-preview": ("Native File Preview", "SHARE-PREVIEW-001", phone_files_preview),
    "navigation-scaffold": ("Adaptive Scaffold", "UI-BAR-001", tablet_scaffold),
    "navigation-tabs-badges": ("Adaptive Navigation Bar", ("UI-BAR-003", "UI-BAR-006"), phone_navigation_tabs),
    "progress-sizes-cupertino": ("Adaptive Progress Bar", ("UI-PROGRESS-001", "UI-PROGRESS-002"), phone_progress),
    "switch-variants": ("Adaptive Switch", ("UI-SWITCH-001", "UI-SWITCH-002"), phone_switches),
    "showcase-progress": ("Showcase", (), phone_showcase_progress),
    "showcase-dropdown": ("Showcase", (), phone_showcase_dropdown),
    "showcase-date-time": ("Showcase", (), phone_showcase_date_time),
    "showcase-switches-sliders": ("Showcase", (), phone_showcase_switches_sliders),
    "geo-math-verified": ("Geo Maths", ("GEO-001", "GEO-003"), phone_geo_math),
    "date-picker-bounds": ("Adaptive Date Picker", "UI-DATE-004", phone_date_picker_bounds),
    "date-inline": ("Adaptive Date Picker", "UI-DATE-001", phone_date_inline),
    "date-compact": ("Adaptive Date Picker", "UI-DATE-002", phone_date_compact),
    "date-range": ("Adaptive Date Picker", "UI-DATE-003", phone_date_range),
    "date-wheels": ("Adaptive Date Picker", "UI-DATE-005", phone_date_wheels),
    "time-local-24h": ("Adaptive Time Picker", ("UI-TIME-001", "UI-TIME-002"), phone_time_local_24h),
    "share-text": ("Content Sharing", "SHARE-001", phone_share_text),
    "share-url": ("Content Sharing", "SHARE-002", phone_share_url),
    "share-file": ("Content Sharing", "SHARE-003", phone_share_file),
    "share-multiple-files": ("Content Sharing", (), phone_share_multiple_files),
    "permission-ReadStorage": ("Permissions", "PERM-CORE-001", _make_storage_permission_journey("ReadStorage")),
    "permission-WriteStorage": ("Permissions", (), _make_storage_permission_journey("WriteStorage")),
    "permission-ReadAudio": ("Permissions", (), _make_storage_permission_journey("ReadAudio")),
    "permission-Notification": ("Permissions", "PERM-NOTIF-001", phone_permission_notification),
    "permission-Camera": ("Permissions", ("PERM-SINGLE-001", "PERM-STATE-001"),
                          _make_tcc_permission_journey("Camera", ("Allow", "OK"))),
    "permission-multiple": ("Permissions", "PERM-BULK-001", phone_permission_multiple),
    "permission-RecordAudio": ("Permissions", (), _make_tcc_permission_journey("RecordAudio", ("Allow", "OK"))),
    "permission-Gallery": ("Permissions", (), _make_tcc_permission_journey(
        "Gallery", ("Allow Full Access", "Allow Access to All Photos", "Allow"))),
    "permission-ReadImage": ("Permissions", (), _make_tcc_permission_journey(
        "ReadImage", ("Allow Full Access", "Allow Access to All Photos", "Allow"))),
    "permission-ReadVideo": ("Permissions", (), _make_tcc_permission_journey(
        "ReadVideo", ("Allow Full Access", "Allow Access to All Photos", "Allow"))),
    "permission-FineLocation": ("Permissions", "PERM-LOC-001", _make_tcc_permission_journey(
        "FineLocation", ("Allow While Using App", "Allow"))),
    "permission-CoarseLocation": ("Permissions", (), _make_tcc_permission_journey(
        "CoarseLocation", ("Allow While Using App", "Allow"))),
    # iOS 13-27 defers the "Change to Always Allow" prompt after WhenInUse is already granted
    # (provisional-always), leaving CLLocationManager at WhenInUse on demand in the simulator.
    "permission-BackgroundLocation": ("Permissions", (), _make_simulator_permission_journey(
        "BackgroundLocation", alert_buttons=("Change to Always Allow", "Always Allow", "Allow While Using App"))),
    "permission-WriteCalendar": ("Permissions", (), _make_tcc_permission_journey(
        "WriteCalendar", ("Add Events Only", "Allow", "OK", "Allow Full Access"))),
    "permission-ReadCalendar": ("Permissions", "PERM-PIM-001", _make_tcc_permission_journey(
        "ReadCalendar", ("Allow Full Access", "Full Access", "Allow", "OK"))),
    "permission-ReadContacts": ("Permissions", (), _make_tcc_permission_journey(
        "ReadContacts", ("~Share All", "~Allow Full Access", "Allow Full Access", "Full Access", "Allow", "OK", "Continue"), max_prompts=3)),
    "permission-WriteContacts": ("Permissions", (), _make_tcc_permission_journey(
        "WriteContacts", ("~Share All", "~Allow Full Access", "Allow Full Access", "Full Access", "Allow", "OK", "Continue"), max_prompts=3)),
    "permission-RemoteNotification": ("Permissions", (), _make_simulator_permission_journey("RemoteNotification")),
    "permission-BluetoothLe": ("Permissions", "PERM-BT-001", _make_simulator_permission_journey("BluetoothLe")),
    "permission-BluetoothScan": ("Permissions", (), _make_simulator_permission_journey("BluetoothScan")),
    "permission-BluetoothConnect": ("Permissions", (), _make_simulator_permission_journey("BluetoothConnect")),
    "permission-BluetoothAdvertise": ("Permissions", (), _make_simulator_permission_journey("BluetoothAdvertise")),
    "permission-WifiAccessState": ("Permissions", (), _make_simulator_permission_journey("WifiAccessState")),
    "permission-WifiChangeState": ("Permissions", (), _make_simulator_permission_journey("WifiChangeState")),
    "permission-WifiNearbyDevices": ("Permissions", (), _make_simulator_permission_journey("WifiNearbyDevices")),
    "contacts-picker-cancel": ("Contacts Picker & OTP", (), phone_contacts_picker_cancel),
    "contacts-otp": ("Contacts Picker & OTP", "PERM-CONTACT-PICKER-001", phone_contacts_otp),
}
for name, (route, _, _) in (TABLET_CASES | PHONE_CASES).items():
    case(name, route, [])

PHONE_RECORDINGS = {
    "button-counter": ["UI-BUTTON-001"],
    "button-variants": ["UI-BUTTON-002", "UI-BUTTON-003", "UI-BUTTON-004"],
    "click-single-double-hold": ["UI-CLICK-001"],
    "dialog-standard-cancel": ["UI-ALERT-001"],
    "dialog-single": ["UI-ALERT-002"],
    "dialog-complex-progress-actionsheet": ["UI-ALERT-003", "UI-ALERT-004", "UI-ALERT-005", "UI-ALERT-PROGRESS"],
    "sheet-close-callback": ["UI-SHEET-001"],
    "sheet-detents-nested-alert-gesture": ["UI-SHEET-002"],
    "dropdown-variants": ["UI-MENU-001"],
    "dropdown-section-actions": ["UI-MENU-002"],
    "navigation-topbar": ["UI-BAR-002", "UI-ICON-002", "UI-BAR-005"],
    "navigation-toolbar": ["UI-BAR-004", "UI-BAR-007"],
    "icons-search": ["UI-ICON-001", "UI-ICON-003", "UI-ICON-004"],
    "webview-load-html": ["WEB-001"],
    "webview-invalid-recovery": ["WEB-003"],
    "webview-navigation-js": ["WEB-004"],
    "webview-cookies": ["WEB-005"],
    "webview-javascript-toggle": ["WEB-006"],
}
NATIVE_PHONE_CASES = PHONE_CASES.keys() | PHONE_RECORDINGS.keys() | {
    "files-picker-cancel", "contacts-picker-cancel", "contacts-otp-ios-unsupported", "webview-reload",
}


def revision(path):
    return subprocess.check_output(["git", "-C", str(path), "rev-parse", "HEAD"], text=True).strip()


def source_profile(source, platform):
    rows = json.loads((source / "showcase/coverage.json").read_text())["rows"]
    screen_file, = (source / "sample/common/src/commonMain/kotlin").glob("*/navigation/Screen.kt")
    titles = dict(re.findall(r'^    (\w+)\(\s*title = "([^"]+)"', screen_file.read_text(), re.M))
    inventory = {}
    routes = {}
    for row in rows:
        key = row["id"]
        support = row["support"][platform]
        inventory[key] = {"support": support, "route": row["route"], "windowClass": row["windowClass"],
                          "setup": row["setup"],
                          "steps": row["steps"], "expected": row["expected"]}
        if support != "unsupported":
            title = titles[row["route"]]
            routes.setdefault(title, []).append(key)
    # Each limit title and explanation is shipped as a pair of source literals.
    limits = screen_file.parents[1] / "screens/LimitationsScreen.kt"
    disclosures = re.findall(r'    Limit\(\s*"([^"]+)",\s*"([^"]+)",', limits.read_text())
    if not disclosures:
        raise ValueError("Pinned limitations list is empty")
    steps = [["scroll", label] for pair in disclosures for label in pair]
    steps.append(["visible", disclosures[-1][1]])
    cases = {"limitations": {"steps": steps},
             "navigation-pop-resets-button": {"steps": CASES["navigation-pop-resets-button"][1],
                                              "covers": ["NAV-001"]},
             "sample-sms-parser": {"steps": CASES["sample-sms-parser"][1],
                                   "covers": ["PERM-OTP-PARSE-001"]}}
    cases.update({name: {"steps": CASES[name][1], "covers": covers}
                  for name, covers in PHONE_RECORDINGS.items()})
    cases.update({name: {"covers": _cover_rows(row)} for name, (_, row, _) in
                  (PHONE_CASES | TABLET_CASES).items()})
    return {"source": SOURCE, "inventory": inventory, "routes": routes, "cases": cases}


def file_hash(path):
    return sha256(path.read_bytes()).hexdigest()


def inventory_rows(source, platform, window_class):
    inventory = {}
    owned_rows = {item for _, row, _ in (TABLET_CASES | PHONE_CASES).values() for item in _cover_rows(row)}
    owned_rows.update(row for rows in PHONE_RECORDINGS.values() for row in rows)
    for row in json.loads((source / "showcase/coverage.json").read_text())["rows"]:
        key = row["id"]
        if key in inventory:
            raise ValueError("Duplicate Showcase inventory row")
        support = row["support"][platform]
        applies = row["windowClass"] == window_class
        inventory[key] = {
            "component": row["component"], "variant": row["variant"], "support": support,
            "windowClass": row["windowClass"], "flows": [],
            "status": ("unsupported" if support == "unsupported" else
                       "requires-other-window-class" if not applies else "unrun"),
        }
        if platform == "ios" and key in owned_rows:
            inventory[key]["requires_qualification_journey"] = True
    return inventory


def functional(args, report):
    source = args.source.resolve()
    if revision(source) != SOURCE or revision(args.client_dir) != UITA_PIN:
        raise Blocked("Source-pinned NativeCmpKit and the x86Sim-compatible controller revision are required")
    automation = source / "showcase" / "automation"
    device = args.device
    output = args.output.resolve() / "upstream-showcase"
    bridge = Path(__file__).with_name("qualification_uita.py").resolve()
    command = [sys.executable, "-B", str(bridge), str(automation),
               "--client-dir", str(args.client_dir.resolve()),
               "--connection", str(Path(args.connection).resolve()),
               "--token-file", str(Path(args.token_file).resolve()),
               "--platform", args.platform, "--device", device, "--output-root", str(output)]
    if args.access_file:
        command += ["--access-file", str(Path(args.access_file).resolve())]
    if args.flows:
        command += ["--flows", args.flows]
    launch = subprocess.run(command, cwd=source, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                            env={**os.environ, "PYTHONPATH": str(args.client_dir.resolve())}, timeout=3600)
    result_path = output / args.platform / f"functional-{device}.json"
    result = json.loads(result_path.read_text()) if result_path.is_file() else {}
    if result and (result["device"] != device or result["platform"] != args.platform):
        raise ValueError("Upstream receipt belongs to a different simulator lane")
    outcomes = result.get("flows", [])
    report["functional"] = {"exit_code": launch.returncode, "flow_count": len(outcomes),
                             "report": str(result_path.relative_to(args.output.resolve()))}
    # Read the project's published attribution mapping without mutating the clone.
    recorder = ast.parse((automation / "record_functional.py").read_text())
    mapping = next(ast.literal_eval(node.value) for node in recorder.body
                   if isinstance(node, ast.Assign)
                   and any(isinstance(target, ast.Name) and target.id == "FLOW_ROWS"
                           for target in node.targets))

    def evidence_hash(value):
        if not value:
            return None
        path = Path(value).resolve()
        if not path.is_relative_to(output) or not path.is_file() or not path.stat().st_size:
            return None
        return file_hash(path)

    for key, row in report["inventory"].items():
        evidence = [{"id": flow["id"], "status": flow["status"],
                     "before_sha256": evidence_hash(flow.get("before")),
                     "after_sha256": evidence_hash(flow.get("after"))}
                    for flow in outcomes if key in mapping.get(flow["id"], [])]
        row["flows"] = evidence
        if row["status"] != "unrun" or row.get("requires_qualification_journey"):
            continue
        passed = any(flow["status"] == "passed" and flow["before_sha256"] and flow["after_sha256"]
                     and flow["before_sha256"] != flow["after_sha256"] for flow in evidence)
        if evidence:
            row["status"] = "passed" if passed else "unverified"
    # The upstream recorder can exit successfully when a selected flow is
    # blocked. Preserve selection mode but surface attempted blocked flows.
    return launch.returncode or int(not outcomes or any(
        flow["status"] not in {"passed", "not-applicable"} for flow in outcomes
    ))


def check_inventory(report):
    inventory = report.get("inventory", {})
    outstanding = sorted(key for key, row in inventory.items()
                         if row["status"] not in {"passed", "unsupported", "requires-other-window-class"})
    deferred = sorted(key for key, row in inventory.items() if row["status"] == "requires-other-window-class")
    required = sum(row["status"] not in {"unsupported", "requires-other-window-class"}
                   for row in inventory.values())
    unsupported = sorted(key for key, row in inventory.items() if row["status"] == "unsupported")
    report["inventory_summary"] = {"required": required, "unsupported_rows": unsupported,
                                   "deferred_to_other_window_class": deferred,
                                   "unverified_rows": outstanding,
                                   "complete": bool(required) and not outstanding}
    return report["inventory_summary"]["complete"]


def behavioral_recording(steps):
    actions = {"tap", "scope-tap", "text"}
    commands = {"element.click", "pointer.click", "pointer.swipe", "text.replace"}
    lifecycle = {"app.background", "app.foreground", "app.launch", "app.terminate"}
    if any(step[0] == "evidence" and step[1] in {"before", "after"} for step in steps):
        raise ValueError("Recording uses a reserved coverage evidence name")
    for index, step in enumerate(steps):
        action = (step[0] in actions or (step[0] == "command" and step[1] in commands)
                  or (step[0] == "lifecycle" and step[1] in lifecycle))
        if action and any(check[0] in {"visible", "gone"} for check in steps[index + 1:]):
            return True
    return False


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=["functional", "supplemental", "all"], default="functional")
    parser.add_argument("--source", type=Path, default=Path(__file__).with_name("nativecmpkit"))
    parser.add_argument("--client-dir", type=Path, default=Path(os.environ.get(
        "UITA_ROOT", Path(__file__).with_name("ui-test-actions-nativecmpkit"))))
    parser.add_argument("--platform", choices=["ios", "android"], default="ios")
    parser.add_argument("--device", choices=["iphone-simulator", "ipad-simulator",
                                             "api35-phone", "api35-tablet"])
    parser.add_argument("--flows", help="Optional upstream comma-separated flow selection")
    parser.add_argument("--connection", required=True)
    parser.add_argument("--token-file", required=True)
    parser.add_argument("--access-file")
    parser.add_argument("--bundle-id", default=APP)
    parser.add_argument("--profile", type=Path, help="Source-pinned UI fixture/selector recordings")
    parser.add_argument("--case", action="append", choices=CASES)
    parser.add_argument("--strict-all-gates", action="store_true")
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--photo-fixture-sha256", help="Digest of one image imported into a fresh guest")
    parser.add_argument("--photo-fixture-2-sha256", help="Digest of a second image imported for multi-select")
    args = parser.parse_args()
    ci_only()
    ios = args.platform == "ios"
    args.device = args.device or ("iphone-simulator" if ios else "api35-phone")
    if ios != args.device.endswith("-simulator"):
        parser.error("The platform and simulator selector must match")
    window_class = "tablet" if args.device in ("ipad-simulator", "api35-tablet") else "phone"
    ios_tablet = ios and window_class == "tablet"
    for digest in (args.photo_fixture_sha256, args.photo_fixture_2_sha256):
        if digest and (args.device != "iphone-simulator" or not re.fullmatch(r"[0-9a-f]{64}", digest)):
            parser.error("Photo fixture digest requires the phone lane and a SHA-256")
    if ios_tablet:
        selected_cases = list(TABLET_CASES)
    else:
        selected_cases = [name for name in CASES
                          if name not in TABLET_CASES and (ios or name not in NATIVE_PHONE_CASES)]
    if args.case and set(args.case) - set(selected_cases):
        parser.error("Supplemental case does not apply to this simulator lane")
    if args.strict_all_gates and (args.mode != "all" or args.flows or args.case):
        parser.error("Strict simulator acceptance requires the unfiltered suite")
    if revision(args.source) != SOURCE or revision(args.client_dir) != UITA_PIN:
        parser.error("NativeCmpKit source and x86Sim session client must match their pinned revisions")
    profile = json.loads(args.profile.read_text()) if args.profile else {}
    overrides = profile.get("cases", {})
    reserved = NATIVE_PHONE_CASES | TABLET_CASES.keys() | SOURCE_EXCLUSIONS.keys()
    if ios:
        reserved |= PHYSICAL_CASES.keys()
    if args.profile and (profile.get("source") != SOURCE or not overrides
                         or set(overrides) & reserved or set(overrides) - CASES.keys()):
        parser.error("Profile must match the source revision and name applicable supplemental cases")
    args.output.mkdir(parents=True, exist_ok=False)
    report = {"source": SOURCE, "uita": UITA_PIN, "bundle": args.bundle_id,
              "device": args.device, "window_class": window_class, "cases": {}}
    if args.photo_fixture_sha256:
        report["photo_fixture_sha256"] = args.photo_fixture_sha256
    if args.mode != "supplemental":
        report["inventory"] = inventory_rows(args.source, args.platform, window_class)
    defaults = {}
    home_entries = {}
    if ios and args.mode != "functional":
        plan = source_profile(args.source, args.platform)
        home_entries = home_entry_selectors(args.source)
        for title, keys in plan["routes"].items():
            home_entries.setdefault(title, "#home.entry." + plan["inventory"][keys[0]]["route"])
        defaults = plan["cases"]
        if args.mode == "all":
            dump(args.output / "showcase-profile.json", plan)
    status = 0
    # Tablet rows have explicit tablet journeys. The remaining pinned upstream
    # flows target phone behavior and run unfiltered in the phone lane.
    run_upstream = args.mode == "functional" or (args.mode == "all" and not ios_tablet)
    if args.mode == "functional":
        try:
            status = functional(args, report)
        except Blocked as error:
            report["functional"] = {"status": "blocked", "reason": str(error)}
            status = 1
        except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
            report["functional"] = {"status": "failed", "error_type": type(error).__name__}
            status = 1
        dump(args.output / "report.json", report)
        return status
    sys.path.insert(0, str(args.client_dir.resolve()))
    from ui_sdk import LiveUI

    with LiveUI.open(args.connection, args.token_file, args.access_file, timeout=80) as ui:
        device = Device(ui)
        view = None
        if ios:
            try:
                restart_app(ui, args.bundle_id)
                view = verify_viewport(device, window_class)
                report["viewport"] = view
            except Exception as error:
                entry = {"status": "failed", "error_type": type(error).__name__}
                if getattr(error, "status", None) is not None:
                    entry["http_status"] = error.status
                if getattr(error, "code", None):
                    entry["error_code"] = str(error.code)[:64]
                payload = getattr(error, "payload", None)
                if isinstance(payload, dict):
                    err_obj = payload.get("error") if isinstance(payload.get("error"), dict) else {}
                    details = err_obj.get("details") if isinstance(err_obj.get("details"), dict) else {}
                    for k, dst in (("operation", "backend_operation"), ("stage", "backend_stage"), ("backend_reason", "backend_reason")):
                        if details.get(k):
                            entry[dst] = str(details[k])[:64]
                report["cases"]["simulator-window-class"] = entry
                dump(args.output / "report.json", report)
        # Observe every supported route once. A route visit earns no functional row credit.
        if args.mode == "all" and ios and not ios_tablet and view and not args.case and not args.flows:
            report["routes"] = {}
            for title, keys in plan["routes"].items():
                result = {"rows": keys}
                report["routes"][title] = result
                try:
                    route_id = plan["inventory"][keys[0]]["route"]
                    restart_app(ui, args.bundle_id)
                    device.wait("#home.search")
                    if title != "Home":
                        enter_home_search(device, title)
                        open_home_entry(device, "#home.entry." + route_id, view, search_active=True)
                        marker = {"ScaffoldDemo": "Favorites", "NavigationBar": "Profile",
                                  "WebView": WEB_INITIAL}.get(route_id, title)
                        device.wait(marker)
                    errors = device.capture(args.output / ("route-" + route_id))
                    if errors:
                        raise RuntimeError("Missing route capture")
                    result["status"] = "observed"
                except Exception as error:
                    result.update(status="failed", error_type=type(error).__name__)
                dump(args.output / "report.json", report)
        active_cases = (args.case or selected_cases) if not ios or view else []
        for name in active_cases:
            route, steps, fixture = CASES[name]
            recording = overrides.get(name, defaults.get(name, {}))
            journey_spec = (TABLET_CASES | PHONE_CASES).get(name)
            covers = recording.get("covers", [])
            row = {"status": "running", "route": route}
            report["cases"][name] = row
            if fixture == "out-of-scope":
                row["status"] = "not-shipped-at-pinned-commit"
                continue
            if name in PHYSICAL_CASES and args.platform == "ios":
                row.update(status="physical-device-external", reason=PHYSICAL_CASES[name])
                continue
            directory = args.output / name
            directory.mkdir()
            def checkpoint(label):
                folder = directory / label
                errors = device.capture(folder)
                if errors:
                    row.setdefault("checkpoint_errors", {})[label] = errors
                else:
                    row.setdefault("captures", {})[label] = {
                        filename: file_hash(folder / filename) for filename in ("screen.png", "tree.json")
                    }
                    return row["captures"][label]["screen.png"]

            try:
                device.last_step_index = None
                device.last_step_action = None
                if name in {"photos-single-fixture", "camera", "files-save"} and not args.photo_fixture_sha256:
                    raise Blocked("Fresh guest Photos fixture import was not verified")
                if name == "photos-picker" and not (args.photo_fixture_sha256 and args.photo_fixture_2_sha256):
                    raise Blocked("Fresh guest two-photo fixture import was not verified")
                ui.heartbeat()
                restart_app(ui, args.bundle_id)
                if route:
                    entry = recording.get("entry")
                    if entry is None:
                        entry = home_entries.get(route, "#home.banner.showcase" if route == "Showcase" else route)
                    open_home_entry(device, entry, view)
                if covers and args.mode == "all":
                    inventory = report["inventory"]
                    if not isinstance(covers, list) or any(
                        not isinstance(key, str) or key not in inventory
                        or inventory[key]["status"] in {"unsupported", "requires-other-window-class"}
                        or (name in overrides and inventory[key].get("requires_qualification_journey"))
                        for key in covers
                    ):
                        raise ValueError("Coverage attribution must reference applicable pinned inventory rows")
                    row["covers"] = covers
                if journey_spec:
                    journey_spec[2](device, view, checkpoint)
                else:
                    active_steps = recording.get("steps", steps)
                    if (name in overrides or covers) and not behavioral_recording(active_steps):
                        raise ValueError("Recorded behavior needs an action followed by an assertion")
                    if covers or name in NATIVE_PHONE_CASES:
                        checkpoint("before")
                    device.steps(active_steps, app=args.bundle_id, checkpoint=checkpoint)
                    if fixture and not recording.get("steps"):
                        raise Blocked(fixture)
                    if covers or name in NATIVE_PHONE_CASES:
                        checkpoint("after")
                if journey_spec or covers or name in NATIVE_PHONE_CASES:
                    required = {"before", "after"}
                    if not required <= row.get("captures", {}).keys():
                        raise RuntimeError("Missing before/after captures")
                    if len({capture["screen.png"] for capture in row["captures"].values()}) < 2:
                        raise RuntimeError("No visual transition in captures")
                row["status"] = "passed"
            except Blocked as error:
                row.update(status="blocked", reason=str(error))
            except AssertionError as error:
                row.update(status="failed", reason=str(error))
            except Exception as error:
                row.update(status="failed", error_type=type(error).__name__)
                # Keep local call sites, excluding exception text and request data.
                row["suite_lines"] = [frame.lineno for frame in traceback.extract_tb(error.__traceback__)
                                      if frame.filename == __file__]
                if getattr(device, "last_step_index", None) is not None:
                    row["failed_step_index"] = device.last_step_index
                if getattr(device, "last_step_action", None):
                    row["failed_step_action"] = device.last_step_action
                if type(getattr(error, "status", None)) is int:
                    row["http_status"] = error.status
                if getattr(error, "code", None):
                    row["error_code"] = str(error.code)[:64]
                payload = getattr(error, "payload", None)
                if isinstance(payload, dict):
                    err_obj = payload.get("error") if isinstance(payload.get("error"), dict) else {}
                    details = err_obj.get("details") if isinstance(err_obj.get("details"), dict) else {}
                    for k in ("operation", "stage", "backend_reason"):
                        if details.get(k):
                            row[f"backend_{k}"] = str(details[k])[:64]
            finally:
                row["evidence_errors"] = (
                    [] if row["status"] == "passed" and "after" in row.get("captures", {})
                    else device.capture(directory)
                )
                if row["status"] == "passed" and (row["evidence_errors"] or row.get("checkpoint_errors")):
                    row["status"] = "failed"
                if row["status"] == "passed" and args.mode == "all":
                    for key in covers:
                        covered = report["inventory"][key]
                        covered["status"] = "passed"
                        covered.setdefault("supplemental_cases", []).append(name)
                dump(args.output / "report.json", report)
    # Run upstream-functional AFTER supplemental journeys so its permissions-bulk-deny flow
    # cannot poison tccd for permission-Camera, permission-RecordAudio, permission-multiple, and camera.
    if run_upstream and args.mode != "functional":
        try:
            status = functional(args, report) or status
        except Blocked as error:
            report["functional"] = {"status": "blocked", "reason": str(error)}
            status = 1
        except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
            report["functional"] = {"status": "failed", "error_type": type(error).__name__}
            status = 1
        dump(args.output / "report.json", report)
    full = args.mode == "all" and not args.flows and not args.case
    cases = dict(report["cases"])
    source_exclusions = list(SOURCE_EXCLUSIONS)
    if full:
        check_inventory(report)
        if not report["inventory_summary"]["required"]:
            cases["showcase-inventory"] = {"status": "blocked"}
        for key, row in report.get("inventory", {}).items():
            name = "inventory:" + key
            if row["status"] == "unsupported":
                source_exclusions.append(name)
                cases[name] = {"status": "not-shipped-at-pinned-commit"}
            elif row["status"] != "requires-other-window-class":
                cases[name] = row
    if args.mode == "all":
        if run_upstream:
            cases["upstream-functional"] = {"status": "failed" if status else "passed"}
        cases.update({f"route:{key}": row for key, row in report.get("routes", {}).items()
                      if row["status"] != "observed"})
    report["summary"] = gate_summary(cases, strict_all_gates=args.strict_all_gates,
                                     physical_device=PHYSICAL_CASES, source_exclusions=source_exclusions)
    report["status"] = report["summary"]["status"]
    dump(args.output / "report.json", report)
    return int(report["status"] == "failed")


if __name__ == "__main__":
    raise SystemExit(main())
