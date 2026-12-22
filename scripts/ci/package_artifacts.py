#!/usr/bin/env python3
"""CI helpers for packaging Dingo artifacts without publishing them.

The packaging workflow is manually triggered. This module only uses the Python
standard library so it runs unchanged on macOS, Linux and native Windows.
"""

from __future__ import annotations

import argparse
import base64
import fnmatch
import gzip
import hashlib
import io
import json
import os
import platform
import re
import shutil
import sys
import tarfile
import tempfile
import zipfile
from pathlib import Path

LABEL_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,31}$")
VERSION_RE = re.compile(r"^[0-9A-Za-z][0-9A-Za-z.+_-]{0,63}$")
KIND_EXT = {
    "dmg": "dmg",
    "nsis": "exe",
    "deb": "deb",
    "appimage": "AppImage",
}
SIGNING_ENV = {
    "macos": [
        "APPLE_CERTIFICATE",
        "APPLE_CERTIFICATE_PASSWORD",
        "APPLE_SIGNING_IDENTITY",
        "APPLE_ID",
        "APPLE_PASSWORD",
        "APPLE_TEAM_ID",
    ],
    "windows": [
        "WINDOWS_CERTIFICATE",
        "WINDOWS_CERTIFICATE_PASSWORD",
    ],
}
CERT_VARS = {"APPLE_CERTIFICATE", "WINDOWS_CERTIFICATE"}
PLACEHOLDERS = {
    "",
    "changeme",
    "change-me",
    "none",
    "null",
    "placeholder",
    "replace-me",
    "todo",
}


class HelperError(Exception):
    pass


def host_platform() -> str:
    if sys.platform == "darwin":
        return "macos"
    if sys.platform.startswith("linux"):
        return "linux"
    if sys.platform == "win32":
        return "windows"
    raise HelperError(f"unsupported host platform: {sys.platform}")


def normalize_arch(machine: str | None = None) -> str:
    raw = (machine or platform.machine() or "").strip().lower()
    mapping = {
        "arm64": "arm64",
        "aarch64": "arm64",
        "aarch64_be": "arm64",
        "x86_64": "x64",
        "amd64": "x64",
        "x64": "x64",
    }
    if raw in mapping:
        return mapping[raw]
    cleaned = re.sub(r"[^a-z0-9]+", "", raw)
    if not cleaned:
        raise HelperError("cannot determine host CPU architecture")
    return cleaned


def validate_label(label: str) -> str:
    label = (label or "").strip()
    if label and not LABEL_RE.fullmatch(label):
        raise HelperError(
            "artifact_label must match [A-Za-z0-9][A-Za-z0-9._-]{0,31}"
        )
    return label


def validate_version(version: str) -> str:
    version = (version or "").strip()
    if not VERSION_RE.fullmatch(version):
        raise HelperError(f"invalid version string: {version!r}")
    return version


def artifact_tag(version: str, label: str = "") -> str:
    version = validate_version(version)
    label = validate_label(label)
    return f"{version}-{label}" if label else version


def desktop_artifact_name(
    kind: str,
    version: str,
    platform_name: str,
    arch: str,
    signed: bool,
    label: str = "",
) -> str:
    if kind not in KIND_EXT:
        raise HelperError(f"unsupported bundle kind: {kind}")
    if platform_name not in {"macos", "linux", "windows"}:
        raise HelperError(f"unsupported platform: {platform_name}")
    tag = artifact_tag(version, label)
    state = "signed" if signed else "unsigned"
    return (
        f"dingo-desktop-{tag}-{platform_name}-{arch}-{state}.{KIND_EXT[kind]}"
    )


def cli_archive_name(version: str, platform_name: str, arch: str, label: str = "") -> str:
    if platform_name not in {"macos", "linux", "windows"}:
        raise HelperError(f"unsupported platform: {platform_name}")
    tag = artifact_tag(version, label)
    suffix = "zip" if platform_name == "windows" else "tar.gz"
    # CLI archives are never signed by this pipeline; the name makes that explicit.
    return f"dingo-cli-{tag}-{platform_name}-{arch}-unsigned.{suffix}"


def read_version(config_path: Path) -> str:
    try:
        data = json.loads(config_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise HelperError(f"cannot read {config_path}: {exc}") from exc
    return validate_version(str(data.get("version", "")))


def write_github_outputs(path: Path, outputs: dict[str, str]) -> None:
    lines = []
    for key, value in outputs.items():
        if "\n" in value or "\r" in value:
            raise HelperError(f"output {key} contains a newline")
        lines.append(f"{key}={value}")
    with path.open("a", encoding="utf-8", newline="\n") as handle:
        handle.write("\n".join(lines) + "\n")


def file_sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def write_deterministic_tar_gz(source: Path, destination: Path, arcname: str) -> None:
    destination.parent.mkdir(parents=True, exist_ok=True)
    data = source.read_bytes()
    with tempfile.NamedTemporaryFile(
        dir=destination.parent, prefix=f".{destination.name}.", delete=False
    ) as raw:
        tmp_path = Path(raw.name)
    try:
        with tmp_path.open("wb") as raw_out:
            with gzip.GzipFile(filename="", mode="wb", fileobj=raw_out, mtime=0) as gz:
                with tarfile.open(fileobj=gz, mode="w") as tar:
                    info = tarfile.TarInfo(arcname)
                    info.size = len(data)
                    info.mode = 0o755
                    info.mtime = 0
                    info.uid = 0
                    info.gid = 0
                    info.uname = ""
                    info.gname = ""
                    tar.addfile(info, io.BytesIO(data))
        os.replace(tmp_path, destination)
    finally:
        tmp_path.unlink(missing_ok=True)


def write_deterministic_zip(source: Path, destination: Path, arcname: str) -> None:
    destination.parent.mkdir(parents=True, exist_ok=True)
    data = source.read_bytes()
    info = zipfile.ZipInfo(arcname, date_time=(1980, 1, 1, 0, 0, 0))
    info.compress_type = zipfile.ZIP_DEFLATED
    info.external_attr = (0o755 & 0xFFFF) << 16
    with zipfile.ZipFile(destination, "w", compression=zipfile.ZIP_DEFLATED) as archive:
        archive.writestr(info, data)


def archive_cli(
    binary: Path,
    out_dir: Path,
    version: str,
    platform_name: str,
    arch: str,
    label: str = "",
) -> Path:
    if not binary.is_file() and os.name == "nt" and binary.suffix.lower() != ".exe":
        candidate = binary.with_name(binary.name + ".exe")
        if candidate.is_file():
            binary = candidate
    if not binary.is_file():
        raise HelperError(f"CLI binary not found: {binary}")
    out_dir.mkdir(parents=True, exist_ok=True)
    name = cli_archive_name(version, platform_name, arch, label)
    destination = out_dir / name
    arcname = "dingo.exe" if platform_name == "windows" else "dingo"
    if platform_name == "windows":
        write_deterministic_zip(binary, destination, arcname)
    else:
        write_deterministic_tar_gz(binary, destination, arcname)
    return destination


def _candidate_bundles(kind: str, source: Path) -> list[Path]:
    if source.is_file():
        return [source]
    if not source.is_dir():
        raise HelperError(f"bundle source not found: {source}")
    files = [path for path in source.rglob("*") if path.is_file()]
    if kind == "dmg":
        return [path for path in files if path.suffix.lower() == ".dmg"]
    if kind == "deb":
        return [path for path in files if path.suffix.lower() == ".deb"]
    if kind == "appimage":
        return [
            path
            for path in files
            if path.suffix.lower() == ".appimage"
            and "tools" not in [p.lower() for p in path.relative_to(source).parts[:-1]]
        ]
    if kind == "nsis":
        matches = []
        for path in files:
            if path.suffix.lower() != ".exe":
                continue
            if "uninstall" in path.name.lower():
                continue
            if path.parent.name.lower() == "nsis" or "setup" in path.name.lower():
                matches.append(path)
        return matches
    raise HelperError(f"unsupported bundle kind: {kind}")


def collect_bundle(
    kind: str,
    source: Path,
    out_dir: Path,
    version: str,
    platform_name: str,
    arch: str,
    signed: bool,
    label: str = "",
) -> Path:
    matches = sorted(_candidate_bundles(kind, source))
    if not matches:
        raise HelperError(f"no {kind} bundle found under {source}")
    if len(matches) > 1:
        listed = ", ".join(str(path) for path in matches)
        raise HelperError(f"expected exactly one {kind} bundle, found: {listed}")
    out_dir.mkdir(parents=True, exist_ok=True)
    destination = out_dir / desktop_artifact_name(
        kind, version, platform_name, arch, signed, label
    )
    shutil.copy2(matches[0], destination)
    return destination


def compute_checksums(
    directory: Path,
    output: Path,
    excludes: list[str] | None = None,
) -> list[tuple[str, str]]:
    if not directory.is_dir():
        raise HelperError(f"checksum directory not found: {directory}")
    patterns = ["SHA256SUMS*"] + list(excludes or [])
    output_resolved = output.resolve()
    entries: list[tuple[str, str]] = []
    for path in directory.rglob("*"):
        if not path.is_file():
            continue
        if path.resolve() == output_resolved:
            continue
        if any(fnmatch.fnmatch(path.name, pattern) for pattern in patterns):
            continue
        rel = path.relative_to(directory).as_posix()
        entries.append((rel, file_sha256(path)))
    entries.sort(key=lambda item: item[0])
    if not entries:
        raise HelperError(f"no files to checksum in {directory}")
    output.parent.mkdir(parents=True, exist_ok=True)
    text = "".join(f"{digest}  {rel}\n" for rel, digest in entries)
    with tempfile.NamedTemporaryFile(
        dir=output.parent, prefix=f".{output.name}.", delete=False, mode="w",
        encoding="utf-8", newline="\n"
    ) as handle:
        handle.write(text)
        tmp_path = Path(handle.name)
    try:
        os.replace(tmp_path, output)
    finally:
        tmp_path.unlink(missing_ok=True)
    return entries


def verify_checksums(manifest: Path) -> int:
    if not manifest.is_file():
        raise HelperError(f"checksum manifest not found: {manifest}")
    base = manifest.parent
    errors: list[str] = []
    seen: set[str] = set()
    count = 0
    for lineno, raw in enumerate(
        manifest.read_text(encoding="utf-8").splitlines(), start=1
    ):
        if not raw.strip():
            continue
        match = re.fullmatch(r"([0-9a-f]{64})  (.+)", raw)
        if not match:
            errors.append(f"{manifest}:{lineno}: malformed checksum line")
            continue
        digest, rel = match.groups()
        if "\\" in rel or rel.startswith("/") or re.match(r"^[A-Za-z]:", rel):
            errors.append(f"{manifest}:{lineno}: unsafe manifest path {rel!r}")
            continue
        parts = rel.split("/")
        if any(part in {"", ".", ".."} for part in parts):
            errors.append(f"{manifest}:{lineno}: unsafe manifest path {rel!r}")
            continue
        if rel in seen:
            errors.append(f"{manifest}:{lineno}: duplicate entry for {rel}")
            continue
        seen.add(rel)
        target = base.joinpath(*parts)
        if not target.is_file():
            errors.append(f"{rel}: missing file")
            continue
        actual = file_sha256(target)
        if actual != digest:
            errors.append(f"{rel}: checksum mismatch (expected {digest}, got {actual})")
            continue
        count += 1
    if errors:
        raise HelperError("\n".join(errors))
    if count == 0:
        raise HelperError(f"{manifest} contains no checksum entries")
    return count


def build_metadata(
    platform_name: str,
    arch: str,
    version: str,
    label: str,
    desktop_signed: bool,
    signing_verified: bool,
    notes: list[str],
) -> dict:
    if signing_verified and not desktop_signed:
        raise HelperError("signing_verified cannot be true for an unsigned build")
    if desktop_signed and not signing_verified:
        raise HelperError("a signed build must have verified signatures before upload")
    auto_notes = [
        "CLI archives from this pipeline are always unsigned.",
    ]
    if platform_name == "linux":
        auto_notes.append("Linux deb/AppImage packages are never signed by this pipeline.")
    if not desktop_signed:
        auto_notes.append(
            "This is an unsigned build: no code signing or notarization was performed."
        )
    return {
        "platform": platform_name,
        "arch": arch,
        "version": validate_version(version),
        "label": validate_label(label),
        "desktop_signed": desktop_signed,
        "desktop_signing_verified": signing_verified,
        "cli_archive_signed": False,
        "notes": auto_notes + [note for note in notes if note],
    }


def write_json(path: Path, payload: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(payload, indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
        newline="\n",
    )


def signing_summary(directory: Path) -> str:
    if not directory.is_dir():
        raise HelperError(f"artifact directory not found: {directory}")
    manifests = sorted(directory.glob("BUILD-METADATA-*.json"))
    if not manifests:
        raise HelperError(f"no BUILD-METADATA-*.json files in {directory}")
    lines = [
        "Dingo package signing status",
        "============================",
        "Only desktop bundles explicitly marked SIGNED below were signed and verified.",
        "Artifacts marked UNSIGNED must not be described as signed.",
        "",
    ]
    for manifest in manifests:
        try:
            meta = json.loads(manifest.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as exc:
            raise HelperError(f"cannot read {manifest}: {exc}") from exc
        platform_name = meta.get("platform", manifest.stem)
        signed = bool(meta.get("desktop_signed"))
        verified = bool(meta.get("desktop_signing_verified"))
        if signed and not verified:
            raise HelperError(f"{manifest}: signed build has no verified signature")
        state = (
            "SIGNED (signature/notarization verified)"
            if signed and verified
            else "UNSIGNED (no code signing or notarization)"
        )
        lines.append(f"platform: {platform_name}")
        lines.append(f"  arch: {meta.get('arch', 'unknown')}")
        lines.append(f"  desktop artifacts: {state}")
        lines.append(f"  CLI archive: {'UNSIGNED' if not meta.get('cli_archive_signed') else 'SIGNED'}")
        for note in meta.get("notes", []):
            lines.append(f"  note: {note}")
        lines.append("")
    lines.extend(
        [
            "Linux deb/AppImage: UNSIGNED on every run.",
            "CLI archives: UNSIGNED on every run.",
            "SHA256SUMS files verify integrity only; they are not signatures.",
        ]
    )
    return "\n".join(lines) + "\n"


def is_placeholder_secret(value: str) -> bool:
    stripped = value.strip()
    lowered = stripped.lower()
    if lowered in PLACEHOLDERS:
        return True
    if stripped.startswith("<") and stripped.endswith(">"):
        return True
    if lowered.startswith(("your_", "your-", "replace", "example")):
        return True
    return False


def validate_signing_env(platform_name: str, env: dict[str, str]) -> list[str]:
    if platform_name not in SIGNING_ENV:
        return [f"platform {platform_name} does not support signing in this workflow"]
    errors: list[str] = []
    for name in SIGNING_ENV[platform_name]:
        value = env.get(name, "")
        if is_placeholder_secret(value):
            errors.append(f"{name}: missing or placeholder value")
            continue
        if name in CERT_VARS:
            try:
                decoded = base64.b64decode(value.strip(), validate=True)
            except Exception:
                errors.append(f"{name}: not valid base64")
                continue
            if not decoded:
                errors.append(f"{name}: decodes to an empty certificate")
    return errors


def parse_bool(raw: str) -> bool:
    value = str(raw).strip().lower()
    if value in {"true", "1", "yes"}:
        return True
    if value in {"false", "0", "no"}:
        return False
    raise HelperError(f"invalid boolean value: {raw!r}")


def cmd_prepare(args: argparse.Namespace) -> int:
    version = read_version(Path(args.config))
    label = validate_label(args.label)
    platform_name = args.platform or host_platform()
    arch = normalize_arch(args.arch or None)
    desktop_signed = (
        platform_name == "macos" and parse_bool(args.sign_macos)
    ) or (platform_name == "windows" and parse_bool(args.sign_windows))
    outputs = {
        "version": version,
        "label": label,
        "platform": platform_name,
        "arch": arch,
        "cli_archive": cli_archive_name(version, platform_name, arch, label),
        "desktop_signed": "true" if desktop_signed else "false",
    }
    output_path = args.output or os.environ.get("GITHUB_OUTPUT", "")
    if output_path:
        write_github_outputs(Path(output_path), outputs)
    else:
        for key, value in outputs.items():
            print(f"{key}={value}")
    return 0


def cmd_archive_cli(args: argparse.Namespace) -> int:
    path = archive_cli(
        Path(args.binary),
        Path(args.out_dir),
        args.version,
        args.platform,
        args.arch,
        args.label,
    )
    print(path)
    return 0


def cmd_collect(args: argparse.Namespace) -> int:
    path = collect_bundle(
        args.kind,
        Path(args.src),
        Path(args.out_dir),
        args.version,
        args.platform,
        args.arch,
        parse_bool(args.signed),
        args.label,
    )
    print(path)
    return 0


def cmd_checksums(args: argparse.Namespace) -> int:
    entries = compute_checksums(
        Path(args.dir), Path(args.output), excludes=args.exclude
    )
    print(f"wrote {len(entries)} checksums to {args.output}")
    return 0


def cmd_verify(args: argparse.Namespace) -> int:
    count = verify_checksums(Path(args.manifest))
    print(f"verified {count} files from {args.manifest}")
    return 0


def cmd_metadata(args: argparse.Namespace) -> int:
    payload = build_metadata(
        args.platform,
        args.arch,
        args.version,
        args.label,
        parse_bool(args.signed),
        parse_bool(args.signing_verified),
        args.note or [],
    )
    write_json(Path(args.out), payload)
    print(args.out)
    return 0


def cmd_signing_summary(args: argparse.Namespace) -> int:
    text = signing_summary(Path(args.dir))
    output = Path(args.output)
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(text, encoding="utf-8", newline="\n")
    print(text, end="")
    return 0


def cmd_require_signing(args: argparse.Namespace) -> int:
    errors = validate_signing_env(args.platform, dict(os.environ))
    if errors:
        print(
            f"signing requested for {args.platform}, but required secrets are missing or invalid:",
            file=sys.stderr,
        )
        for error in errors:
            print(f"  - {error}", file=sys.stderr)
        print(
            "Refusing to continue: signed builds fail closed instead of producing unsigned output.",
            file=sys.stderr,
        )
        return 1
    print(f"signing secrets for {args.platform} are present")
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    prepare = sub.add_parser("prepare", help="print version/arch/naming values")
    prepare.add_argument("--config", default="desktop/tauri.conf.json")
    prepare.add_argument("--label", default="")
    prepare.add_argument("--platform", default="")
    prepare.add_argument("--arch", default="")
    prepare.add_argument("--sign-macos", choices=("true", "false"), default="false")
    prepare.add_argument("--sign-windows", choices=("true", "false"), default="false")
    prepare.add_argument("--output", default="", help="append KEY=VALUE lines here")
    prepare.set_defaults(func=cmd_prepare)

    archive = sub.add_parser("archive-cli", help="create the native CLI archive")
    archive.add_argument("--binary", required=True)
    archive.add_argument("--out-dir", required=True)
    archive.add_argument("--version", required=True)
    archive.add_argument("--platform", required=True)
    archive.add_argument("--arch", required=True)
    archive.add_argument("--label", default="")
    archive.set_defaults(func=cmd_archive_cli)

    collect = sub.add_parser("collect", help="copy one bundle output into dist/")
    collect.add_argument("--kind", required=True, choices=sorted(KIND_EXT))
    collect.add_argument("--src", required=True)
    collect.add_argument("--out-dir", required=True)
    collect.add_argument("--version", required=True)
    collect.add_argument("--platform", required=True)
    collect.add_argument("--arch", required=True)
    collect.add_argument("--label", default="")
    collect.add_argument("--signed", choices=("true", "false"), default="false")
    collect.set_defaults(func=cmd_collect)

    checksums = sub.add_parser("checksums", help="write a SHA-256 manifest")
    checksums.add_argument("--dir", required=True)
    checksums.add_argument("--output", required=True)
    checksums.add_argument("--exclude", action="append", default=[])
    checksums.set_defaults(func=cmd_checksums)

    verify = sub.add_parser("verify", help="verify a SHA-256 manifest")
    verify.add_argument("--manifest", required=True)
    verify.set_defaults(func=cmd_verify)

    metadata = sub.add_parser("metadata", help="write build metadata JSON")
    metadata.add_argument("--out", required=True)
    metadata.add_argument("--platform", required=True)
    metadata.add_argument("--arch", required=True)
    metadata.add_argument("--version", required=True)
    metadata.add_argument("--label", default="")
    metadata.add_argument("--signed", choices=("true", "false"), default="false")
    metadata.add_argument("--signing-verified", choices=("true", "false"), default="false")
    metadata.add_argument("--note", action="append", default=[])
    metadata.set_defaults(func=cmd_metadata)

    summary = sub.add_parser("signing-summary", help="write signing status report")
    summary.add_argument("--dir", required=True)
    summary.add_argument("--output", required=True)
    summary.set_defaults(func=cmd_signing_summary)

    require = sub.add_parser(
        "require-signing", help="fail closed when signing secrets are missing"
    )
    require.add_argument("--platform", required=True, choices=sorted(SIGNING_ENV))
    require.set_defaults(func=cmd_require_signing)

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        return int(args.func(args))
    except HelperError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
