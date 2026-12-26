"""The copy of the published images to the address they had before the repository moved."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

import yaml

import test_sidecar_workflows as workflows

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github/workflows/old-address.yml"
NEW, OLD = "ghcr.io/picsou-finance", "ghcr.io/cloeille"
APP, CHART = f"{NEW}/picsou-finance", f"{NEW}/charts/picsou"

# A registry in a JSON file, {package: {tag: "<manifest>@<commit>"}}, behind the skopeo commands in use.
SKOPEO = '''#!{python} -IS
import fcntl, hashlib, json, os, sys, time
args = sys.argv[1:]
hang = os.environ.get("HANG")  # a file that ends the wait
if hang and args[0] == "copy" and "/demo" in args[-1]:
    for _ in range(100):
        if os.path.exists(hang):
            break
        time.sleep(0.1)
    else:
        open(hang, "w").close()  # nobody ended it: the test read the log too late
with open(os.environ["REGISTRY_FILE"], "r+") as file:
    fcntl.flock(file, fcntl.LOCK_EX)  # images are copied in parallel
    state = json.load(file)
    state["calls"].append(args)
    names = [a.removeprefix("docker://") for a in args if a.startswith("docker://")]
    def read(package, anonymous):
        return {{}} if anonymous and package in state["private"] else state["packages"].get(package, {{}})
    answer = None
    if args[0] == "list-tags":
        tags = read(names[0], "--no-creds" in args)
        answer = json.dumps({{"Tags": list(tags)}}) if tags else None
    elif args[0] == "inspect":
        package, tag = names[0].rsplit(":", 1)
        answer = read(package, "--no-creds" in args).get(tag)
        if answer and "--config" in args:
            labels = {{"org.opencontainers.image.revision": answer.split("@")[1]}}
            answer = json.dumps({{"config": {{"Labels": labels}}}})
        elif "--raw" not in args:
            answer = None  # without --raw, skopeo describes one platform and refuses a chart
    elif args[0] == "copy":
        (source, wanted), (target, target_tag) = names[0].split("@sha256:"), names[1].rsplit(":", 1)
        manifest = next((found for found in read(source, "--src-no-creds" in args).values()
                         if hashlib.sha256(found.encode()).hexdigest() == wanted), None)
        if manifest and target not in state["read_only"]:
            state["packages"].setdefault(target, {{}})[target_tag] = manifest
            answer = ""
    file.seek(0); file.truncate(); json.dump(state, file)
if answer is None:
    sys.exit("denied")
print(answer, end="")
'''


def git(repository, *args):
    identity = {f"GIT_{who}_{key}": value for who in ("AUTHOR", "COMMITTER")
                for key, value in (("NAME", "Jane Doe"), ("EMAIL", "jane@example.com"))}
    return subprocess.run(["git", "-c", "commit.gpgsign=false", "-C", str(repository), *args], check=True, text=True,
                          capture_output=True, env={**os.environ, **identity, "GIT_CONFIG_GLOBAL": os.devnull}).stdout


def commit(repository, connectors):
    """Commits a repository with exactly these {connector: base}; returns the commit."""
    shutil.rmtree(repository / "services", ignore_errors=True)
    for name, base in connectors.items():
        (repository / "services" / name).mkdir(parents=True)
        (repository / "services" / name / "Dockerfile").write_text(f"ARG SIDECAR_BASE=picsou-sidecar-{base}\n")
    git(repository, "add", "-A")
    git(repository, "commit", "-q", "--allow-empty", "-m", "connectors")
    return git(repository, "rev-parse", "HEAD").strip()


def old(package):
    return package.replace(NEW, OLD)


class OldAddressTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)
        self.repository = self.directory / "repository"
        self.repository.mkdir()
        git(self.repository, "init", "-q")
        # Every push to main publishes a chart of its own, so the package exists before the first release.
        self.packages, self.private, self.read_only = {CHART: {"1.3.18-main.20261226.g0123456": "main@0"}}, [], []
        self.connectors = {"amex-auth": "python", "tr-auth": "chromium"}
        self.commit = commit(self.repository, self.connectors)

    def images(self, connectors=None):
        connectors = self.connectors if connectors is None else connectors
        return [APP, f"{APP}/demo", *(f"{APP}/{name}" for name in connectors),
                *(f"{APP}/sidecar-{base}" for base in sorted(set(connectors.values())))]

    def publish(self, *tags, images=None, chart=True, commit=None):
        """What docker.yml pushes for one commit: the same tags on every image, then the chart."""
        commit = commit or self.commit
        if tags[0][0].isdigit():
            git(self.repository, "tag", "-f", tags[0], commit)  # a release starts with the push of its tag
        manifest = f"{tags[0]}@{commit}"
        for image in images or self.images():
            self.packages.setdefault(image, {}).update({tag: manifest for tag in (*tags, f"sha-{commit[:7]}")})
        if chart:
            self.packages.setdefault(CHART, {})[tags[0]] = manifest

    def start_copy(self, **env):
        """Starts the workflow's last step on the registry."""
        step = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]["copy"]
        self.registry, skopeo = self.directory / "registry.json", self.directory / "skopeo"
        self.registry.write_text(json.dumps({"packages": self.packages, "private": self.private,
                                        "read_only": self.read_only, "calls": []}))
        skopeo.write_text(SKOPEO.format(python=sys.executable))
        skopeo.chmod(0o755)
        scripts = self.repository / ".github"
        if not scripts.exists():
            scripts.symlink_to(ROOT / ".github")
        return subprocess.Popen(
            ["bash", "--noprofile", "--norc", "-e", "-o", "pipefail", "-c", step["steps"][-1]["run"]],
            cwd=self.repository, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            env={**os.environ, **step["env"], "GITHUB_REPOSITORY_OWNER": "Picsou-Finance", **env,
                 "PATH": f"{self.directory}{os.pathsep}{os.environ['PATH']}", "REGISTRY_FILE": str(self.registry)})

    def run_copy(self):
        """Runs that step to its end and keeps what it leaves on the registry."""
        process = self.start_copy()
        output, errors = process.communicate()
        state = json.loads(self.registry.read_text())
        self.packages, self.calls = state["packages"], state["calls"]
        return subprocess.CompletedProcess(process.args, process.returncode, output, errors)

    def assertCopied(self, tags, packages):
        for package in packages:
            with self.subTest(package=package):
                self.assertEqual(self.packages.get(old(package), {}),
                                 {tag: self.packages[package][tag] for tag in tags})

    def test_a_release_reaches_the_old_address_whole(self):
        self.publish("1.4.0", "1.4", "1", "latest", "stable")
        result = self.run_copy()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertCopied(("1.4.0", "1.4", "1", "latest", "stable"), self.images())
        self.assertCopied(("1.4.0",), [CHART])

    def test_the_images_of_a_commit_are_those_docker_yml_publishes(self):
        for dockerfile in (ROOT / "services").glob("*-auth/Dockerfile"):
            target = self.repository / dockerfile.relative_to(ROOT)
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(dockerfile, target)
        git(self.repository, "add", "-A")
        git(self.repository, "commit", "-q", "-m", "the real connectors")
        matrix = json.loads(workflows._sidecars("--publish", env={"GITHUB_REPOSITORY": APP}))
        images = [entry["image"] for entry in matrix] + [
            f"{APP}/sidecar-{base}" for base in ("python", "chromium", "camoufox")]
        self.publish("1.4.0", images=images, commit=git(self.repository, "rev-parse", "HEAD").strip())
        result = self.run_copy()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertCopied(("1.4.0",), [*images, CHART])

    def test_a_release_is_copied_with_its_own_connectors_not_those_of_main(self):
        # The copy may run days later: main has dropped a connector, and has one that no run published.
        self.publish("1.4.0", "latest")
        commit(self.repository, {"amex-auth": "python", "new-auth": "camoufox"})
        result = self.run_copy()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertCopied(("1.4.0", "latest"), self.images())

    def test_a_release_is_copied_after_the_history_was_rewritten(self):
        # A data leak is removed that way: the tag moves to a new commit, and the one the images name is gone.
        self.publish("1.4.0", "latest")
        git(self.repository, "commit", "-q", "--amend", "--allow-empty", "-m", "rewritten")
        git(self.repository, "tag", "-f", "1.4.0")
        git(self.repository, "reflog", "expire", "--expire=now", "--all")
        git(self.repository, "gc", "-q", "--prune=now")
        self.assertNotEqual(subprocess.run(["git", "-C", str(self.repository), "cat-file", "-e", self.commit],
                                           capture_output=True).returncode, 0)
        result = self.run_copy()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertCopied(("1.4.0", "latest"), self.images())

    def test_only_what_an_install_names_is_copied(self):
        self.publish("1.5.0-rc.1")
        self.publish("1.5.0-rc.1", "buildcache-app")
        nightly, unnamed = (commit(self.repository, self.connectors) for _ in range(2))
        self.publish("nightly", chart=False, commit=nightly)
        self.publish("sha", chart=False, commit=unnamed)
        for image in self.images():
            del self.packages[image]["sha"]
        self.assertEqual(self.run_copy().returncode, 0)
        # The nightly is copied under the name of its commit first, so all its images are there when it moves.
        self.assertCopied(("1.5.0-rc.1", "nightly", f"sha-{nightly[:7]}"), self.images())
        self.assertCopied(("1.5.0-rc.1",), [CHART])

    def test_a_second_run_copies_only_what_moved_and_keeps_older_versions(self):
        self.packages[old(APP)] = {"1.3.0": "older@0", "latest": "older@0"}
        self.publish("1.4.0", "latest")
        self.run_copy()
        self.publish("1.4.1", "latest")
        result = self.run_copy()
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(self.packages[old(APP)], {
            "1.3.0": "older@0", **{tag: self.packages[APP][tag] for tag in ("1.4.0", "1.4.1", "latest")}})
        copied = sorted(call[-1] for call in self.calls if call[0] == "copy")
        self.assertEqual(copied, sorted(
            [f"docker://{old(image)}:{tag}" for image in self.images() for tag in ("1.4.1", "latest")]
            + [f"docker://{old(CHART)}:1.4.1"]))

    def test_an_image_nobody_can_pull_holds_back_its_version_and_no_other(self):
        self.publish("1.4.0", "latest")
        self.run_copy()
        tr = f"{APP}/tr-auth"
        before = {package: dict(self.packages[old(package)]) for package in [*self.images(), CHART]}
        # tr-auth failed to build: its `latest` still names 1.4.0, while the others' names 1.4.1.
        self.publish("1.4.1", "latest", images=[image for image in self.images() if image != tr])
        result = self.run_copy()
        self.assertEqual(result.returncode, 1)
        self.assertEqual({package: self.packages[old(package)] for package in before}, before)
        self.assertIn(f"::error::1.4.1 is not copied: {tr}:1.4.1", result.stdout)
        self.assertIn("::error::latest is not copied: it waits for 1.4.1", result.stdout)
        self.assertIn(f"::error::{CHART}:1.4.1 is not copied: it waits", result.stdout)

    def test_a_refused_write_leaves_every_channel_on_the_version_before(self):
        self.publish("1.4.0", "1.4", "latest", "stable")
        self.publish("nightly", chart=False, commit=commit(self.repository, self.connectors))
        self.assertEqual(self.run_copy().returncode, 0)
        channels = ("1.4", "latest", "stable", "nightly")

        def moved():
            return {package: [self.packages[old(package)][tag] for tag in channels] for package in self.images()}

        before = moved()
        self.commit = commit(self.repository, self.connectors)
        # GHCR lists `latest` long before the newest version.
        self.publish("1.4.1", "1.4", "latest", "stable")
        self.publish("nightly", chart=False, commit=commit(self.repository, self.connectors))
        published = json.dumps(self.packages)
        for refused in (APP, f"{APP}/tr-auth"):
            with self.subTest(refused=refused):
                self.packages, self.read_only = json.loads(published), [old(refused)]
                self.assertEqual(self.run_copy().returncode, 1)
                self.assertEqual(moved(), before)
        self.read_only = []
        self.run_copy()
        self.assertNotEqual(moved(), before)

    def test_a_nightly_that_moved_for_some_images_only_is_copied_whole(self):
        # nightly.yml moves one tag after the other, the app first, and may stop on the way.
        self.publish("nightly", chart=False)
        newer = commit(self.repository, self.connectors)
        for image in self.images():
            self.packages[image][f"sha-{newer[:7]}"] = f"newer@{newer}"
        self.packages[APP]["nightly"] = f"newer@{newer}"
        self.assertEqual(self.run_copy().returncode, 0)
        self.assertEqual({self.packages[old(image)]["nightly"] for image in self.images()}, {f"newer@{newer}"})

    def test_a_held_back_nightly_fails_the_run(self):
        self.publish("1.4.0")
        newer = commit(self.repository, self.connectors)
        self.publish("nightly", chart=False, commit=newer)
        del self.packages[f"{APP}/tr-auth"][f"sha-{newer[:7]}"]
        self.assertEqual(self.run_copy().returncode, 1)

    def test_the_log_of_a_run_that_is_stopped_names_what_already_failed(self):
        self.publish("1.4.0")
        self.publish("1.4.1", images=[image for image in self.images() if image != f"{APP}/tr-auth"], chart=False)
        self.packages = {package: dict(sorted(tags.items(), reverse=True)) for package, tags in self.packages.items()}
        release = self.directory / "release"
        process = self.start_copy(HANG=str(release))
        try:
            line = process.stdout.readline()
            self.assertIn("::error::1.4.1 is not copied", line)
            self.assertIsNone(process.poll())
            self.assertFalse(release.exists())
        finally:
            release.touch()
            process.communicate()

    def test_a_package_left_private_is_named_at_either_address(self):
        for private in (f"{APP}/tr-auth", old(f"{APP}/tr-auth"), CHART, old(CHART)):
            with self.subTest(private=private):
                self.packages, self.private = {}, [private]
                self.publish("1.4.0")
                result = self.run_copy()
                self.assertEqual(result.returncode, 1)
                self.assertRegex(result.stdout, rf"::error::.*{private}\b.*public\?")

    def test_a_refused_write_is_reported_and_the_next_run_finishes_the_copy(self):
        self.read_only = [old(f"{APP}/tr-auth")]
        self.publish("1.4.0")
        result = self.run_copy()
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"::error::{old(APP)}/tr-auth:1.4.0 is not up to date", result.stdout)
        self.assertIn("denied", result.stdout)
        self.assertNotIn(old(CHART), self.packages)
        self.read_only = []
        self.assertEqual(self.run_copy().returncode, 0)
        self.assertCopied(("1.4.0",), [*self.images(), CHART])

    def test_a_refused_chart_fails_the_run(self):
        self.read_only = [old(CHART)]
        self.publish("1.4.0")
        self.assertEqual(self.run_copy().returncode, 1)

    def test_a_copy_keeps_every_platform_and_the_digest(self):
        self.publish("1.4.0")
        self.run_copy()
        copies = [call for call in self.calls if call[0] == "copy"]
        self.assertTrue(copies)
        for call in copies:
            self.assertLessEqual({"--all", "--preserve-digests", "--src-no-creds"}, set(call))


class OldAddressWorkflowTest(unittest.TestCase):
    def setUp(self):
        self.workflow = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
        self.job = self.workflow["jobs"]["copy"]

    def runs(self, run=None, repository="Picsou-Finance/picsou-finance", event="workflow_run", ref="refs/heads/main"):
        return bool(workflows._eval_gha_expr(self.job["if"], {"github": {
            "repository": repository, "event_name": event, "ref": ref, "event": {"workflow_run": run or {}}}}))

    def test_it_follows_releases_and_nightlies_only(self):
        def ci(event, ref):
            return {"path": ".github/workflows/ci.yml", "event": event, "head_branch": ref}

        nightly = {"path": ".github/workflows/nightly.yml", "event": "workflow_dispatch", "head_branch": "main"}
        for run, expected in ((ci("push", "1.4.0"), True), (ci("push", "v1.4.0"), True), (nightly, True),
                              (ci("push", "main"), False), (ci("push", "release/1.4"), False),
                              (ci("schedule", "main"), False),
                              # A fork names its branch as it likes: the event decides, not the name.
                              (ci("pull_request", "1.4.0"), False)):
            with self.subTest(run=run):
                self.assertIs(self.runs(run), expected)
                self.assertFalse(self.runs(run, repository="someone/picsou-finance"))
        self.assertTrue(self.runs(event="workflow_dispatch"))
        self.assertFalse(self.runs(event="workflow_dispatch", repository="someone/picsou-finance"))

    def test_the_workflows_it_follows_exist_under_these_names(self):
        # `workflow_run` matches the display name: renaming one of them would silently stop the copy.
        names = [workflows._load(path)["name"] for path in (workflows.CI_WORKFLOW, workflows.NIGHTLY_WORKFLOW)]
        self.assertEqual(self.workflow.get("on", self.workflow.get(True)), {
            "workflow_run": {"workflows": names, "types": ["completed"]}, "workflow_dispatch": None})

    def test_a_skipped_run_never_replaces_a_waiting_copy(self):
        # A workflow-level group is entered before the job's `if`, by every CI run that ends.
        self.assertNotIn("concurrency", self.workflow)
        self.assertEqual(self.job["concurrency"], {"group": "old-address", "cancel-in-progress": False})

    def test_the_token_never_meets_code_from_another_branch(self):
        checkout = next(step for step in self.job["steps"] if step.get("uses", "").startswith("actions/checkout@"))
        self.assertNotIn("ref", checkout["with"])
        self.assertNotIn("repository", checkout["with"])
        # The script reads the connectors of each release from its commit.
        self.assertEqual(checkout["with"]["fetch-depth"], 0)
        # The Run workflow form offers every branch, and the checkout above takes the one that is chosen.
        self.assertFalse(self.runs(event="workflow_dispatch", ref="refs/heads/feature"))

    def test_the_job_can_only_read_this_repository(self):
        self.assertEqual((self.workflow["permissions"], self.job["permissions"]), ({}, {"contents": "read"}))

    def test_signing_in_needs_the_secret_and_keeps_it_off_the_command_line(self):
        step = next(step for step in self.job["steps"] if "TOKEN" in step.get("env", {}))
        # skopeo refuses to sign in when neither this file nor a user session tells it where to keep the token.
        sign_in = {"REGISTRY_AUTH_FILE": "${{ runner.temp }}/old-address.json"}
        self.assertEqual(step["env"], {"TOKEN": "${{ secrets.OLD_GHCR_TOKEN }}", **sign_in})
        self.assertEqual(self.job["steps"][-1]["env"], sign_in)
        with tempfile.TemporaryDirectory() as directory:
            log, skopeo = Path(directory) / "log", Path(directory) / "skopeo"
            skopeo.write_text(f'#!/bin/sh\ntoken=$(cat)\necho "$*" >> "{log}"\necho "stdin $token" >> "{log}"\n'
                              '[ "$token" != expired ]\n')
            skopeo.chmod(0o755)
            for token, expected in (("", 1), ("fake-token", 0), ("expired", 1)):
                with self.subTest(token=token):
                    result = subprocess.run(
                        ["bash", "--noprofile", "--norc", "-e", "-o", "pipefail", "-c", step["run"]],
                        env={"PATH": f"{directory}{os.pathsep}{os.environ['PATH']}", "TOKEN": token,
                             **self.job["env"]}, capture_output=True, text=True)
                    self.assertEqual(result.returncode, expected, result.stderr)
                    if not token:
                        self.assertIn("::error::The OLD_GHCR_TOKEN secret is missing", result.stdout)
                        self.assertFalse(log.exists())
                    if token == "expired":
                        self.assertIn("::error::GHCR refused OLD_GHCR_TOKEN", result.stdout)
            self.assertEqual(log.read_text().splitlines()[:2], [
                "login ghcr.io --username cloeille --password-stdin", "stdin fake-token"])


if __name__ == "__main__":
    unittest.main()
