import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys

UPSTREAM = "Dicklesworthstone/coding_agent_session_search"
REPO = os.environ["GITHUB_REPOSITORY"]
BASE = os.environ["GITHUB_SHA"]
RUNNERS = {
    "linux-x64": "ubuntu-24.04",
    "linux-arm64": "ubuntu-24.04-arm",
    "darwin-arm64": "macos-15",
}


def run(*args):
    return subprocess.check_output(args, text=True).strip()


def git(*args):
    return run("git", *args)


def api(path, *args):
    return json.loads(run("gh", "api", f"repos/{REPO}/{path}", *args))


def require(condition, reason):
    if not condition:
        raise SystemExit(reason)


def output(**values):
    platforms = ["linux-x64"] if "preview" in values else RUNNERS
    values["matrix"] = json.dumps([{"platform": p, "runner": RUNNERS[p]} for p in platforms])
    with open(os.environ["GITHUB_OUTPUT"], "a") as outputs:
        for key, value in values.items():
            print(f"{key}={value}", file=outputs)


def version(tag):
    require(re.fullmatch(r"v\d+\.\d+\.\d+", tag), f"Unexpected upstream release: {tag}")
    return tuple(map(int, tag[1:].split(".")))


def next_tag(upstream, tags, base):
    current = version(upstream)
    previous = []
    for tag, commit in tags:
        match = re.fullmatch(r"(v\d+\.\d+\.\d+)\.(\d+)", tag)
        if match:
            previous.append((version(match[1]), int(match[2]), commit))
    if not previous:
        return upstream + ".1"
    last, revision, commit = max(previous)
    require(current >= last, "Upstream release moved backwards")
    if current > last:
        return upstream + ".1"
    if commit != base:
        return f"{upstream}.{revision + 1}"
    return None


def propose(tag, upstream):
    require(not git("diff", "--name-only", BASE + "..." + upstream, "--", ".github"),
            "Review upstream automation changes manually")
    branch = f"sync/{tag}-{BASE[:12]}"
    tree = git("merge-tree", "--write-tree", BASE, upstream)
    require(re.fullmatch("[0-9a-f]{40}", tree), "Upstream merge conflict")
    ref = "refs/heads/" + branch
    if git("ls-remote", "origin", ref):
        git("fetch", "--no-tags", "origin", ref)
        candidate = git("rev-parse", "FETCH_HEAD")
        require(git("show", "-s", "--format=%T %P", candidate) == f"{tree} {BASE} {upstream}",
                "Existing sync branch differs from upstream merge")
    else:
        candidate = git("-c", "user.name=github-actions[bot]", "-c",
                        "user.email=41898282+github-actions[bot]@users.noreply.github.com",
                        "commit-tree", tree, "-p", BASE, "-p", upstream,
                        "-m", f"chore: merge upstream cass {tag}")
        git("push", "origin", f"{candidate}:{ref}")
    prs = api(f"pulls?base=main&head={REPO.split('/')[0]}:{branch}&state=all")
    if prs:
        require(prs[0]["state"] == "open", "Sync PR closed; inspect before retrying")
        pr = prs[0]["number"]
    else:
        body = Path(os.environ["RUNNER_TEMP"]) / "body.md"
        body.write_text(f"Update cass to [upstream {tag}](https://github.com/{UPSTREAM}/releases/tag/{tag}).\n\n"
                        "The fork keeps Codex SQLite recovery and OpenCode session lineage. "
                        "The release waits for the connector and recall checks on macOS and Linux.\n")
        url = run("gh", "pr", "create", "-R", REPO, "--base", "main", "--head", branch,
                  "--title", f"chore: update cass to {tag}", "--body-file", str(body))
        print(url)
        pr = int(url.rsplit("/", 1)[1])
    return candidate, pr


def plan():
    if os.environ["PREVIEW"] == "true":
        sha = run("gh", "api", f"repos/{UPSTREAM}/commits/main", "--jq", ".sha")
        require(re.fullmatch("[0-9a-f]{40}", sha), "Invalid upstream SHA")
        known = subprocess.run(["git", "cat-file", "-e", sha], stderr=subprocess.DEVNULL)
        if known.returncode == 0 and git("merge-base", BASE, sha) == sha:
            print("Upstream main already included")
            return
        output(candidate=BASE, preview=sha)
        return
    stable = run("gh", "api", f"repos/{UPSTREAM}/releases/latest", "--jq", ".tag_name")
    version(stable)
    git("fetch", "--no-tags", f"https://github.com/{UPSTREAM}.git", "refs/tags/" + stable)
    upstream = git("rev-parse", "FETCH_HEAD^{commit}")
    tags = [(t, git("rev-parse", t + "^{commit}"))
            for t in git("tag", "-l", "v*.*.*.*").splitlines() if re.fullmatch(r"v\d+(\.\d+){3}", t)]
    tag = next_tag(stable, tags, BASE)
    if git("merge-base", BASE, upstream) != upstream:
        require(tag and tag.endswith(".1"), "Upstream tag changed after publication")
        candidate, pr = propose(stable, upstream)
        output(candidate=candidate, pr=pr, tag=tag)
    elif tag and not tag.endswith(".1") and not git(
        "diff", "--name-only", git("describe", "--tags", "--match", stable + ".[0-9]*", "--abbrev=0", BASE),
        BASE, "--", ".", ":(exclude).github"
    ):
        print("Only automation changed")
    elif tag:
        output(candidate=BASE, tag=tag)
    else:
        print("Already released", BASE)


def publish():
    candidate, pr, tag = (os.environ[key] for key in ("CANDIDATE", "PR", "TAG"))
    assets = []
    for platform in RUNNERS:
        archive = Path(f"dist/cass-{platform}.tar.gz")
        checksum = archive.with_suffix(".gz.sha256")
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        require(checksum.read_text().strip() == f"{digest}  {archive.name}", "Bad checksum")
        assets.extend([str(archive), str(checksum)])
    require(api("git/ref/heads/main")["object"]["sha"] == BASE, "main changed; retry")
    target = BASE
    if pr:
        info = api(f"pulls/{pr}")
        require(info["base"]["ref"] == "main" and info["head"]["sha"] == candidate,
                "PR changed since verification")
        result = api(f"pulls/{pr}/merge", "-X", "PUT", "-f", f"sha={candidate}", "-f", "merge_method=merge")
        require(result["merged"], "Merge failed")
        target = result["sha"]
        git("fetch", "origin", target, candidate)
        require(git("rev-parse", target + "^{tree}") == git("rev-parse", candidate + "^{tree}"),
                "Merged tree differs from tested tree")
    else:
        require(candidate == BASE, "Unverified release target")
    print(run("gh", "release", "create", tag, "-R", REPO, "--target", target,
              "--title", "cass " + tag, "--notes", f"Verified fork build from {target}.", *assets))


if __name__ == "__main__":
    {"plan": plan, "publish": publish}[sys.argv[1]]()
