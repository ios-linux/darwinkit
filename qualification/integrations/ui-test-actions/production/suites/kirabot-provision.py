"""Install the verified KiraBot bundle through UITA and record provisioning outcomes."""

from pathlib import Path
import sys

from agent import ClientError
from qualification_uita import ci_only, dump
from ui_sdk import LiveUI

ERROR_CODES = {
    "action_outcome_unknown", "app_not_allowed", "backend_failed", "driver_error",
    "invalid_install_artifact", "session_busy", "session_disconnected", "session_ended",
    "transport_timeout",
}
DETAILS = {
    "failure": {"CalledProcessError", "TimeoutExpired", "OSError"},
    "backend_reason": {"invalid_app_state", "installd_no_reply", "device_staging_failed"},
}


def main():
    ci_only()
    control, bundle, output = sys.argv[1:]
    control = Path(control)
    report = {"status": "failed", "operation": "session.identify"}
    try:
        # Both the 145 s install and 70 s registration check run in one UI action.
        with LiveUI.open(control / "connection.json", control / "token", timeout=230, retries=0) as ui:
            ui.identify()
            report["operation"] = "app.status"
            state = ui.action("app.status", {"id": bundle})["result"]
            if state["id"] != bundle or state["installed"] is not False:
                raise ValueError("Fresh guest did not report the app as absent")
            report["fresh_guest"] = True
            report["operation"] = "app.install"
            state = ui.action("app.install", {"id": bundle})["result"]
            if state["id"] != bundle or state["installed"] is not True:
                raise ValueError("Install did not verify registration")
            report["status"] = "passed"
    except ClientError as error:
        report["error"] = error.code if error.code in ERROR_CODES else "ClientError"
        if type(error.status) is int:
            report["http_status"] = error.status
        if isinstance(error.details, dict):
            report.update({key: error.details[key] for key, values in DETAILS.items()
                           if isinstance(error.details.get(key), str) and error.details[key] in values})
            if error.details.get("operation") in ("app-state", "install"):
                report["backend_operation"] = error.details["operation"]
    except (OSError, ValueError, KeyError, TypeError) as error:
        report["error"] = type(error).__name__
    finally:
        dump(Path(output), report)
    if report["status"] != "passed":
        raise SystemExit(f"UITA KiraBot provisioning failed during {report['operation']}: "
                         f"{report.get('error', 'verification-error')}")


if __name__ == "__main__":
    main()
