#!/usr/bin/env python3
"""Assemble and audit a Windows preview archive in RUNNER_TEMP.

Pull requests upload only a path-free manifest. A later verified owner-tag workflow
may upload the single audited archive and manifest as one Actions artifact.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import shutil
import stat
import subprocess
import sys
import tomllib
import zipfile
from pathlib import Path, PurePosixPath, PureWindowsPath
from typing import Any
from urllib.parse import urlparse


LICENSE_PREFIXES = (
    "license",
    "licence",
    "copying",
    "copyright",
    "notice",
    "patent",
)
ALLOWED_ROOT_FILES = {
    "lassoink-capture-probe.exe",
    "README.md",
    "LICENSE",
    "THIRD_PARTY_NOTICES.md",
}
FORBIDDEN_SUFFIXES = {
    ".inkj",
    ".tsv",
    ".jsonl",
    ".safetensors",
    ".pt",
    ".pth",
    ".onnx",
}
EXPECTED_TARGET = "x86_64-pc-windows-msvc"
EXPECTED_TOOLCHAIN = "1.100.0"
EXPECTED_PROFILE = "release"
EXPECTED_RELEASE_TAGGER_NAME = "Itztli Herzchen"
EXPECTED_RELEASE_TAGGER_EMAIL = "166841132+Herzchens@users.noreply.github.com"
EXPECTED_RELEASE_SIGNING_FINGERPRINT = "SHA256:20kPITIYb5mzSR9B3stmLoprDRmEGCUFgN0m8BNrJSc"
RUST_STD_LICENSE_SOURCE_COMMIT = "0ef1bc386059596dada8fb65b50425aab2ea637a"
RUST_STD_LICENSE_GIT_BLOB_SHA1 = {
    "LICENSE-APACHE": "1b5ec8b78e237b5c3b3d812a7c0a6589d0f7161d",
    "LICENSE-MIT": "a2070c4be7acd5316f8d0357ca3c12419a2f3c62",
    "COPYRIGHT": "4dad74f234eaaaa3c311ca031216e16fc9c4e940",
}
RUST_STD_GENERATED_NOTICE_PATH = "share/doc/rust/COPYRIGHT-library.html"
CARGO_INVENTORY_SCOPE = (
    "locked x86_64-pc-windows-msvc workspace release build closure from target-filtered Cargo metadata over normal/build edges; dev-only edges excluded"
)
MAX_LICENSE_TEXT_BYTES = 1024 * 1024
MAX_RUST_STD_GENERATED_NOTICE_BYTES = 16 * 1024 * 1024
REQUIRED_PR_CI_JOBS = {
    "Verify M5/M6 benchmark harness and default tests on Windows x64",
    "Guarded Windows and provider subprocess tests",
    "Test stdlib Raster worker protocol helpers",
    "Guarded SenOCR CPU compatibility and M4 Raster worker E2E",
    "Production DOCX/PDF export and renderer verification",
    "Hosted synthetic project storage capacity and recovery proof",
    "Verify production HTML file URL preview in Edge",
    "Build and audit experimental Windows preview package",
}
REQUIRED_MAIN_CI_JOBS = {
    "Verify M5/M6 benchmark harness and default tests on Windows x64",
    "Guarded Windows and provider subprocess tests",
    "Test stdlib Raster worker protocol helpers",
}
RELEASE_EVIDENCE_FIELDS = {
    "schema_version",
    "tag_name",
    "tag_object_sha",
    "tag_signature_verified",
    "tag_verification_reason",
    "tag_signing_key_fingerprint",
    "tagger_name",
    "tagger_email",
    "target_commit",
    "current_main_commit",
    "merged_pr_number",
    "merged_pr_merge_commit_sha",
    "merged_pr_head_sha",
    "pull_request_ci_run_id",
    "pull_request_ci_conclusion",
    "pull_request_successful_jobs",
    "main_ci_run_id",
    "main_ci_conclusion",
    "main_successful_jobs",
}
TEXT_LICENSE_SUFFIXES = {
    "",
    ".txt",
    ".text",
    ".md",
    ".rst",
    ".adoc",
    ".html",
    ".htm",
    ".xml",
    ".lesser",
    ".license",
    ".mpl",
    ".ofl",
    ".bsd",
    ".gpl",
    ".lgpl",
    ".mit",
    ".apache",
    ".unicode",
}


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def is_bounded_utf8_text(path: Path, maximum_bytes: int = MAX_LICENSE_TEXT_BYTES) -> bool:
    try:
        if path.stat().st_size > maximum_bytes:
            return False
        content = path.read_bytes()
        if b"\x00" in content:
            return False
        content.decode("utf-8-sig")
        return True
    except (OSError, UnicodeDecodeError):
        return False


def has_text_license_suffix(path: Path) -> bool:
    suffix = path.suffix.casefold()
    return suffix in TEXT_LICENSE_SUFFIXES or re.fullmatch(r"\.\d+", suffix) is not None


def is_cargo_license_notice(path: Path) -> bool:
    return path.name.casefold().startswith(LICENSE_PREFIXES) and has_text_license_suffix(path)


def validate_release_evidence(path: Path, source_commit: str) -> dict[str, Any]:
    evidence = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(evidence, dict) or set(evidence) != RELEASE_EVIDENCE_FIELDS:
        raise ValueError("Signed-tag CI evidence does not match the explicit release-manifest schema.")
    if type(evidence.get("schema_version")) is not int or evidence["schema_version"] != 1:
        raise ValueError("Signed-tag CI evidence schema is unsupported.")
    if (
        not isinstance(evidence.get("tag_name"), str)
        or re.fullmatch(r"lassoink-windows-preview-v\d+\.\d+\.\d+(?:-[A-Za-z0-9.-]+)?", evidence["tag_name"]) is None
    ):
        raise ValueError("Release evidence lacks the required preview tag name.")
    if any(
        not isinstance(evidence.get(field), str)
        or re.fullmatch(r"[0-9a-f]{40}", evidence[field]) is None
        for field in ("tag_object_sha", "merged_pr_merge_commit_sha", "merged_pr_head_sha")
    ):
        raise ValueError("Release evidence contains an invalid signed-tag or PR commit SHA.")
    if evidence.get("target_commit") != source_commit or evidence.get("current_main_commit") != source_commit:
        raise ValueError("The signed tag and current main must identify the exact packaged source commit.")
    if (
        evidence.get("merged_pr_merge_commit_sha") != source_commit
        or evidence.get("merged_pr_head_sha") != source_commit
    ):
        raise ValueError("The merged preview-package PR head and merge commit must equal the exact packaged commit.")
    if (
        evidence.get("tag_signature_verified") is not True
        or evidence.get("tag_verification_reason") != "valid"
        or evidence.get("tagger_name") != EXPECTED_RELEASE_TAGGER_NAME
        or evidence.get("tagger_email") != EXPECTED_RELEASE_TAGGER_EMAIL
        or evidence.get("tag_signing_key_fingerprint") != EXPECTED_RELEASE_SIGNING_FINGERPRINT
    ):
        raise ValueError("The release tag lacks the approved owner's GitHub-verified signature identity.")
    for field in ("merged_pr_number", "pull_request_ci_run_id", "main_ci_run_id"):
        if type(evidence.get(field)) is not int or evidence[field] <= 0:
            raise ValueError("Release evidence has an invalid PR or CI run ID.")
    if evidence.get("pull_request_ci_conclusion") != "success" or evidence.get("main_ci_conclusion") != "success":
        raise ValueError("The exact merged PR and main CI runs must both be green.")
    for field, required_jobs in (
        ("pull_request_successful_jobs", REQUIRED_PR_CI_JOBS),
        ("main_successful_jobs", REQUIRED_MAIN_CI_JOBS),
    ):
        jobs = evidence.get(field)
        if (
            not isinstance(jobs, list)
            or any(not isinstance(job, str) for job in jobs)
            or len(jobs) != len(required_jobs)
            or set(jobs) != required_jobs
        ):
            raise ValueError("Release evidence does not cover every required exact-head Windows CI job.")
    return evidence


def checked_path(path: Path, parent: Path) -> Path:
    if path.is_symlink():
        raise ValueError("A package input must not be a symbolic link.")
    resolved = path.resolve(strict=True)
    if not resolved.is_relative_to(parent.resolve(strict=True)):
        raise ValueError("A package input resolves outside its approved root.")
    if resolved.is_symlink() or not resolved.is_file():
        raise ValueError("A package input must be a regular file.")
    return resolved


def checked_directory(path: Path, parent: Path) -> Path:
    if path.is_symlink():
        raise ValueError("A package input directory must not be a symbolic link.")
    resolved = path.resolve(strict=True)
    if not resolved.is_relative_to(parent.resolve(strict=True)) or not resolved.is_dir():
        raise ValueError("A package input directory must remain inside its approved root.")
    return resolved


def copy_file(source: Path, destination: Path, package_root: Path) -> dict[str, Any]:
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source, destination)
    return {
        "path": destination.relative_to(package_root).as_posix(),
        "bytes": destination.stat().st_size,
        "sha256": sha256_file(destination),
    }


def package_id_suffix(package_id: str) -> str:
    return hashlib.sha256(package_id.encode("utf-8")).hexdigest()[:12]


def source_license_candidates(
    package: dict[str, Any],
) -> tuple[Path, list[tuple[Path, bool]]]:
    manifest = Path(str(package.get("manifest_path", "")))
    if not manifest.is_file():
        return Path(), []
    package_root = manifest.parent.resolve()
    candidates: dict[str, tuple[Path, bool]] = {}
    explicit = package.get("license_file")
    if isinstance(explicit, str) and explicit:
        candidate = Path(explicit)
        if not candidate.is_absolute():
            candidate = package_root / candidate
        if candidate.is_file() and not candidate.is_symlink():
            resolved = candidate.resolve()
            if resolved.is_relative_to(package_root):
                candidates[str(resolved)] = (resolved, True)

    try:
        for child in package_root.iterdir():
            lowered = child.name.casefold()
            if (
                child.is_file()
                and not child.is_symlink()
                and lowered.startswith(LICENSE_PREFIXES)
            ):
                resolved = child.resolve()
                candidates.setdefault(str(resolved), (resolved, False))
    except OSError:
        return package_root, []
    ordered = sorted(
        candidates.values(),
        key=lambda candidate: (
            candidate[0].relative_to(package_root).as_posix().casefold(),
            candidate[0].relative_to(package_root).as_posix(),
        ),
    )
    return package_root, ordered


def locked_checksums(repo_root: Path) -> dict[tuple[str, str, str | None], str]:
    lock = tomllib.loads((repo_root / "Cargo.lock").read_text(encoding="utf-8"))
    checksums: dict[tuple[str, str, str | None], str] = {}
    for item in lock.get("package", []):
        key = (str(item.get("name", "")), str(item.get("version", "")), item.get("source"))
        checksum = item.get("checksum")
        if isinstance(checksum, str):
            checksums[key] = checksum
    return checksums


def safe_config_relative_path(value: Any) -> PurePosixPath:
    if not isinstance(value, str) or not value or "\\" in value:
        raise ValueError("A pinned license source path must be a nonempty POSIX-relative path.")
    relative = PurePosixPath(value)
    if relative.is_absolute() or any(part in {"", ".", ".."} for part in relative.parts):
        raise ValueError("A pinned license source path escapes its declared source root.")
    return relative


def load_cargo_license_source_config(path: Path) -> tuple[dict[tuple[str, str], dict[str, Any]], dict[tuple[str, str], dict[str, Any]]]:
    document = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(document, dict) or set(document) != {"schema_version", "preapproved_notices", "packages"}:
        raise ValueError("The pinned Cargo license source map does not match its explicit schema.")
    if type(document.get("schema_version")) is not int or document["schema_version"] != 1:
        raise ValueError("The pinned Cargo license source map schema is unsupported.")
    packages = document.get("packages")
    preapproved = document.get("preapproved_notices")
    if not isinstance(packages, list) or not isinstance(preapproved, list):
        raise ValueError("The pinned Cargo license source lists are malformed.")

    def index_entries(entries: list[Any], entry_kind: str) -> dict[tuple[str, str], dict[str, Any]]:
        indexed: dict[tuple[str, str], dict[str, Any]] = {}
        for entry in entries:
            if not isinstance(entry, dict):
                raise ValueError(f"A {entry_kind} Cargo license source entry is malformed.")
            name = entry.get("name")
            version = entry.get("version")
            expression = entry.get("license_expression")
            checksum = entry.get("cargo_lock_checksum")
            if (
                not isinstance(name, str)
                or re.fullmatch(r"[A-Za-z0-9_.-]+", name) is None
                or not isinstance(version, str)
                or re.fullmatch(r"[A-Za-z0-9_.+-]+", version) is None
                or not isinstance(expression, str)
                or not expression
                or not isinstance(checksum, str)
                or re.fullmatch(r"[0-9a-f]{64}", checksum) is None
            ):
                raise ValueError(f"A {entry_kind} Cargo license source identity is invalid.")
            key = (name, version)
            if key in indexed:
                raise ValueError(f"The Cargo license source map repeats {name} {version}.")
            indexed[key] = entry
        return indexed

    mapped_packages = index_entries(packages, "upstream")
    preapproved_notices = index_entries(preapproved, "preapproved")
    if set(mapped_packages) & set(preapproved_notices):
        raise ValueError("A Cargo package cannot have both upstream and preapproved notice mappings.")

    for entry in mapped_packages.values():
        repository_slug = entry.get("source_repository_slug")
        published_repository_url = entry.get("published_repository_url")
        repository_note = entry.get("repository_identity_note")
        commit = entry.get("commit")
        cargo_manifest_path = safe_config_relative_path(entry.get("cargo_manifest_path"))
        path_in_vcs = entry.get("path_in_vcs")
        license_files = entry.get("license_files")
        published_repository = urlparse(published_repository_url if isinstance(published_repository_url, str) else "")
        published_repository_slug = "/".join(part for part in published_repository.path.split("/") if part)
        if (
            not isinstance(repository_slug, str)
            or re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repository_slug) is None
            or not isinstance(published_repository_url, str)
            or published_repository.scheme != "https"
            or published_repository.netloc.casefold() != "github.com"
            or re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", published_repository_slug) is None
            or not isinstance(commit, str)
            or re.fullmatch(r"[0-9a-f]{40}", commit) is None
            or not isinstance(path_in_vcs, str)
            or not isinstance(license_files, list)
            or not license_files
            or not isinstance(entry.get("cargo_manifest_git_blob_sha1"), str)
            or re.fullmatch(r"[0-9a-f]{40}", entry["cargo_manifest_git_blob_sha1"]) is None
        ):
            raise ValueError("An upstream Cargo license source lacks exact published/source repository, commit, manifest, or path evidence.")
        if published_repository_slug.casefold() != repository_slug.casefold():
            expected_note = (
                f"GitHub API resolves {published_repository_slug} to the canonical full name {repository_slug}."
            )
            if repository_note != expected_note:
                raise ValueError("A redirected published repository lacks exact canonical identity evidence.")
        elif repository_note is not None:
            raise ValueError("A repository identity note is present without a published URL redirect.")
        expected_manifest_path = f"{path_in_vcs}/Cargo.toml" if path_in_vcs else "Cargo.toml"
        if cargo_manifest_path.as_posix() != expected_manifest_path:
            raise ValueError("An upstream Cargo manifest path does not match its crate path within the repository.")
        entry["_validated_cargo_manifest_path"] = cargo_manifest_path.as_posix()
        license_source_paths: set[str] = set()
        for license_file in license_files:
            if not isinstance(license_file, dict):
                raise ValueError("An upstream Cargo license file entry is malformed.")
            license_source_path = safe_config_relative_path(license_file.get("repository_relative_path"))
            if license_source_path.as_posix().casefold() in license_source_paths:
                raise ValueError("An upstream Cargo license source repeats a repository path.")
            license_source_paths.add(license_source_path.as_posix().casefold())
            if not isinstance(license_file.get("git_blob_sha1"), str) or re.fullmatch(
                r"[0-9a-f]{40}", license_file["git_blob_sha1"]
            ) is None:
                raise ValueError("An upstream Cargo license file lacks its exact Git blob identity.")

    for entry in preapproved_notices.values():
        safe_config_relative_path(entry.get("local_source_path"))
        published_repository_url = entry.get("published_repository_url")
        published_repository = urlparse(published_repository_url if isinstance(published_repository_url, str) else "")
        published_repository_slug = "/".join(part for part in published_repository.path.split("/") if part)
        if (
            not isinstance(published_repository_url, str)
            or published_repository.scheme != "https"
            or published_repository.netloc.casefold() != "github.com"
            or re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", published_repository_slug) is None
        ):
            raise ValueError("A preapproved Cargo notice lacks its exact published repository URL.")
        upstream_license_path = entry.get("upstream_license_relative_path")
        selected_license_path = entry.get("selected_license_relative_path")
        if (upstream_license_path is None) == (selected_license_path is None):
            raise ValueError("A preapproved Cargo notice must identify either its upstream or selected license path.")
        if upstream_license_path is not None:
            safe_config_relative_path(upstream_license_path)
        if selected_license_path is not None:
            safe_config_relative_path(selected_license_path)
        locator = entry.get("source_locator")
        selected_expression = entry.get("selected_license_expression")
        source_commit = entry.get("source_commit")
        if not isinstance(locator, str) or not locator.startswith("https://"):
            raise ValueError("A preapproved Cargo notice lacks its existing first-party locator.")
        if selected_expression is not None and (
            not isinstance(selected_expression, str)
            or selected_expression not in re.findall(r"[A-Za-z0-9.+-]+", entry["license_expression"])
        ):
            raise ValueError("A preapproved selected license is not an option in the declared expression.")
        if source_commit is not None and (
            not isinstance(source_commit, str)
            or re.fullmatch(r"[0-9a-f]{40}", source_commit) is None
        ):
            raise ValueError("A preapproved Cargo notice source commit is invalid.")
        if "source_path_in_vcs" in entry and entry["source_path_in_vcs"] is not None and not isinstance(
            entry["source_path_in_vcs"], str
        ):
            raise ValueError("A preapproved Cargo notice VCS path is invalid.")
        attribution_path = entry.get("attribution_notice_path")
        attribution_heading = entry.get("attribution_section_heading")
        attribution_phrases = entry.get("attribution_required_phrases")
        if (attribution_path is None) != (attribution_heading is None):
            raise ValueError("A preapproved attribution notice lacks its exact section heading or path.")
        if attribution_path is not None:
            safe_config_relative_path(attribution_path)
            if not isinstance(attribution_heading, str) or not attribution_heading.startswith("## "):
                raise ValueError("A preapproved attribution notice section heading is invalid.")
            if not isinstance(attribution_phrases, list) or not attribution_phrases or any(
                not isinstance(phrase, str) or not phrase for phrase in attribution_phrases
            ):
                raise ValueError("A preapproved attribution notice lacks its reviewed content markers.")
    return mapped_packages, preapproved_notices


def git_blob_sha1(path: Path) -> str:
    content = path.read_bytes()
    return hashlib.sha1(f"blob {len(content)}\0".encode("ascii") + content).hexdigest()


def verify_published_package_mapping(
    package: dict[str, Any],
    mapping: dict[str, Any],
    package_root_source: Path,
    cargo_home: Path,
    mapped_license_root: Path,
    checksum: str | None,
) -> dict[str, Any]:
    name = str(package.get("name", ""))
    version = str(package.get("version", ""))
    if checksum != mapping["cargo_lock_checksum"]:
        raise ValueError(f"Pinned Cargo.lock checksum differs for mapped package {name} {version}.")
    if (
        package.get("license") != mapping["license_expression"]
        or package.get("repository") != mapping["published_repository_url"]
    ):
        raise ValueError(f"Published Cargo metadata license or repository differs for mapped package {name} {version}.")
    if package.get("source") is None or not str(package["source"]).startswith("registry+"):
        raise ValueError(f"Mapped Cargo package {name} {version} is not the pinned registry package.")

    manifest = checked_path(Path(str(package.get("manifest_path", ""))), cargo_home)
    if manifest.parent.resolve(strict=True) != package_root_source.resolve(strict=True):
        raise ValueError(f"Cargo metadata package root differs for mapped package {name} {version}.")
    manifest_data = tomllib.loads(manifest.read_text(encoding="utf-8"))
    manifest_package = manifest_data.get("package")
    if not isinstance(manifest_package, dict) or (
        manifest_package.get("name") != name
        or manifest_package.get("version") != version
        or manifest_package.get("license") != mapping["license_expression"]
        or manifest_package.get("repository") != mapping["published_repository_url"]
    ):
        raise ValueError(f"Published Cargo.toml identity, license, or repository differs from the pinned map for {name} {version}.")

    vcs_path = checked_path(package_root_source / ".cargo_vcs_info.json", cargo_home)
    vcs_info = json.loads(vcs_path.read_text(encoding="utf-8"))
    git_info = vcs_info.get("git")
    published_dirty = git_info.get("dirty", False) if isinstance(git_info, dict) else None
    if (
        not isinstance(git_info, dict)
        or git_info.get("sha1") != mapping["commit"]
        or published_dirty is not False
        or vcs_info.get("path_in_vcs") != mapping["path_in_vcs"]
    ):
        raise ValueError(f"Published crate VCS provenance differs for mapped package {name} {version}.")

    mapped_package_root = checked_directory(
        mapped_license_root / f"{name}-{version}",
        mapped_license_root,
    )
    upstream_manifest = checked_path(mapped_package_root / "Cargo.toml", mapped_license_root)
    if git_blob_sha1(upstream_manifest) != mapping["cargo_manifest_git_blob_sha1"]:
        raise ValueError(f"Pinned upstream Cargo.toml Git blob differs for {name} {version}.")
    upstream_manifest_data = tomllib.loads(upstream_manifest.read_text(encoding="utf-8"))
    upstream_package = upstream_manifest_data.get("package")
    if not isinstance(upstream_package, dict) or (
        upstream_package.get("name") != name
        or upstream_package.get("version") != version
        or upstream_package.get("license") != mapping["license_expression"]
        or upstream_package.get("repository") != mapping["published_repository_url"]
    ):
        raise ValueError(f"Pinned upstream Cargo.toml identity, license, or repository differs for {name} {version}.")

    return {
        "source_repository": f"https://github.com/{mapping['source_repository_slug']}",
        "source_repository_slug": mapping["source_repository_slug"],
        "published_repository_url": mapping["published_repository_url"],
        "repository_identity_note": mapping.get("repository_identity_note"),
        "commit": mapping["commit"],
        "path_in_vcs": mapping["path_in_vcs"],
        "published_cargo_vcs_info": {
            "git_commit": git_info["sha1"],
            "path_in_vcs": vcs_info["path_in_vcs"],
            "dirty": published_dirty,
            "dirty_field_present": "dirty" in git_info,
            "sha256": sha256_file(vcs_path),
        },
        "cargo_manifest_path": mapping["cargo_manifest_path"],
        "cargo_manifest_git_blob_sha1": mapping["cargo_manifest_git_blob_sha1"],
        "license_expression": mapping["license_expression"],
        "cargo_lock_checksum": checksum,
    }


def verify_preapproved_package_mapping(
    package: dict[str, Any],
    mapping: dict[str, Any],
    cargo_home: Path,
    checksum: str | None,
) -> dict[str, Any]:
    name = str(package.get("name", ""))
    version = str(package.get("version", ""))
    if checksum != mapping["cargo_lock_checksum"]:
        raise ValueError(f"Previously reviewed Cargo.lock checksum differs for {name} {version}.")
    if (
        package.get("license") != mapping["license_expression"]
        or package.get("repository") != mapping["published_repository_url"]
    ):
        raise ValueError(f"Previously reviewed Cargo license expression or repository differs for {name} {version}.")
    if package.get("source") is None or not str(package["source"]).startswith("registry+"):
        raise ValueError(f"Previously reviewed source mapping is not a registry package for {name} {version}.")

    manifest = checked_path(Path(str(package.get("manifest_path", ""))), cargo_home)
    manifest_data = tomllib.loads(manifest.read_text(encoding="utf-8"))
    manifest_package = manifest_data.get("package")
    if not isinstance(manifest_package, dict) or (
        manifest_package.get("name") != name
        or manifest_package.get("version") != version
        or manifest_package.get("license") != mapping["license_expression"]
        or manifest_package.get("repository") != mapping["published_repository_url"]
    ):
        raise ValueError(f"Previously reviewed published Cargo.toml differs for {name} {version}.")

    package_root = manifest.parent.resolve(strict=True)
    vcs_path = checked_path(package_root / ".cargo_vcs_info.json", cargo_home)
    vcs_info = json.loads(vcs_path.read_text(encoding="utf-8"))
    git_info = vcs_info.get("git")
    dirty = git_info.get("dirty", False) if isinstance(git_info, dict) else None
    if (
        not isinstance(git_info, dict)
        or git_info.get("sha1") != mapping["source_commit"]
        or dirty is not False
        or ("source_path_in_vcs" in mapping and vcs_info.get("path_in_vcs") != mapping["source_path_in_vcs"])
    ):
        raise ValueError(f"Previously reviewed published VCS provenance differs for {name} {version}.")
    return {
        "published_repository_url": mapping["published_repository_url"],
        "source_locator": mapping["source_locator"],
        "published_cargo_vcs_info": {
            "git_commit": git_info["sha1"],
            "path_in_vcs": vcs_info.get("path_in_vcs"),
            "dirty": dirty,
            "dirty_field_present": "dirty" in git_info,
            "sha256": sha256_file(vcs_path),
        },
    }


def add_mapped_upstream_license_files(
    mapping: dict[str, Any],
    mapped_license_root: Path,
    license_dir: Path,
    package_root: Path,
    package_source: dict[str, Any],
) -> tuple[list[dict[str, Any]], set[str]]:
    mapped_package_root = checked_directory(
        mapped_license_root / f"{mapping['name']}-{mapping['version']}",
        mapped_license_root,
    )
    copied_files: list[dict[str, Any]] = []
    destinations: set[str] = set()
    for source_record in mapping["license_files"]:
        repository_relative = safe_config_relative_path(source_record["repository_relative_path"])
        source = checked_path(mapped_package_root.joinpath(*repository_relative.parts), mapped_package_root)
        if not has_text_license_suffix(source) or not is_bounded_utf8_text(source):
            raise ValueError(f"Pinned upstream license text is not bounded UTF-8 for {mapping['name']} {mapping['version']}.")
        observed_blob_sha1 = git_blob_sha1(source)
        if observed_blob_sha1 != source_record["git_blob_sha1"]:
            raise ValueError(f"Pinned upstream license Git blob differs for {mapping['name']} {mapping['version']}.")
        relative_destination = Path("upstream") / Path(*repository_relative.parts)
        if relative_destination.as_posix().casefold() in destinations:
            raise ValueError(f"Pinned upstream license destination collides for {mapping['name']} {mapping['version']}.")
        destinations.add(relative_destination.as_posix().casefold())
        copied = copy_file(source, license_dir / relative_destination, package_root)
        copied.update(
            {
                "repository_relative_path": repository_relative.as_posix(),
                "candidate_kind": "verified-published-upstream-license",
                "source_repository": package_source["source_repository"],
                "source_repository_slug": package_source["source_repository_slug"],
                "published_repository_url": package_source["published_repository_url"],
                "source_commit": package_source["commit"],
                "source_path_in_vcs": package_source["path_in_vcs"],
                "source_git_blob_sha1": observed_blob_sha1,
                "source_file_url": f"{package_source['source_repository']}/blob/{package_source['commit']}/{repository_relative.as_posix()}",
            }
        )
        copied_files.append(copied)
    return copied_files, destinations


def add_preapproved_notice_files(
    mapping: dict[str, Any],
    repo_root: Path,
    license_dir: Path,
    package_root: Path,
    package_source: dict[str, Any],
) -> tuple[list[dict[str, Any]], set[str]]:
    source_relative = safe_config_relative_path(mapping["local_source_path"])
    source = checked_path(repo_root.joinpath(*source_relative.parts), repo_root)
    if not is_bounded_utf8_text(source):
        raise ValueError(f"Preapproved source notice is not bounded UTF-8 for {mapping['name']} {mapping['version']}.")
    upstream_license_path = mapping.get("upstream_license_relative_path")
    selected_license_path = mapping.get("selected_license_relative_path")
    relative_notice_path = safe_config_relative_path(
        upstream_license_path if upstream_license_path is not None else selected_license_path
    )
    relative_destination = Path("preapproved") / Path(*relative_notice_path.parts)
    copied = copy_file(source, license_dir / relative_destination, package_root)
    copied.update(
        {
            "source_relative_path": source_relative.as_posix(),
            "candidate_kind": "previously-reviewed-project-notice",
            "source_locator": mapping["source_locator"],
            "source_commit": mapping["source_commit"],
            "published_repository_url": package_source["published_repository_url"],
            "published_cargo_vcs_info": package_source["published_cargo_vcs_info"],
            "selected_license_expression": mapping.get("selected_license_expression"),
        }
    )
    if upstream_license_path is not None:
        copied["upstream_license_repository_relative_path"] = relative_notice_path.as_posix()
    else:
        copied["selected_license_repository_relative_path"] = relative_notice_path.as_posix()

    attribution_notice_path = mapping.get("attribution_notice_path")
    if attribution_notice_path is not None:
        attribution_path = safe_config_relative_path(attribution_notice_path)
        attribution_source = checked_path(repo_root.joinpath(*attribution_path.parts), repo_root)
        if not is_bounded_utf8_text(attribution_source):
            raise ValueError(f"Preapproved attribution notice is not bounded UTF-8 for {mapping['name']} {mapping['version']}.")
        attribution_text = attribution_source.read_text(encoding="utf-8")
        attribution_lines = attribution_text.splitlines()
        heading = mapping["attribution_section_heading"]
        heading_indices = [index for index, line in enumerate(attribution_lines) if line == heading]
        if len(heading_indices) != 1:
            raise ValueError(f"Preapproved attribution section heading is missing or duplicated for {mapping['name']} {mapping['version']}.")
        heading_index = heading_indices[0]
        section_end = next(
            (index for index in range(heading_index + 1, len(attribution_lines)) if attribution_lines[index].startswith("## ")),
            len(attribution_lines),
        )
        section_text = "\n".join(attribution_lines[heading_index:section_end])
        if any(phrase not in section_text for phrase in mapping["attribution_required_phrases"]):
            raise ValueError(f"Preapproved attribution section lacks its reviewed markers for {mapping['name']} {mapping['version']}.")
        packaged_attribution_path = checked_path(package_root / attribution_path, package_root)
        attribution_sha256 = sha256_file(attribution_source)
        if sha256_file(packaged_attribution_path) != attribution_sha256:
            raise ValueError(f"Packaged attribution notice differs for {mapping['name']} {mapping['version']}.")
        copied["attribution_notice"] = {
            "path": attribution_path.as_posix(),
            "sha256": attribution_sha256,
            "section_heading": heading,
            "section_line_start": heading_index + 1,
            "section_line_end": section_end,
        }
    return [copied], {relative_destination.as_posix().casefold()}


def release_build_package_ids(metadata: dict[str, Any], resolved: dict[str, Any]) -> list[str]:
    workspace_members = metadata.get("workspace_members")
    nodes = resolved.get("nodes")
    if not isinstance(workspace_members, list) or not workspace_members:
        raise ValueError("Locked Cargo metadata lacks workspace build roots.")
    if not isinstance(nodes, list):
        raise ValueError("Locked Cargo metadata lacks resolved package nodes.")
    nodes_by_id = {str(node.get("id", "")): node for node in nodes if isinstance(node, dict)}
    pending = [str(package_id) for package_id in workspace_members]
    included: set[str] = set()

    while pending:
        package_id = pending.pop()
        if package_id in included:
            continue
        node = nodes_by_id.get(package_id)
        if node is None:
            raise ValueError("A workspace build dependency is absent from the locked target graph.")
        included.add(package_id)
        dependencies = node.get("deps", [])
        if not isinstance(dependencies, list):
            raise ValueError("A resolved Cargo package has an invalid dependency edge list.")
        for dependency in dependencies:
            if not isinstance(dependency, dict):
                raise ValueError("A resolved Cargo dependency edge is malformed.")
            dep_kinds = dependency.get("dep_kinds")
            if not isinstance(dep_kinds, list) or not dep_kinds:
                raise ValueError("A resolved Cargo dependency edge lacks dependency-kind evidence.")
            include_dependency = False
            for dep_kind in dep_kinds:
                if not isinstance(dep_kind, dict):
                    raise ValueError("A resolved Cargo dependency kind is malformed.")
                kind = dep_kind.get("kind")
                if kind is None or kind in {"normal", "build"}:
                    include_dependency = True
                elif kind != "dev":
                    raise ValueError("A resolved Cargo dependency kind is outside the audited build scope.")
            if include_dependency:
                dependency_id = dependency.get("pkg")
                if not isinstance(dependency_id, str) or not dependency_id:
                    raise ValueError("A resolved Cargo build edge lacks its package ID.")
                pending.append(dependency_id)

    return sorted(included)


def copy_static_inputs(repo_root: Path, package_root: Path) -> list[dict[str, Any]]:
    copied = []
    for relative in (
        "README.md",
        "LICENSE",
        "THIRD_PARTY_NOTICES.md",
        "docs/validation/CAP-01-06-CT430-owner-runbook.md",
        "assets/fonts/NotoSans-Regular.ttf",
        "assets/fonts/OFL.txt",
    ):
        source = checked_path(repo_root / relative, repo_root)
        copied.append(copy_file(source, package_root / relative, package_root))

    license_root = checked_directory(repo_root / "third_party_licenses", repo_root)
    for source in sorted(license_root.rglob("*")):
        if source.is_dir():
            continue
        source = checked_path(source, license_root)
        if source.suffix.casefold() != ".txt" or not is_bounded_utf8_text(source):
            raise ValueError("A checked-in third-party license notice is not bounded UTF-8 text.")
        copied.append(
            copy_file(
                source,
                package_root / "third_party_licenses" / source.relative_to(license_root),
                package_root,
            )
        )
    return copied


def add_cargo_license_material(
    metadata_path: Path,
    repo_root: Path,
    package_root: Path,
    cargo_home: Path,
    mapped_license_root: Path,
    license_source_config_path: Path,
) -> tuple[list[dict[str, Any]], list[dict[str, str]], set[str]]:
    metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
    resolved = metadata.get("resolve")
    if not isinstance(resolved, dict):
        raise ValueError("Locked target-filtered Cargo metadata lacks a resolved graph.")
    package_by_id = {
        str(package.get("id", "")): package for package in metadata.get("packages", [])
    }
    package_ids = release_build_package_ids(metadata, resolved)
    checksums = locked_checksums(repo_root)
    upstream_sources, preapproved_sources = load_cargo_license_source_config(license_source_config_path)
    inventory: list[dict[str, Any]] = []
    unresolved: list[dict[str, str]] = []
    allowed_cargo_license_paths: set[str] = set()

    for package_id in package_ids:
        package = package_by_id.get(package_id)
        if package is None:
            raise ValueError("A resolved target package lacks Cargo metadata.")
        name = str(package.get("name", ""))
        version = str(package.get("version", ""))
        license_expression = package.get("license")
        source = package.get("source")
        key = (name, version, source)
        checksum = checksums.get(key)
        package_root_source, candidates = source_license_candidates(package)
        safe_component = re.sub(r"[^A-Za-z0-9_.-]+", "_", name)
        license_dir = (
            package_root
            / "licenses"
            / "cargo"
            / f"{safe_component}-{version}-{package_id_suffix(package_id)}"
        )
        license_files = []
        valid_license_candidates = []
        destination_names = set()
        destination_collision = False
        upstream_source = None
        mapped_source = upstream_sources.get((name, version))
        preapproved_source = preapproved_sources.get((name, version))
        if mapped_source is not None:
            if package_root_source == Path() or not package_root_source.is_relative_to(cargo_home.resolve(strict=True)):
                raise ValueError(f"Mapped registry source for {name} {version} is outside the isolated Cargo home.")
            upstream_source = verify_published_package_mapping(
                package,
                mapped_source,
                package_root_source,
                cargo_home,
                mapped_license_root,
                checksum,
            )
            mapped_files, mapped_destinations = add_mapped_upstream_license_files(
                mapped_source,
                mapped_license_root,
                license_dir,
                package_root,
                upstream_source,
            )
            license_files.extend(mapped_files)
            destination_names.update(mapped_destinations)
            allowed_cargo_license_paths.update(item["path"] for item in mapped_files)
        elif preapproved_source is not None:
            preapproved_package_source = verify_preapproved_package_mapping(
                package,
                preapproved_source,
                cargo_home,
                checksum,
            )
            selected_files, selected_destinations = add_preapproved_notice_files(
                preapproved_source,
                repo_root,
                license_dir,
                package_root,
                preapproved_package_source,
            )
            license_files.extend(selected_files)
            destination_names.update(selected_destinations)
            allowed_cargo_license_paths.update(item["path"] for item in selected_files)
        elif package_root_source and candidates:
            for source_path, is_explicit in candidates:
                try:
                    source_path = checked_path(source_path, package_root_source)
                except (OSError, ValueError):
                    continue
                approved_name = (
                    has_text_license_suffix(source_path)
                    if is_explicit
                    else is_cargo_license_notice(source_path)
                )
                if not approved_name or not is_bounded_utf8_text(source_path):
                    unresolved.append(
                        {
                            "package": name,
                            "version": version,
                            "issue": "license-file-not-bounded-utf8-text",
                        }
                    )
                    continue
                source_relative_path = source_path.relative_to(package_root_source)
                relative_destination = (
                    Path("declared") if is_explicit else Path("inferred")
                ) / source_relative_path
                destination_name = relative_destination.as_posix().casefold()
                if destination_name in destination_names:
                    unresolved.append(
                        {
                            "package": name,
                            "version": version,
                            "issue": "license-file-destination-collision",
                        }
                    )
                    destination_collision = True
                    break
                destination_names.add(destination_name)
                valid_license_candidates.append(
                    (source_path, is_explicit, source_relative_path, relative_destination)
                )
        if not destination_collision:
            for source_path, is_explicit, source_relative_path, relative_destination in valid_license_candidates:
                copied = copy_file(source_path, license_dir / relative_destination, package_root)
                copied["source_relative_path"] = source_relative_path.as_posix()
                copied["candidate_kind"] = "declared-license-file" if is_explicit else "inferred-root-notice"
                license_files.append(copied)
                allowed_cargo_license_paths.add(copied["path"])
        if not isinstance(license_expression, str) or not license_expression:
            unresolved.append({"package": name, "version": version, "issue": "missing-license-expression"})
        if not license_files:
            unresolved.append({"package": name, "version": version, "issue": "missing-license-text"})
        if source is not None and checksum is None:
            unresolved.append({"package": name, "version": version, "issue": "missing-lock-checksum"})
        inventory_entry = {
            "name": name,
            "version": version,
            "source_kind": "workspace" if source is None else ("git" if str(source).startswith("git+") else "registry"),
            "license_expression": license_expression,
            "rust_version": package.get("rust_version"),
            "cargo_lock_checksum": checksum,
            "license_files": license_files,
        }
        if upstream_source is not None:
            inventory_entry["verified_upstream_source"] = upstream_source
        elif preapproved_source is not None:
            inventory_entry["previously_reviewed_notice"] = {
                "source_locator": preapproved_source["source_locator"],
                "source_commit": preapproved_source["source_commit"],
                "published_repository_url": preapproved_package_source["published_repository_url"],
                "published_cargo_vcs_info": preapproved_package_source["published_cargo_vcs_info"],
                "selected_license_expression": preapproved_source.get("selected_license_expression"),
                "license_text_path": license_files[0]["path"] if license_files else None,
                "license_text_sha256": license_files[0]["sha256"] if license_files else None,
                "attribution_notice": license_files[0].get("attribution_notice") if license_files else None,
            }
        inventory.append(inventory_entry)
    return inventory, unresolved, allowed_cargo_license_paths


def add_mpl_source_archives(
    packages: list[dict[str, Any]],
    cargo_home: Path,
    package_root: Path,
    cargo_lock_sha256: str,
) -> list[dict[str, Any]]:
    mpl_packages = [
        package
        for package in packages
        if isinstance(package.get("license_expression"), str)
        and re.search(
            r"(?<![A-Za-z0-9.+-])MPL-2\.0\+?(?![A-Za-z0-9.+-])",
            package["license_expression"],
        )
    ]
    if not mpl_packages:
        return []

    cargo_home = cargo_home.resolve(strict=True)
    cache_root = cargo_home / "registry" / "cache"
    if not cache_root.is_dir():
        raise ValueError("The isolated Cargo registry cache is missing required MPL source archives.")

    source_archives = []
    for package in mpl_packages:
        name = str(package["name"])
        version = str(package["version"])
        checksum = package.get("cargo_lock_checksum")
        if package.get("source_kind") != "registry" or not isinstance(checksum, str):
            raise ValueError("An MPL package lacks a verifiable registry Cargo.lock checksum.")
        archive_name = f"{name}-{version}.crate"
        candidates = sorted(
            (
                candidate
                for candidate in cache_root.rglob(archive_name)
                if candidate.is_file() and not candidate.is_symlink()
            ),
            key=lambda candidate: candidate.as_posix().casefold(),
        )
        verified = []
        for candidate in candidates:
            candidate = checked_path(candidate, cache_root)
            if sha256_file(candidate).casefold() == checksum.casefold():
                verified.append(candidate)
        if not verified:
            raise ValueError("The exact MPL .crate source is unavailable or fails its Cargo.lock checksum.")

        destination = package_root / "third_party_sources" / archive_name
        if destination.exists():
            raise ValueError("The compiled graph has colliding MPL source archive package names.")
        copied = copy_file(verified[0], destination, package_root)
        if copied["sha256"].casefold() != checksum.casefold():
            raise ValueError("The packaged MPL source archive does not match its Cargo.lock checksum.")
        source_archives.append(
            {
                "name": name,
                "version": version,
                "license_expression": package["license_expression"],
                "source_kind": package["source_kind"],
                "cargo_lock_checksum": checksum,
                "source_archive_sha256": copied["sha256"],
                "source_archive_bytes": copied["bytes"],
                "source_archive_path": copied["path"],
                "unpack_instruction": f"Unpack {copied['path']} as a gzip-compressed tar archive; this is the original published source archive.",
            }
        )

    instruction_lines = [
        "MPL-2.0 source archive notice",
        "",
        "Each listed .crate file is the unmodified source archive whose SHA-256 matches the corresponding Cargo.lock checksum.",
        f"Cargo.lock SHA-256: {cargo_lock_sha256}",
        "Unpack each archive as a gzip-compressed tar archive to obtain its original published source tree. The package-specific MPL-2.0 license text is under licenses/cargo/.",
        "",
    ]
    for item in source_archives:
        instruction_lines.append(
            f"- {item['name']} {item['version']}: third_party_sources/{item['name']}-{item['version']}.crate; Cargo.lock checksum {item['cargo_lock_checksum']}"
        )
    instruction_path = package_root / "third_party_sources" / "README.md"
    instruction_path.parent.mkdir(parents=True, exist_ok=True)
    instruction_path.write_text("\n".join(instruction_lines) + "\n", encoding="utf-8")
    return source_archives


def add_rust_std_generated_notice(
    rust_license_root: Path,
    package_root: Path,
    toolchain_id: str,
    rustc_commit_hash: str,
    expected_generated_notice_sha256: str,
) -> dict[str, Any]:
    if (
        toolchain_id != EXPECTED_TOOLCHAIN
        or rustc_commit_hash != RUST_STD_LICENSE_SOURCE_COMMIT
        or re.fullmatch(r"[0-9a-f]{64}", expected_generated_notice_sha256) is None
    ):
        raise ValueError("Rust standard-library generated notice does not match the pinned toolchain.")
    rust_license_root = rust_license_root.resolve(strict=True)
    library_notice_source = rust_license_root / "COPYRIGHT-library.html"
    if not library_notice_source.exists():
        raise ValueError("The pinned Rust distribution lacks COPYRIGHT-library.html.")
    library_notice_source = checked_path(library_notice_source, rust_license_root)
    if not is_bounded_utf8_text(library_notice_source, MAX_RUST_STD_GENERATED_NOTICE_BYTES):
        raise ValueError("The generated Rust standard-library copyright notice is not bounded UTF-8 text.")
    source_bytes = library_notice_source.read_bytes()
    source_sha256 = sha256_file(library_notice_source)
    if source_sha256 != expected_generated_notice_sha256:
        raise ValueError("The generated Rust standard-library notice differs from the pinned installed toolchain copy.")
    copied_notice = copy_file(
        library_notice_source,
        package_root / "licenses" / "rust-std" / "COPYRIGHT-library.html",
        package_root,
    )
    destination_notice = checked_path(package_root / copied_notice["path"], package_root)
    if destination_notice.read_bytes() != source_bytes or copied_notice["sha256"] != expected_generated_notice_sha256:
        raise ValueError("The generated Rust standard-library notice copy is not byte-exact.")
    copied_notice.update(
        {
            "source_relative_path": RUST_STD_GENERATED_NOTICE_PATH,
            "toolchain_release": toolchain_id,
            "rustc_commit_hash": rustc_commit_hash,
            "source_sha256": source_sha256,
            "source_bytes": len(source_bytes),
        }
    )
    return copied_notice


def add_rust_std_licenses(
    rust_license_root: Path,
    package_root: Path,
    source_commit: str,
    rustc_commit_hash: str,
    toolchain_id: str,
    expected_generated_notice_sha256: str,
) -> tuple[list[dict[str, Any]], dict[str, Any]]:
    if source_commit != RUST_STD_LICENSE_SOURCE_COMMIT or rustc_commit_hash != source_commit:
        raise ValueError("Rust standard-library notices do not match the pinned source commit.")
    rust_license_root = rust_license_root.resolve(strict=True)
    copied = []
    for name, expected_blob_sha1 in RUST_STD_LICENSE_GIT_BLOB_SHA1.items():
        candidate = rust_license_root / name
        if not candidate.exists():
            raise ValueError("Pinned Rust source license set lacks a required notice file.")
        source = checked_path(candidate, rust_license_root)
        if not is_bounded_utf8_text(source):
            raise ValueError("A Rust standard-library notice is not bounded UTF-8 text.")
        source_bytes = source.read_bytes()
        git_blob_header = f"blob {len(source_bytes)}\0".encode("ascii")
        source_git_blob_sha1 = hashlib.sha1(git_blob_header + source_bytes).hexdigest()
        if source_git_blob_sha1 != expected_blob_sha1:
            raise ValueError("A Rust standard-library notice differs from its pinned upstream source blob.")
        copied_file = copy_file(source, package_root / "licenses" / "rust-std" / name, package_root)
        copied_file.update(
            {
                "source_commit": source_commit,
                "source_git_blob_sha1": source_git_blob_sha1,
            }
        )
        copied.append(copied_file)
    generated_notice = add_rust_std_generated_notice(
        rust_license_root,
        package_root,
        toolchain_id,
        rustc_commit_hash,
        expected_generated_notice_sha256,
    )
    return copied, generated_notice


def parse_pe_imports(path: Path) -> list[str]:
    imports = set()
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        match = re.fullmatch(r"\s*([A-Za-z0-9_.+-]+\.dll)\s*", line, flags=re.IGNORECASE)
        if match:
            imports.add(match.group(1))
    if not imports:
        raise ValueError("The hosted PE dependency scan found no import names.")
    return sorted(imports, key=str.casefold)


def validate_package_allowlist(
    package_root: Path,
    allowed_mpl_archives: set[str],
    allowed_cargo_license_paths: set[str],
) -> list[Path]:
    files = sorted((path for path in package_root.rglob("*") if path.is_file()), key=lambda path: path.as_posix())
    if not files:
        raise ValueError("The staged preview package is empty.")
    for path in files:
        relative = path.relative_to(package_root)
        parts = relative.parts
        if path.is_symlink() or path.suffix.casefold() in FORBIDDEN_SUFFIXES:
            raise ValueError("The staged preview package contains an excluded data or link file.")
        if parts[0] in ALLOWED_ROOT_FILES and len(parts) == 1:
            continue
        if relative == Path("assets/fonts/NotoSans-Regular.ttf"):
            continue
        if relative == Path("assets/fonts/OFL.txt"):
            if not is_bounded_utf8_text(path):
                raise ValueError("The bundled Noto font notice is not bounded UTF-8 text.")
            continue
        if parts == ("docs", "validation", "CAP-01-06-CT430-owner-runbook.md"):
            continue
        if parts == ("third_party_sources", "README.md"):
            continue
        if (
            parts[0] == "third_party_sources"
            and len(parts) == 2
            and path.name in allowed_mpl_archives
            and path.suffix.casefold() == ".crate"
        ):
            continue
        if (
            parts[0] == "third_party_licenses"
            and path.suffix.casefold() == ".txt"
            and is_bounded_utf8_text(path)
        ):
            continue
        if (
            relative.as_posix() in allowed_cargo_license_paths
            and parts[0] == "licenses"
            and parts[1] == "cargo"
            and is_bounded_utf8_text(path)
        ):
            continue
        if (
            len(parts) == 3
            and parts[0] == "licenses"
            and parts[1] == "rust-std"
            and parts[2] in {"LICENSE-APACHE", "LICENSE-MIT", "COPYRIGHT"}
            and is_bounded_utf8_text(path)
        ):
            continue
        if (
            parts == ("licenses", "rust-std", "COPYRIGHT-library.html")
            and is_bounded_utf8_text(path, MAX_RUST_STD_GENERATED_NOTICE_BYTES)
        ):
            continue
        if parts[0] == "licenses" and len(parts) == 2 and parts[1] == "cargo-inventory.json":
            continue
        raise ValueError("The staged preview package contains a file outside its explicit allowlist.")
    return files


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo-root", required=True, type=Path)
    parser.add_argument("--runner-temp", required=True, type=Path)
    parser.add_argument("--cargo-home", required=True, type=Path)
    parser.add_argument("--metadata", required=True, type=Path)
    parser.add_argument("--executable", required=True, type=Path)
    parser.add_argument("--rust-license-root", required=True, type=Path)
    parser.add_argument("--rust-source-commit", required=True)
    parser.add_argument("--rustc-commit-hash", required=True)
    parser.add_argument("--rust-generated-notice-sha256", required=True)
    parser.add_argument("--mapped-license-root", required=True, type=Path)
    parser.add_argument("--license-source-config", required=True, type=Path)
    parser.add_argument("--pe-imports", required=True, type=Path)
    parser.add_argument("--binary-version-info", required=True, type=Path)
    parser.add_argument("--release-evidence", type=Path)
    parser.add_argument("--source-commit", required=True)
    parser.add_argument("--source-tree", required=True)
    parser.add_argument("--toolchain-id", required=True)
    parser.add_argument("--profile", required=True)
    parser.add_argument("--target", required=True)
    parser.add_argument("--rustc-version", required=True)
    parser.add_argument("--msvc-toolset-version", required=True)
    args = parser.parse_args()

    repo_root = args.repo_root.resolve(strict=True)
    runner_temp = args.runner_temp.resolve(strict=True)
    cargo_lock = checked_path(repo_root / "Cargo.lock", repo_root)
    cargo_lock_sha256 = sha256_file(cargo_lock)
    if args.toolchain_id != EXPECTED_TOOLCHAIN or args.profile != EXPECTED_PROFILE or args.target != EXPECTED_TARGET:
        raise ValueError("Preview package toolchain, profile, and target must match the pinned hosted build.")
    if re.fullmatch(r"14\.\d+\.\d+", args.msvc_toolset_version) is None:
        raise ValueError("The observed MSVC toolset version is not a versioned v14 toolset.")
    if args.rustc_commit_hash != args.rust_source_commit or args.rustc_commit_hash != RUST_STD_LICENSE_SOURCE_COMMIT:
        raise ValueError("The installed Rust compiler and standard-library notice source commit differ.")
    if not re.fullmatch(r"[0-9a-f]{40}", args.source_commit) or not re.fullmatch(r"[0-9a-f]{40}", args.source_tree):
        raise ValueError("Preview source commit and tree must be full lowercase Git object IDs.")
    output_root = checked_directory(
        runner_temp / "lassoink-windows-preview-package",
        runner_temp,
    )
    cargo_home = checked_directory(args.cargo_home, output_root)
    metadata_path = checked_path(args.metadata, output_root)
    executable_path = checked_path(args.executable, output_root)
    rust_license_root = checked_directory(args.rust_license_root, output_root)
    mapped_license_root = checked_directory(args.mapped_license_root, output_root)
    license_source_config_path = checked_path(args.license_source_config, repo_root)
    pe_import_path = checked_path(args.pe_imports, output_root)
    binary_version_path = checked_path(args.binary_version_info, output_root)
    release_evidence = None
    if args.release_evidence is not None:
        release_evidence_path = checked_path(args.release_evidence, output_root)
        release_evidence = validate_release_evidence(release_evidence_path, args.source_commit)
    package_root = output_root / "package"
    archive_path = output_root / "LassoInk-Windows-x64-Preview.zip"
    manifest_path = output_root / "windows-preview-package-manifest.json"
    if package_root.exists() or archive_path.exists() or manifest_path.exists():
        raise ValueError("Preview package outputs must use fresh runner-temporary paths.")
    package_root.mkdir(parents=True)

    copy_static_inputs(repo_root, package_root)
    copy_file(executable_path, package_root / "lassoink-capture-probe.exe", package_root)
    packages, unresolved, allowed_cargo_license_paths = add_cargo_license_material(
        metadata_path,
        repo_root,
        package_root,
        cargo_home,
        mapped_license_root,
        license_source_config_path,
    )
    mpl_source_archives = add_mpl_source_archives(
        packages,
        cargo_home,
        package_root,
        cargo_lock_sha256,
    )
    rust_std_files, rust_std_generated_library_notice = add_rust_std_licenses(
        rust_license_root,
        package_root,
        args.rust_source_commit,
        args.rustc_commit_hash,
        args.toolchain_id,
        args.rust_generated_notice_sha256,
    )
    runtime_imports = parse_pe_imports(pe_import_path)
    binary_version_info = binary_version_path.read_text(encoding="utf-8").strip()
    expected_banner_parts = (
        args.source_commit,
        "dirty false",
        f"profile {args.profile}",
        f"target {args.target}",
        args.rustc_version,
    )
    if not binary_version_info or any(part not in binary_version_info for part in expected_banner_parts):
        raise ValueError("The executable version banner does not match the exact source commit.")
    crt_related = [
        name for name in runtime_imports
        if name.casefold().startswith(("vcruntime", "msvcp", "ucrtbase", "msvcrt", "api-ms-win-crt-"))
    ]

    cargo_inventory = {
        "schema_version": 1,
        "scope": CARGO_INVENTORY_SCOPE,
        "cargo_lock_sha256": cargo_lock_sha256,
        "license_source_config_sha256": sha256_file(license_source_config_path),
        "toolchain_id": args.toolchain_id,
        "rustc_version": args.rustc_version,
        "rustc_commit_hash": args.rustc_commit_hash,
        "profile": args.profile,
        "target": args.target,
        "package_count": len(packages),
        "packages": packages,
        "mpl_source_archives": mpl_source_archives,
        "unresolved": unresolved,
        "missing_license_metadata_is_not_inferred": True,
    }
    inventory_path = package_root / "licenses" / "cargo-inventory.json"
    inventory_path.parent.mkdir(parents=True, exist_ok=True)
    inventory_path.write_text(json.dumps(cargo_inventory, indent=2, sort_keys=True) + "\n", encoding="utf-8")

    allowed_mpl_archives = {
        Path(str(item["source_archive_path"])).name for item in mpl_source_archives
    }
    staged_files = validate_package_allowlist(
        package_root,
        allowed_mpl_archives,
        allowed_cargo_license_paths,
    )
    with zipfile.ZipFile(archive_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as archive:
        for path in staged_files:
            archive.write(path, path.relative_to(package_root).as_posix())
    with zipfile.ZipFile(archive_path, "r") as archive:
        archive_names = sorted(archive.namelist())
        staged_names = sorted(path.relative_to(package_root).as_posix() for path in staged_files)
        if archive_names != staged_names or archive.testzip() is not None:
            raise ValueError("Preview archive members do not match the staged allowlist.")

    extracted_root = output_root / "extracted-preview"
    if extracted_root.exists():
        raise ValueError("The extracted preview smoke directory must be fresh.")
    extracted_root.mkdir()
    with zipfile.ZipFile(archive_path, "r") as archive:
        for member in archive.infolist():
            relative = PurePosixPath(member.filename)
            windows_relative = PureWindowsPath(member.filename)
            if (
                relative.is_absolute()
                or windows_relative.is_absolute()
                or windows_relative.drive
                or any(
                    part in {"", ".", ".."}
                    for part in (*relative.parts, *windows_relative.parts)
                )
            ):
                raise ValueError("The preview archive contains an unsafe extraction path.")
            unix_mode = member.external_attr >> 16
            if stat.S_ISLNK(unix_mode):
                raise ValueError("The preview archive contains a symbolic link.")
        archive.extractall(extracted_root)
    extracted_executable = extracted_root / "lassoink-capture-probe.exe"
    if not extracted_executable.is_file():
        raise ValueError("The extracted preview archive lacks its application binary.")
    extracted_version = subprocess.run(
        [str(extracted_executable), "--version"],
        cwd=extracted_root,
        capture_output=True,
        check=False,
        text=True,
        timeout=20,
    )
    observed_extracted_version = extracted_version.stdout.strip()
    if (
        extracted_version.returncode != 0
        or observed_extracted_version != binary_version_info
        or args.source_commit not in observed_extracted_version
        or sha256_file(extracted_executable) != sha256_file(package_root / "lassoink-capture-probe.exe")
    ):
        raise ValueError("The extracted preview binary --version smoke did not match the exact staged executable.")

    published_cargo_vcs_evidence = {}
    for package in packages:
        source_evidence = package.get("verified_upstream_source")
        if not isinstance(source_evidence, dict):
            source_evidence = package.get("previously_reviewed_notice")
        if isinstance(source_evidence, dict) and isinstance(source_evidence.get("published_cargo_vcs_info"), dict):
            published_cargo_vcs_evidence[f"{package['name']}@{package['version']}"] = source_evidence[
                "published_cargo_vcs_info"
            ]
    package_manifest = {
        "schema_version": 1,
        "package_kind": "experimental Windows x64 preview archive",
        "preview_only": True,
        "archive_upload_mode": (
            "one signed-tag-gated Actions artifact"
            if release_evidence is not None
            else "manifest only; archive remains in RUNNER_TEMP"
        ),
        "github_release_created": False,
        "github_release_asset_uploaded": False,
        "binary_archive_uploaded_as_actions_artifact": release_evidence is not None,
        "release_gate_evidence": release_evidence,
        "source_commit": args.source_commit,
        "source_tree": args.source_tree,
        "cargo_lock_sha256": cargo_lock_sha256,
        "license_source_config_sha256": sha256_file(license_source_config_path),
        "cargo_inventory_scope": CARGO_INVENTORY_SCOPE,
        "rust_std_license_source_commit": args.rust_source_commit,
        "rust_std_generated_library_notice": rust_std_generated_library_notice,
        "toolchain_id": args.toolchain_id,
        "profile": args.profile,
        "target": args.target,
        "rustc_version": args.rustc_version,
        "rustc_commit_hash": args.rustc_commit_hash,
        "binary_version_info": binary_version_info,
        "archive_name": archive_path.name,
        "archive_bytes": archive_path.stat().st_size,
        "archive_sha256": sha256_file(archive_path),
        "file_count": len(staged_files),
        "files": [
            {
                "path": path.relative_to(package_root).as_posix(),
                "bytes": path.stat().st_size,
                "sha256": sha256_file(path),
            }
            for path in staged_files
        ],
        "cargo_package_count": len(packages),
        "cargo_license_unresolved_count": len(unresolved),
        "cargo_license_inventory_path": "licenses/cargo-inventory.json",
        "published_cargo_vcs_info": published_cargo_vcs_evidence,
        "rust_std_license_files": rust_std_files,
        "rust_std_generated_library_notice": rust_std_generated_library_notice,
        "mpl_source_archives": mpl_source_archives,
        "extracted_archive_version_smoke": {
            "passed": True,
            "reported_source_commit": args.source_commit,
            "sha256_matches_staged_executable": True,
            "runtime_context": "GitHub-hosted Windows x64; this smoke does not establish clean-machine runtime availability.",
        },
        "pe_imports": runtime_imports,
        "msvc_crt_related_pe_imports": crt_related,
        "msvc_toolset_version": args.msvc_toolset_version,
        "msvc_toolset_version_evidence": "Version extracted from the selected dumpbin.exe path under VC/Tools/MSVC; this identifies the PE inspection toolset.",
        "crt_linkage_conclusion": "No static/dynamic CRT conclusion inferred; this records direct PE imports only.",
        "x64_v14_redistributable_prerequisite": bool(crt_related),
        "vendor_runtime_or_sdk_bundled": False,
        "wintab32_dll_bundled": False,
        "model_or_corpus_data_bundled": False,
        "unresolved_license_evidence": unresolved,
    }
    manifest_path.write_text(json.dumps(package_manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    if unresolved:
        print("Windows preview license inventory has unresolved package metadata or source text.", file=sys.stderr)
        return 2
    if not runtime_imports:
        print("Windows preview PE import evidence is incomplete.", file=sys.stderr)
        return 3
    print(json.dumps({"status": "complete", "package_count": len(packages), "file_count": len(staged_files)}))
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, ValueError, json.JSONDecodeError, KeyError, TypeError, subprocess.SubprocessError) as error:
        print(f"Windows preview package audit failed: {error}", file=sys.stderr)
        raise SystemExit(1)
