"""Check runner selections and legacy xcross references in Actions workflow YAML."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import sys

import yaml


UBUNTU = {"ubuntu-24.04", "ubuntu-24.04-arm"}
APPLE = {"macos-15", "macos-26", "xcode-27"}

# Each digest covers the reviewed Apple jobs' scheduling fields and their
# workflow triggers and inputs. See docs/MACOS_DEPENDENCY_INVENTORY.md for the
# qualification lanes and docs/UPSTREAM_MAINTENANCE_AND_CI.md for the fork lanes.
APPLE_SCHEDULING = {
    ("qualification", "linux-hosted-xcode-sdk.yml"): "11bf26cebe0a494a90ae0e5afefd28da26a9f667ed56666f31224c3c609b0ea0",
    ("qualification", "linux-x86sim-runtime.yml"): "a8be52a1027b0889fbbc942e78507445a1a210db38068d8494559f9bb0266a7d",
    ("qualification", "macos-compose.yml"): "a09cfe5e6749dacb83ee3383103510a0d0f901eb4796adc56431a8606ac55201",
    ("qualification", "macos-graphics-replay.yml"): "4254cf2f04fa3ca3133145dc30d8f121d5bcc7fda2b5aa18719ded5ff03bd63b",
    ("qualification", "macos-interface-builder.yml"): "0b8e7ce89577e9403f9f1df1d9d71da8b9d44bf5bf62b84fcbe0832fbeb497c0",
    ("qualification", "macos-kmp-tests.yml"): "080e8a742bfd44eff5661a235add3d26278ed1ed5c7d070908ceec6013b0271b",
    ("qualification", "macos-metal-reference.yml"): "1cb79b49080ac39d9cc74773ac62bb68c931af85b7bd73d80b8ce39e5361cb26",
    ("qualification", "macos-reference.yml"): "b19fb6f66cfb9b9489a4cab3ab4c2975e13fbd2114e9888686fb61f46499f051",
    ("qualification", "macos-swiftpm-tests.yml"): "e91219dc525672f362234944c64adff46e5ac1b8fe77da0da43581f665a0cf9f",
    ("qualification", "macos-two-devices.yml"): "acd0ca8330f8f654a70487136dea22c903b95058777339e14c020918bd1e9f4c",
    ("qualification", "macos-ui-test.yml"): "d63afd8f99d23673520efa1e09f691fe35d5c752874dcce4e91032c999a0c442",
    ("qualification", "macos-xcode-27-reference.yml"): "379bdb4fe97883639f3d9984d439319ad9ab0628ffc02f074198ad1441980853",
    ("qualification", "mtlvk-paired-ab.yml"): "f3251ec3221334812f6ff494acbc3e64797611ea6126c15de0e6f321d6b39ef8",
    ("qualification", "private-container-transfer-probe.yml"): "a657a44e682cd45f908afa77b02c129e96be339871e671cc83ff7c78f9c7e149",
    ("qualification", "private-xcode-registry-handoff.yml"): "cb6adfef89b62006c707999f063009583d602b3fcc46cdd8c241d05d92d09df2",
    ("qualification", "qualify-production-apps.yml"): "76cdd2b1553bb63e8f0e1679803508ce3c49f75687f07d89e0ddaccbfe5f9289",
    ("qualification", "release-crash-symbolication.yml"): "465c5459ae0823b4b475b2fb9a3de71ef6d8f4b88b895fbc7e58768b4fdab636",
    ("qualification", "runner-inventory.yml"): "4e8becf247dc2f0afb2ce506a86f450f2d19b2db7e2e7ae26d42f82e713a57bd",
    ("qualification", "ui-test-actions-reference.yml"): "9973500c2019135deb6f1f09e89c815d9549a504a48bec90daf39f2e0dc826f5",
    ("qualification", "x86sim-capabilities-qualify.yml"): "c555cf589df0cbc2bb1c2a67c3df80952678b06516e4dbe573c0088f999a7f8d",
    ("qualification", "xcode-27-input-probe.yml"): "f13e22b346fa6957665bc28afad9be135d790394f62f32670253533781609f8e",
    ("xtool", "build.yml"): "7ff1e5f05c4d2d06fb7b12e957132683f60c7ea0c8e6668d511b511169187d17",
    ("xtool", "release.yml"): "edc89068d2defb7122f6e394f9dc6d6963d0121b036b4109b09984a6a0917aac",
}

# Archive/checksum/attestation inspection shares selectors with the upstream
# CLI smoke jobs. Review the entire workflow before approving any change here.
XCROSS_PROVENANCE = "790bb2d941900669869a48a7d4147e50ebf4068ffba6bdf70290500cdd131c41"

MATRIX_REFERENCE = re.compile(r"matrix\.([a-zA-Z_][\w-]*(?:\.[a-zA-Z_][\w-]*)*)")
EXPRESSION = re.compile(r"\$\{\{\s*(.*?)\s*\}\}", re.DOTALL)
STRING = r"'(?:[^']|'')*'"
CONTEXT_VALUE = r"(?:github|inputs|matrix)(?:\.[a-zA-Z_][\w-]*)+"
PREDICATE = rf"!?{CONTEXT_VALUE}(?:\s*(?:==|!=)\s*{STRING})?"
CONDITION = rf"(?:{PREDICATE}(?:\s*&&\s*{PREDICATE})*|\(\s*{PREDICATE}(?:\s*(?:&&|\|\|)\s*{PREDICATE})*\s*\))"
CONDITIONAL = re.compile(rf"{CONDITION}\s+&&\s+({STRING})\s+\|\|\s+({STRING})")
LOCAL_CALL = re.compile(r"\./\.github/workflows/([\w.-]+\.ya?ml)")


class PolicyError(ValueError):
    pass


class WorkflowLoader(yaml.SafeLoader):
    """Preserve GitHub's 'on' key and reject duplicate YAML keys."""

    yaml_implicit_resolvers = {
        head: [(tag, pattern) for tag, pattern in resolvers if tag != "tag:yaml.org,2002:bool"]
        for head, resolvers in yaml.SafeLoader.yaml_implicit_resolvers.items()
    }

    def construct_mapping(self, node, deep=False):
        mapping = {}
        for key_node, value_node in node.value:
            key = self.construct_object(key_node, deep=deep)
            if key in mapping:
                raise PolicyError(f"duplicate YAML key {key!r} at line {key_node.start_mark.line + 1}")
            mapping[key] = self.construct_object(value_node, deep=deep)
        return mapping


WorkflowLoader.add_implicit_resolver(
    "tag:yaml.org,2002:bool", re.compile(r"^(true|false)$", re.IGNORECASE), list("tTfF")
)


def parse_workflow(source):
    workflow = yaml.load(source, Loader=WorkflowLoader)
    if not isinstance(workflow, dict) or not isinstance(workflow.get("jobs"), dict) or not workflow["jobs"]:
        raise PolicyError("expected a nonempty jobs mapping")
    return workflow


def fingerprint(value):
    serialized = json.dumps(value, sort_keys=True, separators=(",", ":"))
    return hashlib.sha256(serialized.encode()).hexdigest()


def conditional_results(expression):
    """Accept a two-way selector with literal outcomes and check both branches."""
    match = CONDITIONAL.fullmatch(expression)
    if match is None:
        raise PolicyError(f"cannot prove both outcomes of runner selector {expression!r}")
    return [branch[1:-1].replace("''", "'") for branch in match.groups()]


def matrix_labels(matrix, path):
    if not isinstance(matrix, dict):
        raise PolicyError("runner matrix must be a static mapping")
    axis, *properties = path.split(".")
    values = matrix.get(axis, [])
    if isinstance(values, str):
        expression = EXPRESSION.fullmatch(values)
        if expression is None:
            raise PolicyError(f"unsupported runner matrix axis {values!r}")
        json_selector = re.fullmatch(r"fromJSON\((.*)\)", expression[1], re.DOTALL | re.IGNORECASE)
        if json_selector is None:
            raise PolicyError(f"unsupported runner matrix axis {values!r}")
        branches = [json.loads(branch) for branch in conditional_results(json_selector[1])]
        if any(not isinstance(branch, list) or not branch for branch in branches):
            raise PolicyError("each runner matrix branch must yield a nonempty list")
        values = [value for branch in branches for value in branch]
    includes = matrix.get("include", [])
    if not isinstance(values, list) or not isinstance(includes, list):
        raise PolicyError("runner matrix axis and include must be lists")
    # Check both the base axis and all include rows, even if a job condition
    # or exclude entry would suppress a particular combination.
    values = [*values, *(row[axis] for row in includes)]
    for property_name in properties:
        values = [value[property_name] for value in values]
    return values


def runner_labels(job):
    selector = job["runs-on"]
    if not isinstance(selector, str):
        raise PolicyError("runs-on must be a single standard label or a supported selector (no groups or label arrays)")
    expression = EXPRESSION.fullmatch(selector)
    if expression is None:
        labels = [selector]
    elif matrix_reference := MATRIX_REFERENCE.fullmatch(expression[1]):
        labels = matrix_labels(job["strategy"]["matrix"], matrix_reference[1])
    else:
        labels = conditional_results(expression[1])

    if not labels:
        raise PolicyError("runner selector produced no labels")
    for label in labels:
        if not isinstance(label, str) or label not in UBUNTU | APPLE:
            raise PolicyError(f"unapproved runner label {label!r}")
    return set(labels)


def check_file(project, name, workflow, workflows):
    if "xcross" in json.dumps(workflow).lower():
        if (project, name) != ("qualification", "upstream-packages.yml") or fingerprint(workflow) != XCROSS_PROVENANCE:
            raise PolicyError("unapproved legacy xcross reference or change to the provenance workflow")

    apple_jobs = {}
    triggers = workflow.get("on")
    for job_id, job in workflow["jobs"].items():
        try:
            if "uses" in job:
                if "runs-on" in job:
                    raise PolicyError("a reusable workflow call cannot also set runs-on")
                match = LOCAL_CALL.fullmatch(job["uses"])
                if match is None:
                    raise PolicyError(f"external reusable workflow is unverified: {job['uses']!r}")
                target = match[1]
                events = workflows.get(target, {}).get("on")
                if isinstance(events, str):
                    events = [events]
                if "workflow_call" not in (events or ()):
                    raise PolicyError(f"missing or non-reusable workflow {target!r}")
                if (project, target) in APPLE_SCHEDULING:
                    call_with = job.get("with") or {}
                    approved_calls = (
                        (project, name, job_id, target, bool(call_with.get("macos_reference", False)))
                        == ("qualification", "linux-ui-test-actions.yml", "real-guest-leases", "linux-x86sim-runtime.yml", False),
                    )
                    if not any(approved_calls):
                        raise PolicyError(f"unapproved call to Apple-capable workflow {target!r}")
                continue
            labels = runner_labels(job)
            if labels & APPLE:
                apple_jobs[job_id] = {
                    "runs-on": job["runs-on"],
                    "if": job.get("if"),
                    "needs": job.get("needs"),
                    "matrix": job.get("strategy", {}).get("matrix"),
                }
        except (KeyError, TypeError, ValueError) as error:
            raise PolicyError(f"{job_id}: {error}") from error

    if apple_jobs:
        schedule = fingerprint({"on": triggers, "jobs": apple_jobs})
        if schedule != APPLE_SCHEDULING.get((project, name)):
            raise PolicyError(f"Apple runner scheduling requires review for {', '.join(apple_jobs)} (digest {schedule})")


def check_repository(root, project):
    directory = root / ".github/workflows"
    paths = sorted((*directory.glob("*.yml"), *directory.glob("*.yaml")))
    if not paths:
        raise PolicyError(f"{directory}: no workflow files found")

    workflows = {}
    for path in paths:
        try:
            if path.is_symlink():
                raise PolicyError("workflow must be a regular file")
            workflows[path.name] = parse_workflow(path.read_text(encoding="utf-8"))
        except (OSError, TypeError, ValueError, yaml.YAMLError) as error:
            raise PolicyError(f"{path}: {error}") from error

    for path in paths:
        try:
            check_file(project, path.name, workflows[path.name], workflows)
        except PolicyError as error:
            raise PolicyError(f"{path}: {error}") from error
    print(f"Runner policy verified for {len(paths)} workflows in {root}")


def check_controls():
    """Exercise allowed and rejected workflow YAML in the hosted policy job."""
    controls = (
        ("runs-on: ubuntu-24.04", None),
        ("runs-on: ubuntu-24.04-arm", None),
        ("runs-on: ubuntu-24.04-4core", "unapproved runner label"),
        ("runs-on: macos-15-xlarge", "unapproved runner label"),
        ("runs-on: macos-15", "Apple runner scheduling requires review"),
        ("runs-on: [self-hosted, linux]", "no groups or label arrays"),
        ("runs-on: {group: paid, labels: ubuntu-24.04}", "no groups or label arrays"),
        (
            "runs-on: ${{ matrix.runner }}\n"
            "    strategy:\n"
            "      matrix:\n"
            "        runner: [ubuntu-24.04]\n"
            "        include: [{runner: ubuntu-24.04-8core}]",
            "unapproved runner label",
        ),
        (
            "runs-on: ${{ inputs.arm && 'ubuntu-24.04-arm' || 'self-hosted' }}",
            "unapproved runner label",
        ),
        ("runs-on: ${{ inputs.arm && 'ubuntu-24.04-arm' || 'ubuntu-24.04' }}", None),
        (
            "runs-on: ${{ inputs.runner || inputs.arm && 'ubuntu-24.04-arm' || 'ubuntu-24.04' }}",
            "cannot prove both outcomes",
        ),
        ("runs-on: ${{ inputs.runner }}", "cannot prove both outcomes"),
        ("uses: owner/repo/.github/workflows/build.yml@v1", "external reusable workflow"),
        ("runs-on: ubuntu-24.04\n    steps: [{run: './xcross build'}]", "unapproved legacy xcross"),
    )
    for job, expected_error in controls:
        workflow = parse_workflow(f"on: push\njobs:\n  control:\n    {job}\n")
        try:
            check_file("qualification", "control.yml", workflow, {})
        except PolicyError as error:
            if expected_error is None or expected_error not in str(error):
                raise
        else:
            if expected_error is not None:
                raise PolicyError(f"negative control passed: {job}")
    print(f"Runner policy verified for {len(controls)} hosted controls")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", nargs="?", type=Path, default=Path.cwd())
    parser.add_argument("--project", choices=("qualification", "xtool", "x86sim"), default="qualification")
    parser.add_argument("--self-test", action="store_true", help="also check hosted positive and negative controls")
    args = parser.parse_args()

    try:
        check_repository(args.root, args.project)
        if args.self_test:
            check_controls()
    except PolicyError as error:
        print(f"Runner policy error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
