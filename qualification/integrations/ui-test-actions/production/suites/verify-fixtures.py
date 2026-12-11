"""Verify optional UITA fixtures before the runner opens any simulator session."""
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import sys

from qualification_uita import dump

FIXTURES = {
    "passvault": "picker.json",
    "nativecmpkit": "showcase-profile.json",
    "veyra": "media-recipe.json",
}
PINS = "fixture-sha256.json"
STEPS = {
    "tap": 2, "scope-tap": 2, "visible": 2, "gone": 2, "scroll": 2,
    "evidence": 2, "lifecycle": 2, "text": 3, "command": 3,
}
MEDIA_FIELDS = {
    "private_feed_rejection": "open url_field",
    "audio": "title open visible pause seek seek_ms resume",
    "video": "title open visible frame_region",
    "background": "title open visible",
    "now_playing": "title open visible open_os_surface os_title os_pause os_play close_os_surface",
    "interruption": "title open visible begin_os_interruption end_os_interruption_resume end_os_interruption_hold",
    "network": "title open visible fixture seek_unbuffered retry expected_resume_ms",
    "download": "title open save downloaded open_saved play_saved",
}


def unique_object(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("Duplicate JSON key")
    return result


def decode(data):
    value = json.loads(data, object_pairs_hook=unique_object)
    if not isinstance(value, dict):
        raise ValueError("Expected a JSON object")
    return value


def valid_sha(value):
    return isinstance(value, str) and re.fullmatch(r"[0-9a-f]{64}", value)


def nonempty_text(value):
    return isinstance(value, str) and bool(value.strip())


def nonempty_list(value, valid):
    return isinstance(value, list) and bool(value) and all(valid(item) for item in value)


def selector(value):
    return (isinstance(value, dict) and bool(value.keys() & {"identifier", "label", "prefix"})
            and value.keys() <= {"owner", "identifier", "label", "role", "prefix"}
            and all(nonempty_text(item) for item in value.values()))


def showcase_step(step):
    if not isinstance(step, list) or not step or not isinstance(step[0], str):
        return False
    if len(step) != STEPS.get(step[0]):
        return False
    if step[0] == "command":
        return nonempty_text(step[1]) and isinstance(step[2], dict)
    if step[0] == "text":
        return (nonempty_text(step[1]) or isinstance(step[1], dict)) and nonempty_text(step[2])
    if step[0] in {"tap", "scope-tap", "visible", "gone", "scroll"}:
        return nonempty_text(step[1]) or (isinstance(step[1], dict) and bool(step[1]))
    return nonempty_text(step[1])


def media_step(step):
    return isinstance(step, dict) and (
        (step.keys() == {"tap"} and selector(step["tap"]))
        or ({"command"} <= step.keys() <= {"command", "params"}
            and nonempty_text(step["command"]) and isinstance(step.get("params", {}), dict))
    )


def media_field(key, value):
    if key in {"title", "fixture"}:
        return nonempty_text(value)
    if key in {"visible", "url_field", "os_title", "downloaded"}:
        return selector(value)
    if key in {"seek_ms", "expected_resume_ms"}:
        return type(value) is int and value >= 0
    if key == "frame_region":
        return (isinstance(value, list) and len(value) == 4
                and all(type(edge) is int and edge >= 0 for edge in value)
                and value[0] < value[2] and value[1] < value[3])
    return nonempty_list(value, media_step)


def validate_payload(name, payload, *, source_commit, source_baseline):
    def picker_step(step):
        return (isinstance(step, dict) and step.keys() <= {"owners", "label", "role"}
                and nonempty_list(step.get("owners"), nonempty_text)
                and nonempty_text(step.get("label"))
                and (step.get("role") is None or nonempty_text(step["role"])))

    if name == "picker.json":
        valid = payload.keys() == {"export", "import"} and all(
            nonempty_list(steps, picker_step) for steps in payload.values())
    elif name == "showcase-profile.json":
        cases = payload.get("cases")
        valid = (payload.keys() == {"source", "cases"} and payload["source"] == source_commit
                 and isinstance(cases, dict) and bool(cases) and all(
                     isinstance(case, dict) and case.keys() <= {"entry", "steps", "covers"}
                     and nonempty_list(case.get("steps"), showcase_step)
                     and nonempty_text(case.get("entry", "default"))
                     and isinstance(case.get("covers", []), list)
                     and all(nonempty_text(row) for row in case.get("covers", []))
                     for case in cases.values()))
    else:
        if source_baseline:
            template = payload.pop("_template", None)
            if not isinstance(template, dict) or template.get("active") is not False:
                raise ValueError("Checked-in baseline requires an inactive template")
        valid = bool(payload) and all(
            key in MEDIA_FIELDS and isinstance(case, dict)
            and set(MEDIA_FIELDS[key].split()) <= case.keys() <= set(MEDIA_FIELDS[key].split()) | {"fixture"}
            and all(media_field(field, value) for field, value in case.items())
            for key, case in payload.items()
        )
        if source_baseline:
            valid = valid and payload.keys() == {"private_feed_rejection"}
    if not valid:
        raise ValueError("Invalid fixture payload")


def verify(path, expected_sha, binding, *, checked_in):
    if path.is_symlink() or not path.is_file() or not valid_sha(expected_sha):
        raise ValueError("Missing file or independent SHA-256 pin")
    data = path.read_bytes()
    digest = sha256(data).hexdigest()
    if digest != expected_sha:
        raise ValueError("Fixture SHA-256 mismatch")
    payload = decode(data)
    declared = payload.pop("_uita", None)
    baseline_binding = {key: value for key, value in binding.items() if key != "app_archive_sha256"}
    baseline_binding["scope"] = "source-baseline"
    source_baseline = checked_in and path.name == "media-recipe.json" and declared == baseline_binding
    if declared != binding and not source_baseline:
        raise ValueError("Fixture app, source, platform, runtime, suite or schema binding mismatch")
    validate_payload(path.name, payload, source_commit=binding["source_commit"], source_baseline=source_baseline)
    return payload, {**binding, "sha256": digest,
                     "scope": "source-baseline" if source_baseline else "exact-app"}


def present(path):
    return path.exists() or path.is_symlink()


def main():
    handoff, stage, receipt_path = map(Path, sys.argv[1:])
    checked_in = Path(__file__).resolve().parents[1] / "fixtures"
    receipt = decode(receipt_path.read_bytes())
    suite = receipt["app"]
    binding = {"schema": "uita-fixture/v1", "suite": suite, "platform": "iOS Simulator",
               "runtime": os.environ["QUALIFICATION_IOS_BUILD"], "source_commit": receipt["source_commit"],
               "app_archive_sha256": receipt["simulator_app_sha256"]}
    receipt["fixture_verification"] = {"status": "failed"}
    provenance = receipt["fixtures"] = {"checked_in": {}, "handoff": {}}
    filename = None
    try:
        supplied = decode(os.environ.get("UITA_FIXTURE_SHA256S", "") or "{}")
        pins = decode((checked_in / PINS).read_bytes())
        if any(app not in FIXTURES or not valid_sha(digest) for app, digest in supplied.items()):
            raise ValueError("Invalid dispatch fixture pins")
        if any(name not in FIXTURES.values() or not valid_sha(digest) for name, digest in pins.items()):
            raise ValueError("Invalid checked-in fixture pins")
        inputs = handoff / "fixtures"
        if inputs.is_symlink() or (present(inputs) and not inputs.is_dir()):
            raise ValueError("Invalid handoff fixture directory")
        filename = FIXTURES.get(suite)
        if any(name != filename and present(inputs / name) for name in FIXTURES.values()):
            raise ValueError("Handoff contains a fixture for a different suite")
        if filename:
            base, override = checked_in / filename, inputs / filename
            payload = {}
            if present(base) or filename in pins:
                payload, provenance["checked_in"][filename] = verify(
                    base, pins.get(filename), binding, checked_in=True)
            if present(override) or suite in supplied:
                selected, provenance["handoff"][filename] = verify(
                    override, supplied.get(suite), binding, checked_in=False)
                payload.update(selected)
            if payload:
                stage.mkdir()
                dump(stage / filename, payload)
        receipt["fixture_verification"] = {"status": "passed"}
    except (OSError, ValueError) as error:
        # JSON decoder errors and paths can include untrusted fixture content.
        reason = str(error) if type(error) is ValueError else type(error).__name__
        receipt["fixture_verification"].update(fixture=filename, reason=reason)
        raise SystemExit(f"UITA fixture verification failed: {reason}") from None
    finally:
        dump(receipt_path, receipt)


if __name__ == "__main__":
    main()
