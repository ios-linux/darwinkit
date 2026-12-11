#!/usr/bin/env python3
"""Automated upstream synchronization for maintained ios-linux forks.

Monitors an upstream GitHub repository for new commits and releases, merges
upstream changes into a dedicated sync branch while preserving local patches,
detects merge conflicts cleanly, prevents duplicate PRs/issues, and never
auto-merges into the maintained branch.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path
from typing import Any
from urllib.error import HTTPError
from urllib.request import Request, urlopen


def run(cmd: list[str], *, check: bool = True, capture: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(cmd, check=check, text=True, capture_output=capture)


def gh_api(
    path: str,
    *,
    method: str = "GET",
    token: str | None = None,
    payload: dict[str, Any] | None = None,
) -> tuple[int, Any]:
    url = f"https://api.github.com/{path.lstrip('/')}"
    headers = {
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
        "User-Agent": "ios-linux-upstream-sync",
    }
    if token:
        headers["Authorization"] = f"Bearer {token}"
    data = json.dumps(payload).encode("utf-8") if payload is not None else None
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = Request(url, data=data, headers=headers, method=method)
    try:
        with urlopen(req, timeout=30) as resp:
            body = resp.read().decode("utf-8")
            return resp.status, json.loads(body) if body else {}
    except HTTPError as exc:
        body = exc.read().decode("utf-8", errors="replace")
        try:
            parsed = json.loads(body)
        except json.JSONDecodeError:
            parsed = {"message": body}
        return exc.code, parsed


def set_output(name: str, value: str) -> None:
    out_path = os.environ.get("GITHUB_OUTPUT")
    if out_path:
        with open(out_path, "a", encoding="utf-8") as fh:
            fh.write(f"{name}={value}\n")


def append_summary(markdown: str) -> None:
    summary_path = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary_path:
        with open(summary_path, "a", encoding="utf-8") as fh:
            fh.write(markdown + "\n")


def fetch_upstream_releases(upstream_repo: str, token: str | None) -> list[dict[str, Any]]:
    status, data = gh_api(f"repos/{upstream_repo}/releases?per_page=10", token=token)
    if status != 200 or not isinstance(data, list):
        return []
    return [
        {
            "tag": item.get("tag_name", ""),
            "name": item.get("name", ""),
            "prerelease": bool(item.get("prerelease", False)),
            "published_at": item.get("published_at", ""),
            "url": item.get("html_url", ""),
        }
        for item in data
    ]


def ensure_conflict_issue(
    repo: str,
    token: str,
    upstream_repo: str,
    upstream_sha: str,
    upstream_branch: str,
    maintained_branch: str,
    raw_branch: str,
    sync_branch: str,
    conflicts: list[str],
    commit_lines: list[str],
    releases: list[dict[str, Any]],
) -> int | None:
    status, issues = gh_api(
        f"repos/{repo}/issues?state=open&labels=upstream-sync,merge-conflict&per_page=20",
        token=token,
    )
    existing = next(
        (
            issue for issue in issues
            if "pull_request" not in issue
            and f"- **Maintained branch:** `{maintained_branch}`" in (issue.get("body") or "").splitlines()
        ),
        None,
    ) if status == 200 and isinstance(issues, list) else None
    short_sha = upstream_sha[:12]
    title = f"[Upstream Sync Conflict] {upstream_repo}@{short_sha}"
    conflict_bullets = "\n".join(f"- `{path}`" for path in conflicts) or "- (unable to enumerate files)"
    commit_preview = "\n".join(f"- {line}" for line in commit_lines[:25]) or "- (no commit list)"
    release_section = ""
    if releases:
        latest = releases[0]
        release_section = (
            f"\n### Latest Upstream Release\n"
            f"- [{latest['tag']}]({latest['url']}) (published {latest['published_at']}, "
            f"prerelease={latest['prerelease']})\n"
        )
    body = (
        f"## Upstream Synchronization Conflict Detected\n\n"
        f"- **Upstream:** `{upstream_repo}` (`{upstream_branch}` @ `{upstream_sha}`)\n"
        f"- **Maintained branch:** `{maintained_branch}`\n"
        f"- **Raw upstream mirror branch:** `{raw_branch}`\n"
        f"- **Detected at:** `{datetime.now(timezone.utc).isoformat()}`\n\n"
        f"### Conflicting Files ({len(conflicts)})\n{conflict_bullets}\n\n"
        f"### Incoming Upstream Commits ({len(commit_lines)} total)\n{commit_preview}\n"
        f"{release_section}\n"
        f"### Manual Resolution Steps\n"
        f"```bash\n"
        f"git fetch origin {maintained_branch} {raw_branch}\n"
        f"git checkout -b resolve/{sync_branch}-{short_sha} origin/{maintained_branch}\n"
        f"git merge --no-ff origin/{raw_branch}\n"
        f"# Resolve conflicts while preserving ios-linux patches and optimizations\n"
        f"git push origin HEAD:refs/heads/resolve/{sync_branch}-{short_sha}\n"
        f"```\n\n"
        f"> Automated sync never force-overwrites maintained patches or auto-merges unverified upstream commits.\n"
    )
    if existing:
        number = existing["number"]
        code, _ = gh_api(
            f"repos/{repo}/issues/{number}",
            method="PATCH",
            token=token,
            payload={"title": title, "body": body},
        )
        return number if code == 200 else None
    code, created = gh_api(
        f"repos/{repo}/issues",
        method="POST",
        token=token,
        payload={"title": title, "body": body, "labels": ["upstream-sync", "merge-conflict"]},
    )
    return created.get("number") if code in (200, 201) else None


def main() -> int:
    repo = os.environ["GITHUB_REPOSITORY"]
    upstream_repo = os.environ["UPSTREAM_REPO"]
    upstream_branch = os.environ.get("UPSTREAM_BRANCH", "main")
    maintained_branch = os.environ.get("MAINTAINED_BRANCH", "main")
    safe_maintained = maintained_branch.replace("/", "-")
    sync_branch = (
        f"sync/upstream-{upstream_branch}"
        if maintained_branch == "main"
        else f"sync/upstream-{upstream_branch}-to-{safe_maintained}"
    )
    raw_branch = (
        f"sync/upstream-raw-{upstream_branch}"
        if maintained_branch == "main"
        else f"sync/upstream-raw-{upstream_branch}-to-{safe_maintained}"
    )
    token = os.environ.get("SYNC_TOKEN") or os.environ.get("GITHUB_TOKEN", "")
    tracking_url = os.environ["SYNC_TRACKING_URL"]
    state_path = Path(".github/upstream-sync-state.json")
    now_iso = datetime.now(timezone.utc).isoformat()

    run(["git", "config", "user.name", "ios-linux-sync[bot]"])
    run(["git", "config", "user.email", "ios-linux-sync[bot]@users.noreply.github.com"])

    # Configure upstream remote and fetch branch + tags (tags stay local so pushing never triggers release workflows).
    existing_remotes = run(["git", "remote"]).stdout.split()
    upstream_url = f"https://github.com/{upstream_repo}.git"
    if "upstream" in existing_remotes:
        run(["git", "remote", "set-url", "upstream", upstream_url])
    else:
        run(["git", "remote", "add", "upstream", upstream_url])

    run(["git", "fetch", "origin", maintained_branch])
    run(["git", "fetch", "upstream", upstream_branch, "--tags"])

    maintained_sha = run(["git", "rev-parse", f"origin/{maintained_branch}"]).stdout.strip()
    upstream_sha = run(["git", "rev-parse", f"upstream/{upstream_branch}"]).stdout.strip()
    ahead_count = int(
        run(["git", "rev-list", "--count", f"origin/{maintained_branch}..upstream/{upstream_branch}"]).stdout.strip()
    )
    behind_count = int(
        run(["git", "rev-list", "--count", f"upstream/{upstream_branch}..origin/{maintained_branch}"]).stdout.strip()
    )
    commit_lines = [
        line
        for line in run(
            ["git", "log", "--oneline", "--no-merges", f"origin/{maintained_branch}..upstream/{upstream_branch}"]
        ).stdout.splitlines()
        if line.strip()
    ]
    releases = fetch_upstream_releases(upstream_repo, token or None)
    latest_release = releases[0]["tag"] if releases else ""

    prev_state: dict[str, Any] = {}
    if state_path.is_file():
        try:
            prev_state = json.loads(state_path.read_text(encoding="utf-8"))
        except json.JSONDecodeError:
            prev_state = {}

    prev_release = prev_state.get("latest_upstream_release", "")
    new_release_detected = bool(latest_release and latest_release != prev_release)

    set_output("upstream_sha", upstream_sha)
    set_output("maintained_sha", maintained_sha)
    set_output("ahead_count", str(ahead_count))
    set_output("latest_release", latest_release)
    set_output("sync_branch", sync_branch)

    if ahead_count == 0 and not new_release_detected:
        set_output("status", "up_to_date")
        set_output("has_changes", "false")
        set_output("conflict", "false")
        append_summary(
            f"### Upstream Sync: Up to Date\n"
            f"- **Upstream:** `{upstream_repo}@{upstream_sha[:12]}`\n"
            f"- **Maintained `{maintained_branch}`:** `{maintained_sha[:12]}` ({behind_count} local commits ahead of upstream)\n"
            f"- **Latest upstream release:** `{latest_release or 'none'}`\n"
            f"- **Checked at:** `{now_iso}`\n"
        )
        print(f"Up to date with {upstream_repo}@{upstream_sha[:12]} (latest release: {latest_release or 'none'}).")
        return 0

    # Prepare clean sync branch from our maintained branch so all local patches stay intact.
    run(["git", "checkout", "-B", sync_branch, f"origin/{maintained_branch}"])

    if ahead_count > 0:
        merge_proc = run(
            [
                "git",
                "merge",
                "--no-ff",
                "--no-edit",
                "-m",
                f"Merge upstream {upstream_repo}@{upstream_sha[:12]} into {maintained_branch}",
                f"upstream/{upstream_branch}",
            ],
            check=False,
        )
        if merge_proc.returncode != 0:
            conflicts = [
                line.strip()
                for line in run(["git", "diff", "--name-only", "--diff-filter=U"], check=False).stdout.splitlines()
                if line.strip()
            ]
            run(["git", "merge", "--abort"], check=False)
            if not conflicts:
                raise RuntimeError(f"Upstream merge failed: {merge_proc.stderr.strip()}")
            # Push raw upstream mirror so engineers can inspect and resolve immediately.
            run(["git", "push", "--force", "origin", f"upstream/{upstream_branch}:refs/heads/{raw_branch}"])
            issue_num = ensure_conflict_issue(
                repo,
                token,
                upstream_repo,
                upstream_sha,
                upstream_branch,
                maintained_branch,
                raw_branch,
                sync_branch,
                conflicts,
                commit_lines,
                releases,
            )
            set_output("status", "conflict")
            set_output("has_changes", "true")
            set_output("conflict", "true")
            set_output("issue_number", str(issue_num or ""))
            tracking = f"#{issue_num}" if issue_num else f"Record this conflict in {tracking_url}"
            append_summary(
                f"### Upstream Sync: MERGE CONFLICT\n"
                f"- **Upstream:** `{upstream_repo}@{upstream_sha[:12]}` ({ahead_count} new commits)\n"
                f"- **Conflicting files ({len(conflicts)}):** {', '.join(f'`{c}`' for c in conflicts)}\n"
                f"- **Raw upstream branch:** `{raw_branch}`\n"
                f"- **Tracking:** {tracking}\n"
            )
            print(f"Merge conflict detected across {len(conflicts)} file(s); {tracking}.")
            return 1

    # Record durable sync metadata on the sync branch (never collides with upstream files).
    state = {
        "upstream_repo": upstream_repo,
        "upstream_branch": upstream_branch,
        "upstream_sha": upstream_sha,
        "maintained_branch": maintained_branch,
        "maintained_base_sha": maintained_sha,
        "commits_merged": ahead_count,
        "latest_upstream_release": latest_release,
        "recent_upstream_releases": releases[:5],
        "synced_at_utc": now_iso,
        "status": "pending_review",
    }
    state_path.parent.mkdir(parents=True, exist_ok=True)
    state_path.write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8")
    run(["git", "add", str(state_path)])
    if run(["git", "diff", "--cached", "--quiet"], check=False).returncode != 0:
        run(
            [
                "git",
                "commit",
                "-m",
                f"chore(sync): record upstream metadata for {upstream_repo}@{upstream_sha[:12]}",
            ]
        )

    run(["git", "push", "--force", "origin", f"HEAD:refs/heads/{sync_branch}"])

    owner = repo.split("/")[0]
    status, open_prs = gh_api(
        f"repos/{repo}/pulls?state=open&head={owner}:{sync_branch}&base={maintained_branch}",
        token=token,
    )
    existing_pr = open_prs[0] if status == 200 and isinstance(open_prs, list) and open_prs else None

    pr_title = f"chore(upstream-sync): sync {upstream_repo}@{upstream_sha[:12]}"
    if new_release_detected:
        pr_title += f" (release {latest_release})"

    commits_md = "\n".join(f"- {line}" for line in commit_lines[:40]) or "- (release metadata update only)"
    if len(commit_lines) > 40:
        commits_md += f"\n- ... and {len(commit_lines) - 40} more commits"
    releases_md = "\n".join(
        f"- [{r['tag']}]({r['url']}) ({r['published_at']}, prerelease={r['prerelease']})" for r in releases[:5]
    ) or "- None"

    pr_body = (
        f"## Automated Upstream Synchronization\n\n"
        f"- **Upstream repository:** `https://github.com/{upstream_repo}`\n"
        f"- **Upstream branch / SHA:** `{upstream_branch}` @ `{upstream_sha}`\n"
        f"- **Target maintained branch:** `{maintained_branch}` (base `{maintained_sha[:12]}`, {behind_count} local commits preserved)\n"
        f"- **New upstream commits:** `{ahead_count}`\n"
        f"- **Latest upstream release:** `{latest_release or 'none'}`\n"
        f"- **Synced at:** `{now_iso}`\n\n"
        f"### Incoming Upstream Commits\n{commits_md}\n\n"
        f"### Recent Upstream Releases\n{releases_md}\n\n"
        f"### Review Policy\n"
        f"- All `ios-linux` patches and optimizations on `{maintained_branch}` are preserved via clean merge.\n"
        f"- **Do NOT auto-merge** until compatibility checks pass and changes are reviewed.\n"
    )

    pr_number: int | None = None
    pr_url = ""
    pr_note = ""
    if existing_pr:
        pr_number = existing_pr["number"]
        pr_url = existing_pr["html_url"]
        gh_api(
            f"repos/{repo}/pulls/{pr_number}",
            method="PATCH",
            token=token,
            payload={"title": pr_title, "body": pr_body},
        )
        gh_api(
            f"repos/{repo}/issues/{pr_number}/labels",
            method="POST",
            token=token,
            payload={"labels": ["upstream-sync"]},
        )
        gh_api(f"repos/{repo}/issues/{pr_number}/labels/merge-conflict", method="DELETE", token=token)
    else:
        code, created = gh_api(
            f"repos/{repo}/pulls",
            method="POST",
            token=token,
            payload={
                "title": pr_title,
                "head": sync_branch,
                "base": maintained_branch,
                "body": pr_body,
            },
        )
        if code in (200, 201):
            pr_number = created["number"]
            pr_url = created["html_url"]
            gh_api(
                f"repos/{repo}/issues/{pr_number}/labels",
                method="POST",
                token=token,
                payload={"labels": ["upstream-sync"]},
            )
        else:
            msg = created.get("message", str(created)) if isinstance(created, dict) else str(created)
            pr_note = (
                f"Branch `{sync_branch}` was pushed cleanly, but GitHub blocked automated PR creation "
                f"(HTTP {code}: {msg}). Enable Organization Settings -> Actions -> General -> "
                f"'Allow GitHub Actions to create and approve pull requests' or set secret `UPSTREAM_SYNC_TOKEN`, "
                f"or open the PR manually with:\n\n"
                f"```bash\ngh pr create --repo {repo} --base {maintained_branch} --head {sync_branch} "
                f"--label upstream-sync --title \"{pr_title}\"\n```"
            )
            # Fall back to opening/updating a single tracking issue so sync updates are never lost.
            s_code, open_issues = gh_api(
                f"repos/{repo}/issues?state=open&labels=upstream-sync&per_page=20",
                token=token,
            )
            sync_issue = next(
                (i for i in (open_issues if s_code == 200 and isinstance(open_issues, list) else []) if "pull_request" not in i and "[Upstream Sync Ready]" in i.get("title", "")),
                None,
            )
            issue_body = pr_body + "\n### Pull Request Creation Note\n" + pr_note + "\n"
            issue_title = f"[Upstream Sync Ready] {upstream_repo}@{upstream_sha[:12]}"
            if sync_issue:
                gh_api(
                    f"repos/{repo}/issues/{sync_issue['number']}",
                    method="PATCH",
                    token=token,
                    payload={"title": issue_title, "body": issue_body},
                )
            else:
                gh_api(
                    f"repos/{repo}/issues",
                    method="POST",
                    token=token,
                    payload={"title": issue_title, "body": issue_body, "labels": ["upstream-sync"]},
                )

    set_output("status", "synced_pr" if pr_number else "synced_branch_pr_blocked")
    set_output("has_changes", "true")
    set_output("conflict", "false")
    set_output("pr_number", str(pr_number or ""))
    set_output("pr_url", pr_url)

    append_summary(
        f"### Upstream Sync Complete\n"
        f"- **Upstream:** `{upstream_repo}@{upstream_sha[:12]}` ({ahead_count} commits)\n"
        f"- **Sync branch:** `{sync_branch}`\n"
        f"- **PR:** {pr_url or 'Creation blocked (see details below)'}\n"
        f"- **Latest release:** `{latest_release or 'none'}`\n"
        + (
            f"\n{pr_note}\n\nIf the fork tracker is unavailable, record the blocked PR in {tracking_url}.\n"
            if pr_note else ""
        )
    )
    print(f"Sync branch {sync_branch} pushed. PR: {pr_url or 'blocked by org Actions PR policy'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
