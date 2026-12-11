"""Merge phone and tablet NativeCmpKit row evidence from one hosted dispatch."""
import argparse
import json
import re
from pathlib import Path

from qualification_uita import ci_only, dump, gate_summary

DEVICES = {"phone": "iphone-simulator", "tablet": "ipad-simulator"}
TABLET_ROWS = {"UI-ALERT-006", "NAV-004", "UI-BAR-008", "UI-SHEET-003"}
DISPOSITIONS = {
    "passed_required_sim": "passed",
    "failed_required_sim": "failed",
    "physical_device_external": "physical-device-external",
    "source_inapplicable": "not-shipped-at-pinned-commit",
}


def digest(value):
    return isinstance(value, str) and re.fullmatch(r"[a-f0-9]{64}", value) is not None


def read_lane(path, window):
    report = json.loads((path / "nativecmpkit.json").read_text())
    provenance = json.loads((path / "provenance.json").read_text())
    image = (path / "x86sim-digest.txt").read_text().strip()
    width, height = (report["viewport"][axis] for axis in ("width", "height"))
    correct_width = width <= 500 if window == "phone" else width >= 700
    if (report["window_class"] != window or report["device"] != DEVICES[window]
            or not (0 < width < height and correct_width)
            or provenance["app"] != "nativecmpkit" or report["source"] != provenance["source_commit"]
            or provenance["fixture_verification"]["status"] != "passed"
            or not digest(provenance["simulator_app_sha256"])
            or not image.startswith("sha256:") or not digest(image.removeprefix("sha256:"))):
        raise ValueError("Invalid simulator lane identity or provenance")
    return report, provenance, image


def evidenced(key, row, report):
    for name in row.get("supplemental_cases", []):
        case = report["cases"][name]
        captures = case["captures"]
        if (case["status"] == "passed" and key in case["covers"]
                and {"before", "after"} <= captures.keys()
                and all(digest(sample["screen.png"]) and digest(sample["tree.json"])
                        for sample in captures.values())
                and len({sample["screen.png"] for sample in captures.values()}) >= 2):
            return True
    return not row.get("requires_qualification_journey") and any(
        flow["status"] == "passed" and digest(flow["before_sha256"]) and digest(flow["after_sha256"])
        and flow["before_sha256"] != flow["after_sha256"] for flow in row["flows"]
    )


def merge(paths, strict):
    lanes = {window: read_lane(paths / window, window) for window in DEVICES}
    phone, provenance, image = lanes["phone"]
    tablet, tablet_provenance, tablet_image = lanes["tablet"]
    if (provenance != tablet_provenance or image != tablet_image or phone["uita"] != tablet["uita"]
            or phone["bundle"] != tablet["bundle"]):
        raise ValueError("Phone and tablet receipts do not share the same verified inputs")
    inventories = {window: report["inventory"] for window, (report, _, _) in lanes.items()}
    if (len(inventories["phone"]) != 93 or inventories["phone"].keys() != inventories["tablet"].keys()
            or {key for key, row in inventories["tablet"].items() if row["windowClass"] == "tablet"}
            != TABLET_ROWS):
        raise ValueError("Missing or inconsistent pinned Showcase inventory")

    merged = {}
    for key, row in inventories["phone"].items():
        other = inventories["tablet"][key]
        fields = ("support", "windowClass", "component", "variant")
        if any(row[field] != other[field] for field in fields) or row["windowClass"] not in DEVICES:
            raise ValueError("Conflicting Showcase row definitions")
        window = row["windowClass"]
        report = lanes[window][0]
        applicable = inventories[window][key]
        deferred = other if window == "phone" else row
        name = "inventory:" + key
        if row["support"] == "unsupported":
            if any(item["status"] != "unsupported" for item in (row, other)):
                raise ValueError("Missing source-inapplicable disposition")
            status = "not-shipped-at-pinned-commit"
        elif deferred["status"] != "requires-other-window-class":
            raise ValueError("Coverage was recorded in a different window class")
        elif (applicable["status"] == "passed" and name in report["summary"]["passed_required_sim"]
              and evidenced(key, applicable, report)):
            status = "passed"
        else:
            status = "failed"
        merged[key] = {**applicable, "status": status, "device": DEVICES[window]}

    cases = {"inventory:" + key: row for key, row in merged.items()}
    physical, excluded = [], []
    for window, (report, _, _) in lanes.items():
        summary = report["summary"]
        if summary["strict_all_gates"] is not strict:
            raise ValueError("Lane strict-gate mode differs from the dispatch")
        for disposition, status in DISPOSITIONS.items():
            for key in summary[disposition]:
                if key.startswith("inventory:"):
                    continue
                name = f"{window}:{key}"
                cases[name] = {"status": status}
                if disposition == "physical_device_external":
                    physical.append(name)
                if disposition == "source_inapplicable":
                    excluded.append(name)
        if summary["status"] == "failed":
            cases[f"{window}:acceptance-lane"] = {"status": "failed"}
    excluded.extend("inventory:" + key for key, row in merged.items()
                    if row["status"] == "not-shipped-at-pinned-commit")
    summary = gate_summary(cases, strict_all_gates=strict,
                           physical_device=physical, source_exclusions=excluded)
    return {"provenance": provenance, "uita": phone["uita"], "x86sim_image_digest": image,
            "inventory": merged, "summary": summary, "status": summary["status"]}


def main():
    ci_only()
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("lanes", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--strict-all-gates", action="store_true")
    args = parser.parse_args()
    try:
        result = merge(args.lanes, args.strict_all_gates)
    except (OSError, ValueError, KeyError, TypeError) as error:
        result = {"status": "failed", "error_type": type(error).__name__, "summary": gate_summary(
            {"matrix-evidence": {"status": "failed"}}, strict_all_gates=args.strict_all_gates)}
        if type(error) is ValueError:
            result["reason"] = str(error)
    dump(args.output, result)
    return int(result["status"] == "failed")


if __name__ == "__main__":
    raise SystemExit(main())
