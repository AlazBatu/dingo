#!/usr/bin/env python3
"""Host-side tests for the CI workflows and CI helper scripts."""

from __future__ import annotations

import base64
import io
import json
import shutil
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
CI_DIR = Path(__file__).resolve().parent
if str(CI_DIR) not in sys.path:
    sys.path.insert(0, str(CI_DIR))

import check_web_ui  # noqa: E402
import package_artifacts as pa  # noqa: E402
import probe_meeting_capture as recorder  # noqa: E402
import probe_microphone as microphone  # noqa: E402
import smoke  # noqa: E402

try:
    import yaml
except ImportError as exc:  # pragma: no cover - dependency is installed in CI
    raise SystemExit("PyYAML is required: python -m pip install PyYAML") from exc


class UniqueKeyLoader(yaml.SafeLoader):
    pass


def _construct_mapping(loader, node, deep=False):
    loader.flatten_mapping(node)
    mapping = {}
    for key_node, value_node in node.value:
        key = loader.construct_object(key_node, deep=deep)
        try:
            hash(key)
        except TypeError as exc:
            raise yaml.constructor.ConstructorError(
                None, None, "unhashable key", key_node.start_mark
            ) from exc
        if key in mapping:
            raise yaml.constructor.ConstructorError(
                None,
                None,
                f"duplicate key {key!r}",
                key_node.start_mark,
            )
        mapping[key] = loader.construct_object(value_node, deep=deep)
    return mapping


UniqueKeyLoader.add_constructor(
    yaml.resolver.BaseResolver.DEFAULT_MAPPING_TAG, _construct_mapping
)


def load_workflow(name: str) -> dict:
    path = ROOT / ".github" / "workflows" / name
    with path.open(encoding="utf-8") as handle:
        data = yaml.load(handle, Loader=UniqueKeyLoader)
    if not isinstance(data, dict):
        raise AssertionError(f"{name} did not parse to a mapping")
    return data


def workflow_on(data: dict):
    if "on" in data:
        return data["on"]
    return data.get(True)


def job_steps(job: dict) -> list[dict]:
    steps = job.get("steps", [])
    if not isinstance(steps, list):
        raise AssertionError("steps must be a list")
    return steps


def job_runs(job: dict) -> list[str]:
    runs = []
    for step in job_steps(job):
        run = step.get("run")
        if isinstance(run, str):
            runs.append(" ".join(run.split()))
    return runs


def walk_strings(value):
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for key, item in value.items():
            if isinstance(key, str):
                yield key
            yield from walk_strings(item)
    elif isinstance(value, list):
        for item in value:
            yield from walk_strings(item)


class WorkflowTests(unittest.TestCase):
    def setUp(self):
        self.ci = load_workflow("ci.yml")
        self.package = load_workflow("package.yml")

    def test_workflows_parse_without_duplicate_keys(self):
        self.assertEqual(self.ci["name"], "CI")
        self.assertEqual(self.package["name"], "Package (manual)")

    def test_ci_keeps_push_and_pr_triggers_and_minimal_permissions(self):
        on = workflow_on(self.ci)
        self.assertIn("push", on)
        self.assertEqual(on["push"]["branches"], ["main"])
        self.assertIn("pull_request", on)
        self.assertEqual(self.ci["permissions"], {"contents": "read"})

    def test_ci_runs_real_format_clippy_and_tests_on_all_native_platforms(self):
        check = self.ci["jobs"]["check"]
        self.assertEqual(check["strategy"]["fail-fast"], False)
        self.assertEqual(
            check["strategy"]["matrix"]["os"],
            ["ubuntu-latest", "macos-latest", "windows-latest"],
        )
        runs = job_runs(check)
        self.assertIn("cargo fmt --all -- --check", runs)
        self.assertIn(
            "cargo clippy --workspace --all-targets --locked -- -D warnings", runs
        )
        self.assertIn("cargo test --workspace --locked --no-fail-fast", runs)
        self.assertTrue(
            any("scripts/ci/smoke.py --binary target/debug/dingo --suite all" in run for run in runs)
        )

    def test_ci_desktop_checks_are_locked_and_cross_platform(self):
        desktop = self.ci["jobs"]["desktop"]
        self.assertEqual(
            desktop["strategy"]["matrix"]["os"],
            ["ubuntu-latest", "macos-latest", "windows-latest"],
        )
        runs = job_runs(desktop)
        self.assertIn("cargo fmt --manifest-path desktop/Cargo.toml -- --check", runs)
        self.assertIn(
            "cargo clippy --manifest-path desktop/Cargo.toml --all-targets --locked -- -D warnings",
            runs,
        )
        self.assertIn("cargo check --manifest-path desktop/Cargo.toml --locked", runs)
        self.assertIn("cargo test --manifest-path desktop/Cargo.toml --locked", runs)
        linux_steps = [
            step
            for step in job_steps(desktop)
            if "Ubuntu" not in str(step.get("name", ""))
            and "Linux" in str(step.get("name", ""))
        ]
        self.assertTrue(linux_steps, "desktop job must install Linux Tauri dependencies")
        joined = " ".join(walk_strings(linux_steps))
        self.assertIn("libwebkit2gtk-4.1-dev", joined)

    def test_ci_runs_web_ux_regression_and_static_checks(self):
        web = self.ci["jobs"]["web-ux"]
        runs = job_runs(web)
        self.assertTrue(any("scripts/ci/check_web_ui.py" in run for run in runs))
        self.assertTrue(
            any("crates/dingo-cli/tests/workspace.py" in run for run in runs)
        )
        joined = " ".join(walk_strings(web))
        self.assertIn("playwright install --with-deps ${{ matrix.engine }}", joined)
        engines = {(one["os"], one["engine"]) for one in web["strategy"]["matrix"]["include"]}
        self.assertLessEqual({("macos-latest", "webkit"), ("ubuntu-latest", "webkit")}, engines)
        self.assertIn("chromium", {engine for _, engine in engines})

    def test_ci_has_no_secrets_and_runs_helper_tests(self):
        joined = " ".join(walk_strings(self.ci))
        self.assertNotIn("secrets.", joined)
        runs = job_runs(self.ci["jobs"]["ci-config"])
        self.assertTrue(any("scripts/ci/test_ci_helpers.py" in run for run in runs))

    def test_package_is_manual_only_and_cannot_publish(self):
        on = workflow_on(self.package)
        self.assertEqual(set(on.keys()), {"workflow_dispatch"})
        self.assertEqual(self.package["permissions"], {"contents": "read"})
        joined = " ".join(walk_strings(self.package)).lower()
        for forbidden in (
            "gh release",
            "tauri-action",
            "softprops/action-gh-release",
            "upload-release-asset",
            "cargo publish",
            "npm publish",
            "docker push",
            "deploy",
            "contents: write",
        ):
            self.assertNotIn(forbidden, joined, forbidden)

    def test_package_builds_all_required_formats_from_desktop(self):
        package = self.package["jobs"]["package"]
        entries = package["strategy"]["matrix"]["include"]
        platforms = {entry["platform"] for entry in entries}
        self.assertEqual(platforms, {"macos", "linux", "windows"})
        # A newer system would build packages that Ubuntu 22.04 and Debian 12 cannot start.
        systems = {entry["platform"]: entry["os"] for entry in entries}
        self.assertEqual(systems["linux"], "ubuntu-22.04")
        tauri_steps = [
            step
            for step in job_steps(package)
            if step.get("working-directory") == "desktop"
            and str(step.get("run", "")).strip().startswith("cargo tauri build")
        ]
        runs = [" ".join(str(step["run"]).split()) for step in tauri_steps]
        self.assertIn("cargo tauri build --bundles app,dmg", runs)
        self.assertIn("cargo tauri build --bundles deb,appimage", runs)
        self.assertIn("cargo tauri build --bundles nsis", runs)
        joined = " ".join(job_runs(package))
        for kind in ("--kind dmg", "--kind nsis", "--kind deb", "--kind appimage"):
            self.assertIn(kind, joined)
        self.assertIn("scripts/ci/package_artifacts.py archive-cli", joined)
        self.assertIn("scripts/ci/smoke.py", joined)
        self.assertIn("--package-root", joined)

    def test_windows_app_ships_and_checks_its_helpers(self):
        config = json.loads((ROOT / "desktop/tauri.windows.conf.json").read_text(encoding="utf-8"))
        shipped = config["bundle"]["externalBin"]
        package = self.package["jobs"]["package"]
        cached = " ".join(str(step.get("with", {}).get("workspaces", "")) for step in job_steps(package))
        for binary, folder in (("dictation-tinyasr", "tinyasr-helper"), ("meeting-capture", "meeting-capture-win")):
            self.assertIn(f"binaries/{binary}", shipped)
            self.assertIn(f"desktop/{folder} -> desktop/{folder}/target", cached)
        probe = "scripts/ci/probe_meeting_capture.py"
        self.assertIn(probe, " ".join(job_runs(package)))
        self.assertIn(probe, " ".join(job_runs(self.ci["jobs"]["desktop"])))

    def test_every_app_ships_dictation_and_its_license(self):
        def bundle(name):
            return json.loads((ROOT / "desktop" / name).read_text(encoding="utf-8"))["bundle"]

        for system in ("macos", "windows", "linux"):
            with self.subTest(system):
                # Tauri replaces a list of the shared file with the one of the system.
                merged = {**bundle("tauri.conf.json"), **bundle(f"tauri.{system}.conf.json")}
                self.assertIn("binaries/dictation-tinyasr", merged["externalBin"])
                self.assertIn("tinyasr-helper/LICENSE", merged["resources"])
        runs = " ".join(job_runs(self.package["jobs"]["package"]))
        self.assertEqual(runs.count("scripts/ci/probe_voice.py"), 3)
        # The .deb uses the GStreamer of the system, the AppImage brings its own.
        self.assertEqual(runs.count("scripts/ci/probe_microphone.py"), 2)
        linux = bundle("tauri.linux.conf.json")["linux"]
        self.assertIn("gstreamer1.0-plugins-good", linux["deb"]["depends"])
        self.assertTrue(linux["appimage"]["bundleMediaFramework"])

    def test_package_uploads_checksums_and_signing_summary(self):
        joined = " ".join(walk_strings(self.package))
        self.assertIn("scripts/ci/package_artifacts.py checksums", joined)
        self.assertIn("scripts/ci/package_artifacts.py verify", joined)
        self.assertIn("scripts/ci/package_artifacts.py signing-summary", joined)
        uploads = [
            step
            for step in job_steps(self.package["jobs"]["package"])
            + job_steps(self.package["jobs"]["collect"])
            if str(step.get("uses", "")).startswith("actions/upload-artifact@")
        ]
        self.assertGreaterEqual(len(uploads), 2)
        self.assertTrue(all(step.get("with", {}).get("if-no-files-found") == "error" for step in uploads))
        collect = self.package["jobs"]["collect"]
        self.assertEqual(collect["needs"], "package")
        self.assertTrue(
            any("pattern" in step.get("with", {}) for step in job_steps(collect) if "uses" in step),
            "collect job must download per-platform artifacts",
        )

    def test_package_signing_secrets_are_gated_and_fail_closed(self):
        allowed = {
            "APPLE_CERTIFICATE",
            "APPLE_CERTIFICATE_PASSWORD",
            "APPLE_SIGNING_IDENTITY",
            "APPLE_ID",
            "APPLE_PASSWORD",
            "APPLE_TEAM_ID",
            "WINDOWS_CERTIFICATE",
            "WINDOWS_CERTIFICATE_PASSWORD",
        }
        package_steps = job_steps(self.package["jobs"]["package"])
        for step in package_steps:
            env = step.get("env", {})
            for key, value in env.items():
                if "secrets." in str(value):
                    self.assertIn(key, allowed)
                    condition = str(step.get("if", ""))
                    self.assertTrue(
                        "sign_macos" in condition or "sign_windows" in condition,
                        f"secret {key} used without signed-build gate",
                    )
        all_joined = " ".join(walk_strings(self.package))
        for secret_name in allowed:
            self.assertIn(f"secrets.{secret_name}", all_joined)
        self.assertIn("require-signing --platform macos", all_joined)
        self.assertIn("require-signing --platform windows", all_joined)
        self.assertIn("codesign --verify", all_joined)
        self.assertIn("xcrun stapler validate", all_joined)
        self.assertIn("spctl --assess", all_joined)
        self.assertIn("Get-AuthenticodeSignature", all_joined)
        self.assertIn("Refusing to continue", (CI_DIR / "package_artifacts.py").read_text())
        unsigned_mac = [
            step
            for step in package_steps
            if "Build unsigned desktop bundle (macOS)" == step.get("name")
        ]
        self.assertEqual(len(unsigned_mac), 1)
        self.assertNotIn("secrets.", str(unsigned_mac[0]))
        unsigned_win = [
            step
            for step in package_steps
            if "Build unsigned desktop bundle (Windows)" == step.get("name")
        ]
        self.assertEqual(len(unsigned_win), 1)
        self.assertNotIn("secrets.", str(unsigned_win[0]))

    def test_windows_signed_build_uses_generated_config_and_secret_checks(self):
        steps = job_steps(self.package["jobs"]["package"])
        signed = [step for step in steps if step.get("name") == "Build signed desktop bundle (Windows)"]
        self.assertEqual(len(signed), 1)
        self.assertIn("--config", signed[0]["run"])
        self.assertIn("TAURI_SIGNING_CONFIG", signed[0]["run"])
        mac_signed = [step for step in steps if step.get("name") == "Build signed and notarized desktop bundle (macOS)"]
        self.assertEqual(len(mac_signed), 1)
        env = mac_signed[0].get("env", {})
        for key in (
            "APPLE_CERTIFICATE",
            "APPLE_CERTIFICATE_PASSWORD",
            "APPLE_SIGNING_IDENTITY",
            "APPLE_ID",
            "APPLE_PASSWORD",
            "APPLE_TEAM_ID",
        ):
            self.assertIn(key, env)


class PackageHelperTests(unittest.TestCase):
    def test_names_and_validation(self):
        self.assertEqual(pa.normalize_arch("arm64"), "arm64")
        self.assertEqual(pa.normalize_arch("aarch64"), "arm64")
        self.assertEqual(pa.normalize_arch("x86_64"), "x64")
        self.assertEqual(
            pa.desktop_artifact_name("dmg", "0.1.0", "macos", "arm64", False),
            "dingo-desktop-0.1.0-macos-arm64-unsigned.dmg",
        )
        self.assertEqual(
            pa.desktop_artifact_name("nsis", "0.1.0", "windows", "x64", True, "rc1"),
            "dingo-desktop-0.1.0-rc1-windows-x64-signed.exe",
        )
        self.assertEqual(
            pa.cli_archive_name("0.1.0", "linux", "x64"),
            "dingo-cli-0.1.0-linux-x64-unsigned.tar.gz",
        )
        with self.assertRaises(pa.HelperError):
            pa.validate_label("../bad")
        with self.assertRaises(pa.HelperError):
            pa.validate_version("1.0/../../bad")

    def test_cli_archive_tar_gz_and_zip(self):
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            binary = root / "dingo"
            binary.write_bytes(b"binary-bytes")
            out = root / "dist"
            tar_path = pa.archive_cli(binary, out, "0.1.0", "linux", "x64")
            self.assertEqual(tar_path.name, "dingo-cli-0.1.0-linux-x64-unsigned.tar.gz")
            with tarfile.open(tar_path, "r:gz") as archive:
                members = archive.getmembers()
                self.assertEqual([member.name for member in members], ["dingo"])
                self.assertEqual(members[0].mode & 0o777, 0o755)
                self.assertEqual(archive.extractfile(members[0]).read(), b"binary-bytes")
            zip_path = pa.archive_cli(binary, out, "0.1.0", "windows", "x64")
            self.assertEqual(zip_path.name, "dingo-cli-0.1.0-windows-x64-unsigned.zip")
            with zipfile.ZipFile(zip_path) as archive:
                self.assertEqual(archive.namelist(), ["dingo.exe"])
                self.assertEqual(archive.read("dingo.exe"), b"binary-bytes")
            again = pa.archive_cli(binary, out, "0.1.0", "linux", "x64")
            self.assertEqual(pa.file_sha256(tar_path), pa.file_sha256(again))

    def test_collect_bundle_kinds_and_rejects_ambiguity(self):
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            sources = {
                "dmg": ("bundle/dmg/Dingo_0.1.0_aarch64.dmg", "dmg"),
                "nsis": ("bundle/nsis/Dingo_0.1.0_x64-setup.exe", "nsis"),
                "deb": ("bundle/deb/dingo_0.1.0_amd64.deb", "deb"),
                "appimage": ("bundle/appimage/Dingo_0.1.0_amd64.AppImage", "appimage"),
            }
            platforms = {"dmg": "macos", "nsis": "windows", "deb": "linux", "appimage": "linux"}
            arches = {"dmg": "arm64", "nsis": "x64", "deb": "x64", "appimage": "x64"}
            for kind, (rel, payload) in sources.items():
                target = root / rel
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(payload.encode())
                collected = pa.collect_bundle(
                    kind,
                    root / "bundle",
                    root / "dist",
                    "0.1.0",
                    platforms[kind],
                    arches[kind],
                    True,
                )
                self.assertEqual(
                    collected.name,
                    pa.desktop_artifact_name(
                        kind, "0.1.0", platforms[kind], arches[kind], True
                    ),
                )
                self.assertEqual(collected.read_text(), payload)
            extra = root / "bundle" / "deb" / "other.deb"
            extra.write_bytes(b"x")
            with self.assertRaises(pa.HelperError):
                pa.collect_bundle(
                    "deb", root / "bundle", root / "dist", "0.1.0", "linux", "x64", False
                )
            with self.assertRaises(pa.HelperError):
                pa.collect_bundle(
                    "dmg",
                    root / "missing",
                    root / "dist",
                    "0.1.0",
                    "macos",
                    "arm64",
                    False,
                )
            (root / "bundle" / "dmg" / "second.dmg").write_bytes(b"x")
            with self.assertRaises(pa.HelperError):
                pa.collect_bundle(
                    "dmg", root / "bundle", root / "dist", "0.1.0", "macos", "arm64", False
                )

    def test_checksums_roundtrip_and_tamper_detection(self):
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            (root / "sub").mkdir()
            (root / "a.txt").write_text("alpha")
            (root / "sub" / "b.bin").write_bytes(b"beta")
            output = root / "SHA256SUMS.txt"
            entries = pa.compute_checksums(root, output)
            self.assertEqual([name for name, _ in entries], ["a.txt", "sub/b.bin"])
            self.assertEqual(pa.verify_checksums(output), 2)
            manifest = output.read_text()
            self.assertIn("  a.txt\n", manifest)
            self.assertIn("  sub/b.bin\n", manifest)
            (root / "sub" / "b.bin").write_bytes(b"tampered")
            with self.assertRaises(pa.HelperError):
                pa.verify_checksums(output)
            bad = root / "bad.txt"
            bad.write_text("0" * 64 + "  ../escape\n")
            with self.assertRaises(pa.HelperError):
                pa.verify_checksums(bad)

    def test_metadata_and_signing_summary_are_explicit(self):
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            unsigned = pa.build_metadata(
                "macos", "arm64", "0.1.0", "", False, False, []
            )
            pa.write_json(root / "BUILD-METADATA-macos.json", unsigned)
            signed = pa.build_metadata(
                "windows", "x64", "0.1.0", "", True, True, []
            )
            pa.write_json(root / "BUILD-METADATA-windows.json", signed)
            linux = pa.build_metadata(
                "linux", "x64", "0.1.0", "", False, False, []
            )
            pa.write_json(root / "BUILD-METADATA-linux.json", linux)
            summary = pa.signing_summary(root)
            self.assertIn("platform: macos\n  arch: arm64\n  desktop artifacts: UNSIGNED", summary)
            self.assertIn("desktop artifacts: SIGNED (signature/notarization verified)", summary)
            self.assertIn("Linux deb/AppImage: UNSIGNED on every run.", summary)
            self.assertIn("CLI archives: UNSIGNED on every run.", summary)
            self.assertIn("must not be described as signed", summary)
            with self.assertRaises(pa.HelperError):
                pa.build_metadata("macos", "arm64", "0.1.0", "", False, True, [])
            with self.assertRaises(pa.HelperError):
                pa.build_metadata("macos", "arm64", "0.1.0", "", True, False, [])

    def test_signing_env_validation_fails_closed(self):
        good_cert = base64.b64encode(b"fake-p12-bytes").decode()
        mac_env = {
            "APPLE_CERTIFICATE": good_cert,
            "APPLE_CERTIFICATE_PASSWORD": "secret",
            "APPLE_SIGNING_IDENTITY": "Developer ID Application: Example",
            "APPLE_ID": "ci@example.com",
            "APPLE_PASSWORD": "app-specific-password",
            "APPLE_TEAM_ID": "TEAMID1234",
        }
        self.assertEqual(pa.validate_signing_env("macos", mac_env), [])
        missing = dict(mac_env)
        missing["APPLE_TEAM_ID"] = ""
        self.assertEqual(len(pa.validate_signing_env("macos", missing)), 1)
        bad_cert = dict(mac_env)
        bad_cert["APPLE_CERTIFICATE"] = "not base64 !!!"
        errors = pa.validate_signing_env("macos", bad_cert)
        self.assertTrue(any("APPLE_CERTIFICATE" in error for error in errors))
        placeholder = dict(mac_env)
        placeholder["APPLE_PASSWORD"] = "<your-password>"
        self.assertEqual(len(pa.validate_signing_env("macos", placeholder)), 1)
        win_env = {
            "WINDOWS_CERTIFICATE": base64.b64encode(b"pfx").decode(),
            "WINDOWS_CERTIFICATE_PASSWORD": "secret",
        }
        self.assertEqual(pa.validate_signing_env("windows", win_env), [])
        self.assertEqual(len(pa.validate_signing_env("windows", {})), 2)

    def test_prepare_command_writes_github_outputs(self):
        with tempfile.TemporaryDirectory() as raw:
            output = Path(raw) / "github-output"
            code = pa.main(
                [
                    "prepare",
                    "--config",
                    str(ROOT / "desktop" / "tauri.conf.json"),
                    "--platform",
                    "macos",
                    "--arch",
                    "arm64",
                    "--label",
                    "rc1",
                    "--sign-macos",
                    "true",
                    "--output",
                    str(output),
                ]
            )
            self.assertEqual(code, 0)
            values = dict(
                line.split("=", 1) for line in output.read_text().splitlines()
            )
            version = json.loads((ROOT / "desktop" / "tauri.conf.json").read_text())["version"]
            self.assertEqual(values["version"], version)
            self.assertEqual(values["platform"], "macos")
            self.assertEqual(values["arch"], "arm64")
            self.assertEqual(values["desktop_signed"], "true")
            self.assertEqual(
                values["cli_archive"],
                f"dingo-cli-{version}-rc1-macos-arm64-unsigned.tar.gz",
            )
            unsigned_output = Path(raw) / "unsigned"
            self.assertEqual(
                pa.main(
                    [
                        "prepare",
                        "--config",
                        str(ROOT / "desktop" / "tauri.conf.json"),
                        "--platform",
                        "linux",
                        "--arch",
                        "x64",
                        "--sign-macos",
                        "true",
                        "--sign-windows",
                        "true",
                        "--output",
                        str(unsigned_output),
                    ]
                ),
                0,
            )
            unsigned_values = dict(
                line.split("=", 1) for line in unsigned_output.read_text().splitlines()
            )
            self.assertEqual(unsigned_values["desktop_signed"], "false")


class SmokeHelperTests(unittest.TestCase):
    def test_clean_env_drops_dingo_bin_and_network_update_source(self):
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            bin_dir = root / "bin"
            env = smoke.clean_env(root, path_value=bin_dir)
            upper = {key.upper(): value for key, value in env.items()}
            self.assertNotIn("DINGO_BIN", upper)
            self.assertEqual(upper["PATH"], str(bin_dir))
            self.assertEqual(upper["DINGO_HOME"], str(root))
            self.assertTrue(upper["DINGO_UPDATE_URL"].startswith("http://127.0.0.1:9/"))

    def test_find_sidecars(self):
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            if sys.platform == "win32":
                sidecar = root / "Dingo.exe"
                sidecar.write_bytes(b"x")
                found = smoke.find_sidecars(root)
                self.assertTrue(found and found[0].name.lower() == "dingo.exe")
            else:
                sidecar = root / "Dingo.app" / "Contents" / "MacOS" / "dingo"
                sidecar.parent.mkdir(parents=True)
                sidecar.write_bytes(b"x")
                (sidecar.parent / "DingoHost").write_bytes(b"host")
                found = smoke.find_sidecars(root)
                self.assertEqual(found, [sidecar])

    def test_package_without_a_working_meeting_recorder_fails(self):
        with tempfile.TemporaryDirectory() as raw, mock.patch.object(smoke.sys, "platform", "darwin"):
            sidecar = Path(raw).resolve() / smoke.binary_name()
            helper = sidecar.with_name("meeting-capture" + (".exe" if smoke.os.name == "nt" else ""))
            with self.assertRaisesRegex(smoke.SmokeFailure, "not packaged"):
                smoke.check_meeting_recorder(sidecar)
            helper.write_bytes(b"")
            helper.chmod(0o755)
            # An empty file is the placeholder of a debug build.
            with self.assertRaises(smoke.SmokeFailure):
                smoke.check_meeting_recorder(sidecar)

    def test_meeting_recorder_probe_accepts_no_device_but_not_a_wrong_recording(self):
        second = recorder.BYTES_PER_SECOND
        none, good = (recorder.NO_DEVICE, 0), (0, recorder.SECONDS * second)
        self.assertEqual(recorder.problems(5, 4, {"mic": none, "system": none}), [])
        self.assertEqual(recorder.problems(0, 4, {"mic": (6, 0), "system": good}), [])
        for check, bad, recordings in (
            (0, 0, {"mic": good}),
            (1, 4, {"mic": none}),
            (5, 4, {"mic": good}),
            (0, 4, {"mic": (0, second // 2)}),
            (0, 4, {"mic": (3, 0)}),
        ):
            self.assertTrue(recorder.problems(check, bad, recordings), (check, bad, recordings))

    def test_microphone_probe_accepts_only_its_own_tone(self):
        good = {"peak": 0.5, "tone": 441.0, "webrtc": False}
        self.assertEqual(microphone.problems(good), [])
        for said in (None, {"error": "TypeError"}, {**good, "peak": 0.0}, {**good, "tone": 220.0}, {**good, "webrtc": True}):
            self.assertTrue(microphone.problems(said), said)

    def test_parse_suites_and_missing_binary(self):
        self.assertEqual(smoke.parse_suites("all"), smoke.ALL_SUITES)
        self.assertEqual(smoke.parse_suites("cli, daemon"), ["cli", "daemon"])
        with self.assertRaises(smoke.SmokeFailure):
            smoke.parse_suites("bogus")
        with self.assertRaises(smoke.SmokeFailure):
            smoke.binary_path("/definitely/not/a/real/dingo")


class WebUiStaticTests(unittest.TestCase):
    def test_embedded_web_ui_passes_static_checks(self):
        self.assertEqual(
            check_web_ui.check_html(ROOT / "crates/dingo-cli/src/web/index.html"),
            [],
        )

    def test_static_check_rejects_inner_html(self):
        with tempfile.TemporaryDirectory() as raw:
            html = Path(raw) / "index.html"
            html.write_text('<title>Dingo</title><script>node.innerHTML = "x";</script>')
            errors = check_web_ui.check_html(html)
            self.assertTrue(any("innerHTML" in error for error in errors))


if __name__ == "__main__":
    unittest.main(verbosity=2)
