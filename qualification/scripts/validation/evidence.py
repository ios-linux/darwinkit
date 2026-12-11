"""Validate tracker and evidence cross-references."""

import csv
import json
from pathlib import Path
import re
from urllib.parse import unquote, urlsplit


def require(test, message):
    if not test:
        raise SystemExit(message)


with Path("REQUIREMENTS_TRACEABILITY.csv").open(newline="") as source:
    rows = list(csv.DictReader(source))
by_id = {row["id"]: row for row in rows}
require(bool(rows) and len(by_id) == len(rows), "Missing or duplicate requirement identifiers")
for row in rows:
    require(None not in row and all(value is not None for value in row.values()),
            f"Unexpected number of requirement fields in {row['id']}")

run_prefix = "https://github.com/ios-linux/ios-linux-qualification/actions/runs/"
issue_prefix = "https://github.com/ios-linux/ios-linux-qualification/issues/"
index = json.loads(Path("EVIDENCE_INDEX.json").read_text())
require(index["schema"] == 1, "Unexpected evidence index schema")
by_run = {item["url"]: item for item in index["runs"]}
require(len(by_run) == len(index["runs"]), "Duplicate evidence index runs")

for entry in index["runs"]:
    url = entry["url"]
    require(re.fullmatch(re.escape(run_prefix) + r"\d+", url), f"Invalid run URL: {url}")
    for item in entry["requirements"]:
        require(item in by_id, f"Untracked requirement {item} in {url}")
    verified_requirements = entry.get("verified_requirements", [])
    require(set(verified_requirements) <= set(entry["requirements"]),
            f"Verified requirement missing from run scope in {url}")
    if entry["qualification"] == "verified" or verified_requirements:
        output = Path(entry["repository_evidence"])
        require(output.is_relative_to("evidence") and output.is_file(), f"Missing durable evidence {output}")
        for artifact in entry["artifacts"]:
            require(artifact.startswith(url + "/artifacts/"), f"Artifact does not belong to {url}")

for row in rows:
    item = row["id"]
    require(re.fullmatch(r"[A-Z][0-9A-Z]*-\d{3}", item), f"Invalid requirement identifier {item}")
    require(row["issue"].startswith(issue_prefix), f"Missing repository issue for {item}")
    require(bool(row["acceptance"]), f"Missing acceptance criteria for {item}")
    for dependency in filter(None, (part.strip() for part in row["dependencies"].split(";"))):
        require(dependency in by_id and dependency != item, f"Invalid dependency {dependency} for {item}")
    if row["qualification"] == "blocked":
        require(bool(row["blocker"]), f"Missing blocker for {item}")
    if row["qualification"] == "verified":
        run = by_run.get(row["actions_run"])
        require(run is not None and item in run["requirements"], f"Unindexed qualification for {item}")
        require(run["qualification"] == "verified" or item in run.get("verified_requirements", []),
                f"Run has not verified {item}")
        require(run["repository_evidence"] == row["evidence"], f"Evidence mismatch for {item}")

matrix_path = Path("reports/compatibility")
configurations = json.loads((matrix_path / "matrix.json").read_text())["configurations"]
with (matrix_path / "matrix.csv").open(newline="") as source:
    matrix_rows = list(csv.DictReader(source))

expected_matrix = [
    {**entry, "evidence": " | ".join(entry["evidence"])}
    for entry in configurations
]
require(matrix_rows == expected_matrix, "Compatibility CSV and JSON differ")
for configuration in configurations:
    if configuration["qualification"] == "verified":
        require(bool(configuration["evidence"]), f"Missing compatibility evidence for {configuration['capability']}")

print(f"Validated {len(rows)} tracked requirements, {len(by_run)} run references and {len(matrix_rows)} compatibility rows")


for document in (Path("HANDOFF.md"), Path("reports/performance/continuous-graphics.md")):
    if not document.is_file():
        continue
    checked_links = 0
    for destination in re.findall(r"\]\(([^)]+)\)", document.read_text()):
        target = urlsplit(destination)
        if target.scheme or not target.path:
            continue
        clean_path = unquote(target.path)
        link = (document.parent / clean_path).resolve()
        require(link.is_relative_to(Path.cwd()), f"Local link escapes the repository in {document}: {destination}")
        require(link.exists(), f"Broken local link in {document}: {destination}")
        checked_links += 1
    require(checked_links > 0 or document.name != "HANDOFF.md", f"No local evidence links in {document}")
    print(f"Validated {checked_links} repository-relative links in {document}")
