"""Tests of the ecosystem files of Weavon.

The files are the GitHub Action (action.yml), the pre-commit hooks, the
container image, the Homebrew formula, the Scoop manifest with its update
script, the VS Code extension, the Neovim plugin and the integrations guide.

The Unix steps of action.yml run end to end against a fake release on a local
HTTP server. The hooks and the editor plugins run against the real weavon
program when WEAVON_BIN names it or target/debug/weavon exists. The YAML files
are read with PyYAML or, when it is missing, with the YAML library of Ruby.

Run: python3 -B -m unittest tools/measure/test_ecosystem.py
"""

from __future__ import annotations

import hashlib
import importlib.util
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools" / "measure"))

from test_installers import Release  # noqa: E402

ACTION = ROOT / "action.yml"
HOOKS = ROOT / ".pre-commit-hooks.yaml"
DOCKERFILE = ROOT / "Dockerfile"
DOCKERIGNORE = ROOT / ".dockerignore"
DOCKER_WORKFLOW = ROOT / ".github" / "workflows" / "docker.yml"
RELEASE_WORKFLOW = ROOT / ".github" / "workflows" / "release.yml"
INSTALL_PS1 = ROOT / "install.ps1"
FORMULA = ROOT / "packaging" / "homebrew" / "weavon.rb"
SCOOP = ROOT / "packaging" / "scoop" / "weavon.json"
UPDATE_SCRIPT = ROOT / "packaging" / "update_manifests.py"
VSCODE = ROOT / "plugins" / "vscode"
NVIM = ROOT / "plugins" / "weavon.nvim"
GUIDE = ROOT / "docs" / "INTEGRATIONS.md"
TAG = "v0.3.0"
LINUX_TARGET = "x86_64-unknown-linux-gnu"
EXPRESSION = re.compile(r"\$\{\{\s*(.*?)\s*\}\}")


def load_yaml(path: Path):
    """Reads a YAML file with PyYAML, or with Ruby when PyYAML is missing."""
    try:
        import yaml  # type: ignore[import-not-found]
    except ImportError:
        ruby = shutil.which("ruby")
        if ruby is None:
            raise unittest.SkipTest("reading YAML needs PyYAML or Ruby")
        script = "require 'yaml'; require 'json'; puts JSON.generate(YAML.safe_load(File.read(ARGV[0])))"
        result = subprocess.run([ruby, "-e", script, str(path)], capture_output=True, text=True, check=True)
        return json.loads(result.stdout)
    with path.open(encoding="utf-8") as handle:
        return yaml.safe_load(handle)


def workflow_triggers(workflow: dict) -> dict:
    # YAML 1.1 reads the key `on` as the boolean true.
    return workflow.get("on", workflow.get(True, workflow.get("true")))


def weavon_program():
    """Returns the real weavon program, or None."""
    env = os.environ.get("WEAVON_BIN")
    if env:
        return env
    built = ROOT / "target" / "debug" / "weavon"
    return str(built) if built.is_file() else None


def release_targets() -> list[str]:
    return re.findall(r"^\s*- target: (\S+)$", RELEASE_WORKFLOW.read_text(encoding="utf-8"), re.M)


def bash_syntax_error(script: str):
    result = subprocess.run(["bash", "-n"], input=script, capture_output=True, text=True, check=False)
    return result.stderr if result.returncode else None


class ActionStructureTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.action = load_yaml(ACTION)
        cls.steps = cls.action["runs"]["steps"]

    def test_inputs_and_outputs(self):
        inputs = self.action["inputs"]
        self.assertEqual(set(inputs), {"version", "as-pandoc"})
        self.assertEqual(inputs["version"]["default"], TAG)
        self.assertEqual(inputs["as-pandoc"]["default"], "false")
        outputs = self.action["outputs"]
        self.assertEqual(set(outputs), {"version", "path"})
        self.assertEqual(outputs["version"]["value"], "${{ steps.check.outputs.version }}")
        self.assertEqual(outputs["path"]["value"], "${{ steps.check.outputs.path }}")

    def test_composite_action_with_no_other_action(self):
        self.assertEqual(self.action["runs"]["using"], "composite")
        for step in self.steps:
            self.assertNotIn("uses", step, step["name"])
            self.assertIn(step["shell"], ("bash", "pwsh"), step["name"])

    def test_inputs_reach_scripts_only_through_the_environment(self):
        for step in self.steps:
            self.assertNotRegex(step["run"], r"\$\{\{", f"{step['name']} has an expression in its script")

    def test_bash_scripts_parse(self):
        for step in self.steps:
            if step["shell"] == "bash":
                self.assertIsNone(bash_syntax_error(step["run"]), step["name"])

    def test_platform_steps(self):
        unix = [s for s in self.steps if s.get("if") == "runner.os != 'Windows'"]
        windows = [s for s in self.steps if s.get("if") == "runner.os == 'Windows'"]
        self.assertEqual(len(unix), 1)
        self.assertEqual(len(windows), 1)
        self.assertEqual(unix[0]["shell"], "bash")
        self.assertEqual(unix[0]["env"]["WEAVON_INSTALLER"], "${{ github.action_path }}/install.sh")
        self.assertIn('"$GITHUB_PATH"', unix[0]["run"])
        self.assertEqual(windows[0]["shell"], "pwsh")
        self.assertEqual(windows[0]["env"]["WEAVON_INSTALLER"], "${{ github.action_path }}\\install.ps1")
        self.assertIn("$env:GITHUB_PATH", windows[0]["run"])

    def test_windows_step_uses_the_parameters_of_install_ps1(self):
        script = next(s["run"] for s in self.steps if s["shell"] == "pwsh")
        used = set(re.findall(r"\b(Version|InstallDir|AsPandoc)\b\s*=", script)) | set(
            re.findall(r"\$arguments\.(\w+)", script)
        )
        self.assertEqual(used, {"Version", "InstallDir", "AsPandoc"})
        params = INSTALL_PS1.read_text(encoding="utf-8").split("function", 1)[0]
        for name in used:
            self.assertRegex(params, rf"\$({name})\b")

    @unittest.skipUnless(shutil.which("pwsh"), "the PowerShell parser needs pwsh")
    def test_pwsh_script_parses(self):
        script = next(s["run"] for s in self.steps if s["shell"] == "pwsh")
        check = (
            "$errors = $null; [void][System.Management.Automation.Language.Parser]::ParseInput("
            "[Console]::In.ReadToEnd(), [ref]$null, [ref]$errors); if ($errors) { $errors; exit 1 }"
        )
        result = subprocess.run(["pwsh", "-NoProfile", "-Command", check], input=script,
                                capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


FAKE_WEAVON = b"""#!/bin/sh
case "$(basename "$0")" in
  pandoc) echo 'pandoc 3.14' ;;
  *) echo 'weavon 0.3.0' ;;
esac
"""


@unittest.skipUnless(shutil.which("bash") and shutil.which("curl") and shutil.which("tar"),
                     "the Unix steps need bash, curl and tar")
class ActionRunTest(unittest.TestCase):
    """Runs the Unix steps of action.yml as the runner does, against a fake release."""

    @classmethod
    def setUpClass(cls):
        cls.steps = load_yaml(ACTION)["runs"]["steps"]

    def setUp(self):
        self.temp = Path(tempfile.mkdtemp(prefix="weavon-action-"))
        self.runner_temp = self.temp / "runner"
        self.runner_temp.mkdir()
        release = self.temp / "release" / TAG
        release.mkdir(parents=True)
        name = f"weavon-{TAG}-{LINUX_TARGET}"
        buffer = io.BytesIO()
        with tarfile.open(fileobj=buffer, mode="w:gz") as tar:
            member = tarfile.TarInfo(f"{name}/weavon")
            member.size = len(FAKE_WEAVON)
            member.mode = 0o755
            tar.addfile(member, io.BytesIO(FAKE_WEAVON))
        data = buffer.getvalue()
        (release / f"{name}.tar.gz").write_bytes(data)
        (release / f"{name}.tar.gz.sha256").write_text(f"{hashlib.sha256(data).hexdigest()}  {name}.tar.gz\n")
        self.server = Release(self.temp / "release")

    def tearDown(self):
        self.server.close()
        shutil.rmtree(self.temp, ignore_errors=True)

    def run_action(self, version, as_pandoc):
        """Runs each step for Linux. Returns the step outputs, the PATH lines and the last result."""
        outputs: dict[str, dict[str, str]] = {}
        github_path = self.temp / "github_path"
        github_path.write_text("")
        context = {
            "runner.temp": str(self.runner_temp),
            "github.action_path": str(ROOT),
            "inputs.version": version,
            "inputs.as-pandoc": as_pandoc,
        }
        result = None
        for step in self.steps:
            if step.get("if") == "runner.os == 'Windows'":
                continue
            self.assertIn(step.get("if"), (None, "runner.os != 'Windows'"))
            output_file = self.temp / f"output-{step['id'] if 'id' in step else len(outputs)}"
            output_file.write_text("")

            def value(match):
                name = match[1]
                if name.startswith("steps."):
                    _, step_id, _, key = name.split(".")
                    return outputs.get(step_id, {}).get(key, "")
                self.assertIn(name, context)
                return context[name]

            env = {
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "HOME": str(self.temp),
                "RUNNER_OS": "Linux",
                "RUNNER_TEMP": str(self.runner_temp),
                "GITHUB_OUTPUT": str(output_file),
                "GITHUB_PATH": str(github_path),
                "WEAVON_RELEASE_BASE_URL": self.server.url,
                "WEAVON_TARGET": LINUX_TARGET,
            }
            env.update({key: EXPRESSION.sub(value, str(raw)) for key, raw in step.get("env", {}).items()})
            script = self.temp / "step.sh"
            script.write_text(step["run"])
            result = subprocess.run(["bash", "--noprofile", "--norc", "-eo", "pipefail", str(script)],
                                    env=env, capture_output=True, text=True, check=False, timeout=60)
            if result.returncode != 0:
                return outputs, github_path.read_text().splitlines(), result
            if "id" in step:
                lines = output_file.read_text().splitlines()
                outputs[step["id"]] = dict(line.split("=", 1) for line in lines if "=" in line)
        return outputs, github_path.read_text().splitlines(), result

    def test_install_without_pandoc(self):
        outputs, paths, result = self.run_action(TAG, "false")
        self.assertEqual(result.returncode, 0, result.stderr)
        bin_dir = self.runner_temp / "weavon-bin"
        self.assertEqual(outputs["resolve"]["tag"], TAG)
        self.assertEqual(outputs["check"], {"version": "0.3.0", "path": str(bin_dir / "weavon")})
        self.assertEqual(paths, [str(bin_dir)])
        self.assertFalse((bin_dir / "pandoc").exists())

    def test_install_as_pandoc_and_a_version_without_v(self):
        outputs, paths, result = self.run_action("0.3.0", "true")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(outputs["resolve"]["tag"], TAG)
        pandoc = self.runner_temp / "weavon-bin" / "pandoc"
        self.assertTrue(pandoc.is_symlink())
        self.assertEqual(os.readlink(pandoc), "weavon")
        self.assertIn("pandoc 3.14", result.stdout)

    def test_a_bad_version_stops_before_the_install(self):
        _, paths, result = self.run_action("v1; touch pwned", "false")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("version must be latest or a tag", result.stdout)
        self.assertEqual(paths, [])
        self.assertFalse((self.temp / "pwned").exists())
        self.assertFalse((self.runner_temp / "weavon-bin").exists())

    def test_a_bad_as_pandoc_value_stops(self):
        _, _, result = self.run_action(TAG, "yes")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("as-pandoc must be true or false", result.stdout)


class PreCommitTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.hooks = {hook["id"]: hook for hook in load_yaml(HOOKS)}

    def test_hooks(self):
        self.assertEqual(set(self.hooks), {"weavon-lint", "weavon-fmt", "weavon-fmt-write"})
        for hook in self.hooks.values():
            self.assertEqual(hook["language"], "system")
            self.assertEqual(hook["types"], ["text"])
        self.assertEqual(self.hooks["weavon-lint"]["entry"], "weavon lint")
        self.assertEqual(self.hooks["weavon-fmt"]["entry"], "weavon fmt --check")
        self.assertEqual(self.hooks["weavon-fmt-write"]["entry"], "weavon fmt --write")

    def test_file_patterns(self):
        lint = re.compile(self.hooks["weavon-lint"]["files"])
        fmt = re.compile(self.hooks["weavon-fmt"]["files"])
        for name in ("a.md", "docs/b.markdown", "c.rst", "d.org", "e.html", "f.htm", "g.tex", "h.latex"):
            self.assertTrue(lint.search(name), name)
        for name in ("a.py", "md", "notes.mdx", "x.docx"):
            self.assertFalse(lint.search(name), name)
        self.assertTrue(fmt.search("a.md") and fmt.search("b.markdown"))
        self.assertFalse(fmt.search("c.rst"))

    @unittest.skipUnless(weavon_program(), "needs the weavon program")
    def test_hooks_run_with_the_real_program(self):
        program = weavon_program()
        with tempfile.TemporaryDirectory() as temp:
            bad = Path(temp, "bad.md")
            bad.write_text("# A\n\n### C\n\n#   D\n")
            good = Path(temp, "good.md")
            good.write_text("# A\n\nText.\n")

            def run(hook, *files):
                args = self.hooks[hook]["entry"].split()[1:]
                return subprocess.run([program, *args, *map(str, files)], capture_output=True, text=True)

            self.assertEqual(run("weavon-lint", good).returncode, 0)
            self.assertEqual(run("weavon-lint", bad).returncode, 1)
            self.assertEqual(run("weavon-fmt", good).returncode, 0)
            self.assertEqual(run("weavon-fmt", bad).returncode, 1)
            self.assertEqual(run("weavon-fmt-write", bad).returncode, 0)
            self.assertEqual(run("weavon-fmt", bad).returncode, 0)


class ContainerTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.dockerfile = DOCKERFILE.read_text(encoding="utf-8")
        cls.workflow = load_yaml(DOCKER_WORKFLOW)

    def arg(self, name):
        return re.search(rf"^ARG {name}=(\S+)$", self.dockerfile, re.M)[1]

    def test_versions_match_the_repository(self):
        self.assertEqual(self.arg("WEAVON_VERSION"), TAG)
        toolchain = (ROOT / "rust-toolchain.toml").read_text(encoding="utf-8")
        self.assertEqual(self.arg("RUST_VERSION"), re.search(r'channel = "([^"]+)"', toolchain)[1])

    def test_release_archives_exist_for_both_platforms(self):
        targets = release_targets()
        for arch, target in (("amd64", "x86_64-unknown-linux-gnu"), ("arm64", "aarch64-unknown-linux-gnu")):
            self.assertIn(f"{arch}) target={target} ;;", self.dockerfile)
            self.assertIn(target, targets)
        self.assertIn('name="weavon-$WEAVON_VERSION-$target"', self.dockerfile)
        self.assertIn('sha256sum -c "$name.tar.gz.sha256"', self.dockerfile)
        self.assertIn("FROM --platform=$BUILDPLATFORM", self.dockerfile)

    def test_runtime_image(self):
        final = self.dockerfile.rsplit("\nFROM ", 1)[1]
        self.assertTrue(final.startswith("gcr.io/distroless/cc-debian12:nonroot"))
        self.assertIn('ENTRYPOINT ["weavon"]', final)
        self.assertIn("WORKDIR /data", final)
        self.assertRegex(final, r"\nUSER 65532:65532\n")
        self.assertNotIn("RUN ", final)
        self.assertEqual(self.dockerfile.count("ln -s weavon /out/bin/pandoc"), 2)
        self.assertIn("FROM binary-${WEAVON_SOURCE} AS binary", self.dockerfile)
        self.assertEqual(self.arg("WEAVON_SOURCE"), "release")

    def test_dockerignore_keeps_what_the_source_build_needs(self):
        patterns = [line.strip().rstrip("/") for line in DOCKERIGNORE.read_text().splitlines()
                    if line.strip() and not line.startswith("#")]
        for name in ("target", ".git", "site", "env", "bindings", "plugins", "docs"):
            self.assertIn(name, patterns)
        for needed in ("crates", "Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "spec", "conformance",
                       "third_party", "LICENSE-MIT", "LICENSE-APACHE", "THIRD_PARTY_NOTICES.md"):
            self.assertTrue((ROOT / needed).exists(), needed)
            self.assertNotIn(needed, patterns)

    def test_workflow(self):
        triggers = workflow_triggers(self.workflow)
        self.assertEqual(triggers["push"], {"tags": ["v*"]})
        self.assertIn("tag", triggers["workflow_dispatch"]["inputs"])
        job = self.workflow["jobs"]["image"]
        self.assertEqual(job["permissions"], {"contents": "read", "packages": "write"})
        uses = [step["uses"] for step in job["steps"] if "uses" in step]
        self.assertEqual(len(uses), 1)
        self.assertRegex(uses[0], r"^actions/checkout@[0-9a-f]{40}$")
        text = DOCKER_WORKFLOW.read_text(encoding="utf-8")
        self.assertNotIn("secrets.", text)
        self.assertIn("--platform linux/amd64,linux/arm64", text)
        self.assertIn('echo "image=ghcr.io/${GITHUB_REPOSITORY,,}"', text)
        for step in job["steps"]:
            if "run" in step:
                self.assertIsNone(bash_syntax_error(step["run"]), step["name"])
                self.assertNotRegex(step["run"], r"\$\{\{", step["name"])


def load_update_script():
    spec = importlib.util.spec_from_file_location("update_manifests", UPDATE_SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class PackagingTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.update = load_update_script()

    def setUp(self):
        self.temp = Path(tempfile.mkdtemp(prefix="weavon-packaging-"))
        shutil.copytree(ROOT / "packaging", self.temp / "packaging",
                        ignore=shutil.ignore_patterns("__pycache__", "._*"))
        self.packaging = self.temp / "packaging"

    def tearDown(self):
        shutil.rmtree(self.temp, ignore_errors=True)

    def sums(self, tag, skip=()):
        lines = []
        for target in release_targets():
            name = self.update.archive_name(tag, target)
            if name not in skip:
                lines.append(f"{hashlib.sha256(name.encode()).hexdigest()}  {name}")
        lines.append(f"{'f' * 64}  weavon-{tag}-source.tar.gz")
        return "\n".join(lines) + "\n"

    def test_targets_match_the_release_workflow(self):
        musl_targets = {"x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl"}
        self.assertEqual(
            set(self.update.HOMEBREW_TARGETS) | {self.update.SCOOP_TARGET} | musl_targets,
            set(release_targets()),
        )

    @unittest.skipUnless(shutil.which("ruby"), "needs ruby")
    def test_formula_is_valid_ruby(self):
        result = subprocess.run(["ruby", "-c", str(FORMULA)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_formula_blocks_pick_the_right_archive(self):
        text = FORMULA.read_text(encoding="utf-8")
        # The formula follows the release of the repository it downloads
        # from, which a fork can publish ahead of TAG.
        tag = "v" + re.search(r'^\s*version "([^"]+)"', text, re.M)[1]
        blocks = re.findall(r"on_(macos|linux) do\n(.*?)\n  end\n", text, re.S)
        found = {}
        for system, body in blocks:
            for cpu, url in re.findall(r'on_(arm|intel) do\n\s*url "([^"]+)"', body):
                found[(system, cpu)] = url.rsplit("/", 1)[1]
        self.assertEqual(found, {
            ("macos", "arm"): f"weavon-{tag}-aarch64-apple-darwin.tar.gz",
            ("macos", "intel"): f"weavon-{tag}-x86_64-apple-darwin.tar.gz",
            ("linux", "arm"): f"weavon-{tag}-aarch64-unknown-linux-gnu.tar.gz",
            ("linux", "intel"): f"weavon-{tag}-x86_64-unknown-linux-gnu.tar.gz",
        })
        self.assertIn('generate_completions_from_executable(bin/"weavon", "completions")', text)
        self.assertIn('license any_of: ["MIT", "Apache-2.0"]', text)
        test_block = text.split("test do", 1)[1]
        self.assertIn("--version", test_block)
        self.assertIn('<h1 id="hello">Hello</h1>', test_block)

    @unittest.skipUnless(weavon_program(), "needs the weavon program")
    def test_formula_steps_work_with_the_real_program(self):
        program = weavon_program()
        version = re.search(r'^\s*version "([^"]+)"', FORMULA.read_text(), re.M)[1]
        self.assertIn(f"weavon {version}", subprocess.run([program, "--version"], capture_output=True,
                                                         text=True, check=True).stdout)
        for shell in ("bash", "zsh", "fish"):
            result = subprocess.run([program, "completions", shell], capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, shell)
            self.assertIn("weavon", result.stdout)
        with tempfile.TemporaryDirectory() as temp:
            Path(temp, "hello.md").write_text("# Hello\n\nSome *text*.\n")
            subprocess.run([program, "hello.md", "-o", "hello.html"], cwd=temp, check=True)
            html = Path(temp, "hello.html").read_text()
            self.assertIn('<h1 id="hello">Hello</h1>', html)
            self.assertIn("<em>text</em>", html)

    def test_scoop_manifest(self):
        manifest = json.loads(SCOOP.read_text(encoding="utf-8"))
        arch = manifest["architecture"]["64bit"]
        auto = manifest["autoupdate"]["architecture"]["64bit"]
        self.assertEqual(manifest["bin"], ["weavon.exe"])
        repo = re.match(r"https://github\.com/([^/]+/[^/]+)/releases/", arch["url"])[1]
        self.assertEqual(manifest["checkver"], {"github": f"https://github.com/{repo}"})
        version = manifest["version"]
        self.assertEqual(auto["url"].replace("$version", version), arch["url"])
        self.assertEqual(auto["extract_dir"].replace("$version", version), arch["extract_dir"])
        self.assertTrue(auto["url"].endswith("weavon-v$version-x86_64-pc-windows-msvc.zip"))
        self.assertEqual(auto["hash"], {"url": "$url.sha256"})

    def test_update_writes_every_hash_and_the_version(self):
        tag = "v0.4.0"
        sums = self.sums(tag)
        paths = self.update.update(tag, sums, self.packaging)
        self.assertEqual(len(paths), 2)
        formula = (self.packaging / "homebrew" / "weavon.rb").read_text()
        self.assertIn('version "0.4.0"', formula)
        self.assertNotIn("v0.3.0", formula)
        for target in self.update.HOMEBREW_TARGETS:
            name = self.update.archive_name(tag, target)
            digest = hashlib.sha256(name.encode()).hexdigest()
            self.assertIn(f'url "https://github.com/weavon/weavon/releases/download/{tag}/{name}"\n'
                          f'      sha256 "{digest}"', formula)
        scoop = json.loads((self.packaging / "scoop" / "weavon.json").read_text())
        name = f"weavon-{tag}-x86_64-pc-windows-msvc.zip"
        self.assertEqual(scoop["version"], "0.4.0")
        self.assertEqual(scoop["architecture"]["64bit"]["hash"], hashlib.sha256(name.encode()).hexdigest())
        self.assertEqual(scoop["architecture"]["64bit"]["extract_dir"], name[:-4])
        if shutil.which("ruby"):
            check = subprocess.run(["ruby", "-c", str(self.packaging / "homebrew" / "weavon.rb")],
                                   capture_output=True, text=True)
            self.assertEqual(check.returncode, 0, check.stderr)

    def test_update_is_idempotent(self):
        sums = self.sums(TAG)
        self.update.update(TAG, sums, self.packaging)
        first = [p.read_bytes() for p in sorted(self.packaging.rglob("weavon.*"))]
        self.update.update(TAG, sums, self.packaging)
        self.assertEqual(first, [p.read_bytes() for p in sorted(self.packaging.rglob("weavon.*"))])

    def test_a_missing_hash_changes_no_file(self):
        before = {p: p.read_bytes() for p in self.packaging.rglob("weavon.*")}
        missing = f"weavon-{TAG}-x86_64-pc-windows-msvc.zip"
        sums_file = self.temp / "SHA256SUMS.txt"
        sums_file.write_text(self.sums(TAG, skip=(missing,)))
        result = subprocess.run([sys.executable, "-B", str(UPDATE_SCRIPT), TAG, str(sums_file),
                                 "--packaging-dir", str(self.packaging)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn(missing, result.stderr)
        self.assertEqual(before, {p: p.read_bytes() for p in self.packaging.rglob("weavon.*")})

    def test_bad_inputs_are_errors(self):
        with self.assertRaisesRegex(self.update.ManifestError, "tag"):
            self.update.update("0.1.0", self.sums(TAG), self.packaging)
        with self.assertRaisesRegex(self.update.ManifestError, "line 1"):
            self.update.update(TAG, "not a checksum line\n", self.packaging)

    def test_command_line(self):
        sums_file = self.temp / "SHA256SUMS.txt"
        sums_file.write_text(self.sums(TAG))
        result = subprocess.run([sys.executable, "-B", str(UPDATE_SCRIPT), TAG, str(sums_file),
                                 "--packaging-dir", str(self.packaging)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.count("updated "), 2)


class VSCodeTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.manifest = json.loads((VSCODE / "package.json").read_text(encoding="utf-8"))
        cls.source = (VSCODE / "extension.js").read_text(encoding="utf-8")

    def test_commands_and_settings(self):
        declared = {c["command"] for c in self.manifest["contributes"]["commands"]}
        registered = set(re.findall(r'registerCommand\(\s*"([^"]+)"', self.source))
        self.assertEqual(declared, registered)
        self.assertEqual(declared, {"weavon.convert", "weavon.exportPdf", "weavon.lint", "weavon.format",
                                    "weavon.diff"})
        settings = self.manifest["contributes"]["configuration"]["properties"]
        self.assertEqual(settings["weavon.binaryPath"]["default"], "weavon")
        self.assertIs(settings["weavon.lintOnSave"]["default"], True)
        self.assertEqual(self.manifest["dependencies"], {})
        self.assertEqual(self.manifest["main"], "./extension.js")

    def test_no_shell(self):
        self.assertIn("execFile(", self.source)
        self.assertNotRegex(self.source, r"\b(exec|execSync|spawnSync)\(|shell:\s*true")
        self.assertIn("createDiagnosticCollection", self.source)
        self.assertIn("registerDocumentFormattingEditProvider", self.source)
        self.assertIn("onDidSaveTextDocument", self.source)

    @unittest.skipUnless(shutil.which("node"), "needs node")
    def test_extension_runs(self):
        check = subprocess.run(["node", "--check", str(VSCODE / "extension.js")], capture_output=True, text=True)
        self.assertEqual(check.returncode, 0, check.stderr)
        env = dict(os.environ)
        program = weavon_program()
        if program:
            env["WEAVON_BIN"] = program
        result = subprocess.run(["node", "--test", str(VSCODE / "test" / "extension.test.js")],
                                env=env, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


class NeovimTest(unittest.TestCase):
    def test_no_shell(self):
        source = (NVIM / "lua" / "weavon" / "init.lua").read_text(encoding="utf-8")
        self.assertIn("vim.system", source)
        self.assertNotRegex(source, r"os\.execute|io\.popen|vim\.fn\.system|jobstart")
        for name in ("WeavonConvert", "WeavonPdf", "WeavonLint", "WeavonFmt", "WeavonDiff"):
            self.assertIn(f'command("{name}"', source)

    @unittest.skipUnless(shutil.which("luajit"), "needs luajit")
    def test_plugin_runs(self):
        result = subprocess.run(["luajit", str(NVIM / "tests" / "test_weavon.lua")], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("not ok", result.stdout)


PROSE_FILES = (GUIDE, VSCODE / "README.md", NVIM / "README.md")


def prose_lines(path: Path):
    """Yields the prose lines of a Markdown file, without code, URLs and table labels."""
    fenced = False
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
        if line.lstrip().startswith("```"):
            fenced = not fenced
            continue
        if fenced or re.fullmatch(r"\|[\s|:-]+\|", line):
            continue
        text = re.sub(r"`[^`]*`", "", line)
        text = re.sub(r"\]\([^)]*\)", "]", text)
        yield number, text


class WritingTest(unittest.TestCase):
    """The guides use plain punctuation, so a reader can follow each sentence out loud."""

    def test_no_colons_semicolons_dashes_or_word_slashes(self):
        for path in PROSE_FILES:
            for number, text in prose_lines(path):
                with self.subTest(file=path.name, line=number):
                    self.assertNotRegex(text, r"[:;–—]|\s--?\s")
                    self.assertNotRegex(text, r"\b[A-Za-z]+/[A-Za-z]+\b")


if __name__ == "__main__":
    unittest.main()
