"""Copies the published images and the Helm chart to the address they had before the repository moved.

A GHCR package stays with the account that published it when its repository is transferred, so every
install made before the move still pulls from there
(docs/decisions/2026-12-26-images-at-the-old-address.md).

  old_address.py NEW_OWNER OLD_OWNER REPOSITORY
      for example: old_address.py ghcr.io/picsou-finance ghcr.io/cloeille picsou-finance

Run it in a checkout with the full history. The app and its connectors must run the same version, so a tag
such as `latest` or `nightly` moves only once every image it names is at the old address. It copies only what
differs, so running it again is safe and finishes a copy that stopped half way. It never deletes a tag. Both addresses are read without signing in, as a user reads them: a package left
private at either one fails here. Writing uses `skopeo login`.
"""

from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import re
import subprocess
import sys

from sidecars import publish_matrix

# What no install outside `main` names: a commit's images (but those of a nightly), the layer caches
# (several GB) and the chart's pre-releases of `main`. The rest is a release, a channel, or a release line.
NOT_COPIED = re.compile(r"^sha-|^buildcache-|-main\.")
VERSION = re.compile(r"\d+\.\d+\.\d+(-.+)?")
CONNECTOR = re.compile(r"services/([^/]+)/Dockerfile:ARG SIDECAR_BASE=picsou-sidecar-(\w+)")
ANONYMOUS = ("--no-creds", "--retry-times=3")


def run(*command):
    return subprocess.run(command, check=True, capture_output=True).stdout


def digest(reference):
    # --raw: the digest of the multi-platform index, and the only form that also reads a Helm chart.
    return hashlib.sha256(run("skopeo", "inspect", "--raw", *ANONYMOUS, f"docker://{reference}")).hexdigest()


def tags(package):
    listed = json.loads(run("skopeo", "list-tags", *ANONYMOUS, f"docker://{package}"))["Tags"]
    return [tag for tag in listed if not NOT_COPIED.search(tag)]


def commit_of(app, tag):
    config = json.loads(run("skopeo", "inspect", "--config", *ANONYMOUS, f"docker://{app}:{tag}"))
    return config["config"]["Labels"]["org.opencontainers.image.revision"]


def images(app, commit, tag):
    """The images that were published for a commit, under a version or as a nightly.

    Not those of the checkout: `main` may have dropped a connector since, or have one with no image yet.
    """
    # Removing leaked data rewrites the history: the commit an image names is then gone, and its git tag moved.
    known = subprocess.run(["git", "cat-file", "-e", commit], capture_output=True).returncode == 0
    revision = commit if known else f"refs/tags/{tag}"
    found = run("git", "grep", "-E", "^ARG SIDECAR_BASE=", revision, "--", "services/*-auth/Dockerfile").decode()
    connectors = [{"service": service, "base": base} for service, base in CONNECTOR.findall(found)]
    return [entry["image"] for entry in publish_matrix(app, connectors)] + [
        f"{app}/sidecar-{base}" for base in sorted({connector["base"] for connector in connectors})]


def attempt(problem, action, *args):
    """The action's result, or None once its failure is reported."""
    try:
        return action(*args)
    except subprocess.CalledProcessError as error:
        reason = " ".join(error.stderr.decode(errors="replace").split())[-600:]
        print(f"::error::{problem} {reason}\n", end="")  # one write: several threads print
        return None


def write(package, expected, target):
    """Points `target` at one manifest of a package: "copied", "up to date", or None after a failure."""
    try:
        if digest(target) == expected:
            return "up to date"
    except subprocess.CalledProcessError:
        pass  # Not there yet, or private: the copy, or the check that follows it, says which.
    # --all takes every platform. --preserve-digests fails rather than rewrite a manifest: an install
    # that pins a digest must find the same one at both addresses. By digest, since a tag may move meanwhile.
    if attempt(f"{target} is not up to date:", run, "skopeo", "copy", "--all", "--preserve-digests",
               "--src-no-creds", "--retry-times=3", f"docker://{package}@sha256:{expected}", f"docker://{target}") is None:
        return None
    # The account that wrote it can read it even when no one else can.
    if attempt(f"{target} is copied, but cannot be pulled. Is it public?", digest, target) is None:
        return None
    return "copied"


def main(new_owner, old_owner, repository):
    app, chart = f"{new_owner}/{repository}", f"{new_owner}/charts/picsou"
    unreadable = "cannot be pulled. Is it published and public?"
    done = {}

    def copy(tag, source, packages):
        """Copies `source` of every package as `tag`, or of none if one of them cannot be pulled."""
        digests = list(pool.map(lambda package: attempt(
            f"{tag} is not copied: {package}:{source} {unreadable}", digest, f"{package}:{source}"), packages))
        if None in digests:
            return False
        results = list(pool.map(lambda package, expected: write(
            package, expected, f"{old_owner}{package.removeprefix(new_owner)}:{tag}"), packages, digests))
        print(f"{packages[0]}:{tag}: {results.count('copied')} of {len(packages)} packages copied")
        return None not in results

    with ThreadPoolExecutor(max_workers=8) as pool:
        app_tags = attempt(f"{app} {unreadable}", tags, app)
        if app_tags is None:
            return 1
        manifests = list(pool.map(lambda tag: attempt(f"{app}:{tag} {unreadable}", digest, f"{app}:{tag}"), app_tags))
        versions = {manifest: tag for tag, manifest in zip(app_tags, manifests) if VERSION.fullmatch(tag)}
        for tag, manifest in zip(app_tags, manifests):
            commit = manifest and attempt(f"{tag} is not copied: its commit is unknown.", commit_of, app, tag)
            packages = commit and attempt(f"{tag} is not copied: its list of images is unknown.",
                                          images, app, commit, versions.get(manifest, tag))
            if not packages:
                done[tag] = False
                continue
            # What the tag names, under a name that every image of the build carries: its version, or its
            # commit for a nightly. The tag itself may still name the build before on some images, when one
            # failed to build or when nightly.yml stopped half way.
            source = versions.get(manifest, f"sha-{commit[:7]}")
            if source not in done:
                done[source] = copy(source, source, packages)
            if source != tag:
                if not done[source]:
                    print(f"::error::{tag} is not copied: it waits for {source}")
                done[tag] = done[source] and copy(tag, source, packages)

        chart_tags = attempt(f"{chart} {unreadable}", tags, chart)
        if chart_tags is None:
            return 1
        # The chart names the images of the new address, at both addresses: it was packaged for them. An
        # upgrade must not reach a cluster before it can pull every one of them.
        charts = []
        for tag in chart_tags:
            if not done.get(tag):
                print(f"::error::{chart}:{tag} is not copied: it waits for the images of {tag}")
            charts.append(bool(done.get(tag)) and copy(tag, tag, [chart]))
    return 0 if all(done.values()) and all(charts) else 1


if __name__ == "__main__":
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    sys.stdout.reconfigure(line_buffering=True)  # a run stopped by its time limit keeps its log
    sys.exit(main(*sys.argv[1:]))
