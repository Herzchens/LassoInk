from __future__ import annotations

import hashlib
import importlib.util
import sys
import tempfile
import unittest
from pathlib import Path


sys.dont_write_bytecode = True
AUDIT_PATH = Path(__file__).with_name("audit_windows_preview_package.py")
SPEC = importlib.util.spec_from_file_location("audit_windows_preview_package", AUDIT_PATH)
if SPEC is None or SPEC.loader is None:
    raise RuntimeError("Could not load the package audit source for model-free guard tests.")
AUDIT = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = AUDIT
SPEC.loader.exec_module(AUDIT)


class RustLibraryCopyrightNoticeTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp_root = tempfile.TemporaryDirectory(prefix="lassoink-preview-license-guard-")
        self.root = Path(self.temp_root.name)
        self.source_root = self.root / "rust-toolchain-source"
        self.source_root.mkdir()
        self.package_root = self.root / "package"
        self.package_root.mkdir()

    def tearDown(self) -> None:
        self.temp_root.cleanup()

    def write_notice(self, content: bytes) -> str:
        source = self.source_root / "COPYRIGHT-library.html"
        source.write_bytes(content)
        return hashlib.sha256(content).hexdigest()

    def test_generated_notice_copy_preserves_exact_bytes_and_hash(self) -> None:
        source_bytes = b"<!doctype html>\n<p>Fixed synthetic standard-library notice fixture.</p>\n"
        expected_sha256 = self.write_notice(source_bytes)

        copied = AUDIT.add_rust_std_generated_notice(
            self.source_root,
            self.package_root,
            "1.100.0",
            AUDIT.RUST_STD_LICENSE_SOURCE_COMMIT,
            expected_sha256,
        )

        destination = self.package_root / copied["path"]
        self.assertEqual(destination.read_bytes(), source_bytes)
        self.assertEqual(copied["sha256"], expected_sha256)
        self.assertEqual(copied["source_sha256"], expected_sha256)
        self.assertEqual(copied["source_relative_path"], "share/doc/rust/COPYRIGHT-library.html")
        self.assertEqual(copied["toolchain_release"], "1.100.0")
        self.assertEqual(copied["rustc_commit_hash"], AUDIT.RUST_STD_LICENSE_SOURCE_COMMIT)

    def test_missing_generated_notice_fails_closed(self) -> None:
        with self.assertRaisesRegex(ValueError, "lacks COPYRIGHT-library.html"):
            AUDIT.add_rust_std_generated_notice(
                self.source_root,
                self.package_root,
                "1.100.0",
                AUDIT.RUST_STD_LICENSE_SOURCE_COMMIT,
                "0" * 64,
            )

    def test_replaced_generated_notice_fails_closed(self) -> None:
        expected_sha256 = self.write_notice(b"official pinned toolchain notice\n")
        (self.source_root / "COPYRIGHT-library.html").write_bytes(b"replacement notice\n")

        with self.assertRaisesRegex(ValueError, "differs from the pinned installed toolchain copy"):
            AUDIT.add_rust_std_generated_notice(
                self.source_root,
                self.package_root,
                "1.100.0",
                AUDIT.RUST_STD_LICENSE_SOURCE_COMMIT,
                expected_sha256,
            )


class CargoLicenseSourceMapTests(unittest.TestCase):
    def test_exact_package_source_map_is_complete(self) -> None:
        repo_root = Path(__file__).resolve().parent.parent
        upstream, preapproved = AUDIT.load_cargo_license_source_config(
            repo_root / "scripts" / "windows_preview_license_sources.json"
        )
        self.assertEqual(
            set(upstream),
            {
                ("alloc-stdlib", "0.2.4"),
                ("azul-core", "0.0.21"),
                ("azul-css", "0.0.21"),
                ("azul-layout", "0.0.21"),
                ("pathfinder_simd", "0.5.7"),
                ("taffy", "0.10.1"),
            },
        )
        azul_core = upstream[("azul-core", "0.0.21")]
        self.assertEqual(azul_core["path_in_vcs"], "core")
        self.assertEqual(azul_core["source_repository_slug"], "fschutt/azul")
        self.assertEqual(azul_core["published_repository_url"], "https://github.com/maps4print/azul")
        self.assertEqual(azul_core["license_files"][0]["repository_relative_path"], "LICENSE")
        pathfinder_simd = upstream[("pathfinder_simd", "0.5.7")]
        self.assertEqual(pathfinder_simd["path_in_vcs"], "simd")
        self.assertEqual(pathfinder_simd["license_files"][0]["repository_relative_path"], "LICENSE-APACHE")
        self.assertEqual(set(preapproved), {("docx-rs", "0.4.22"), ("pathfinder_geometry", "0.5.1")})
        geometry = preapproved[("pathfinder_geometry", "0.5.1")]
        self.assertEqual(geometry["license_expression"], "MIT/Apache-2.0")
        self.assertEqual(geometry["selected_license_expression"], "Apache-2.0")
        self.assertEqual(geometry["source_commit"], "a5e98fac00f433fe2ff4b2135383d82491b8bfc5")
        self.assertEqual(geometry["attribution_notice_path"], "THIRD_PARTY_NOTICES.md")
        self.assertEqual(geometry["attribution_section_heading"], "## Pathfinder geometry")

    def test_pathfinder_selected_apache_notice_keeps_package_attribution_reference(self) -> None:
        repo_root = Path(__file__).resolve().parent.parent
        _, preapproved = AUDIT.load_cargo_license_source_config(
            repo_root / "scripts" / "windows_preview_license_sources.json"
        )
        mapping = preapproved[("pathfinder_geometry", "0.5.1")]
        with tempfile.TemporaryDirectory(prefix="lassoink-preview-preapproved-notice-") as temporary:
            package_root = Path(temporary) / "package"
            package_root.mkdir()
            AUDIT.copy_file(
                repo_root / "THIRD_PARTY_NOTICES.md",
                package_root / "THIRD_PARTY_NOTICES.md",
                package_root,
            )
            files, _ = AUDIT.add_preapproved_notice_files(
                mapping,
                repo_root,
                package_root / "licenses" / "cargo" / "pathfinder_geometry-0.5.1",
                package_root,
                {
                    "published_repository_url": mapping["published_repository_url"],
                    "published_cargo_vcs_info": {
                        "git_commit": mapping["source_commit"],
                        "path_in_vcs": None,
                        "dirty": False,
                        "dirty_field_present": False,
                        "sha256": "0" * 64,
                    },
                },
            )

        self.assertEqual(files[0]["selected_license_expression"], "Apache-2.0")
        self.assertEqual(files[0]["selected_license_repository_relative_path"], "LICENSE")
        self.assertEqual(files[0]["attribution_notice"]["path"], "THIRD_PARTY_NOTICES.md")
        self.assertEqual(files[0]["attribution_notice"]["section_heading"], "## Pathfinder geometry")
        self.assertEqual(
            files[0]["attribution_notice"]["sha256"],
            AUDIT.sha256_file(repo_root / "THIRD_PARTY_NOTICES.md"),
        )

    def test_upstream_license_copy_matches_pinned_git_blob(self) -> None:
        with tempfile.TemporaryDirectory(prefix="lassoink-preview-mapped-source-") as temporary:
            root = Path(temporary)
            mapped_root = root / "mapped"
            mapped_package = mapped_root / "fixture-1.0.0"
            mapped_package.mkdir(parents=True)
            source_bytes = b"MIT License\nSynthetic model-free fixture.\n"
            source = mapped_package / "LICENSE"
            source.write_bytes(source_bytes)
            blob_sha1 = hashlib.sha1(f"blob {len(source_bytes)}\0".encode("ascii") + source_bytes).hexdigest()
            package_root = root / "package"
            package_root.mkdir()
            license_dir = package_root / "licenses" / "cargo" / "fixture-1.0.0"
            mapping = {
                "name": "fixture",
                "version": "1.0.0",
                "license_files": [{"repository_relative_path": "LICENSE", "git_blob_sha1": blob_sha1}],
            }
            package_source = {
                "source_repository": "https://github.com/example/project",
                "source_repository_slug": "example/project",
                "published_repository_url": "https://github.com/example/project",
                "commit": "1" * 40,
                "path_in_vcs": "fixture",
            }

            copied, destinations = AUDIT.add_mapped_upstream_license_files(
                mapping,
                mapped_root,
                license_dir,
                package_root,
                package_source,
            )

            self.assertEqual(len(copied), 1)
            self.assertEqual(copied[0]["sha256"], hashlib.sha256(source_bytes).hexdigest())
            self.assertEqual(copied[0]["repository_relative_path"], "LICENSE")
            self.assertEqual(copied[0]["source_path_in_vcs"], "fixture")
            self.assertEqual(
                copied[0]["source_file_url"],
                "https://github.com/example/project/blob/" + "1" * 40 + "/LICENSE",
            )
            self.assertEqual((package_root / copied[0]["path"]).read_bytes(), source_bytes)
            self.assertEqual(destinations, {"upstream/license"})

    def test_replaced_upstream_license_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory(prefix="lassoink-preview-mapped-source-") as temporary:
            root = Path(temporary)
            mapped_root = root / "mapped"
            mapped_package = mapped_root / "fixture-1.0.0"
            mapped_package.mkdir(parents=True)
            source = mapped_package / "LICENSE"
            original = b"MIT License\nPinned bytes.\n"
            source.write_bytes(original)
            blob_sha1 = hashlib.sha1(f"blob {len(original)}\0".encode("ascii") + original).hexdigest()
            source.write_bytes(b"MIT License\nChanged bytes.\n")
            package_root = root / "package"
            package_root.mkdir()
            with self.assertRaisesRegex(ValueError, "Git blob differs"):
                AUDIT.add_mapped_upstream_license_files(
                    {
                        "name": "fixture",
                        "version": "1.0.0",
                        "license_files": [{"repository_relative_path": "LICENSE", "git_blob_sha1": blob_sha1}],
                    },
                    mapped_root,
                    package_root / "licenses" / "cargo" / "fixture-1.0.0",
                    package_root,
                    {
                        "source_repository": "https://github.com/example/project",
                        "source_repository_slug": "example/project",
                        "published_repository_url": "https://github.com/example/project",
                        "commit": "1" * 40,
                        "path_in_vcs": "fixture",
                    },
                )


class PackageContentAllowlistTests(unittest.TestCase):
    @staticmethod
    def write_minimal_allowlisted_package(package_root: Path) -> set[str]:
        baseline_files = {
            "lassoink-capture-probe.exe": b"synthetic allowlist placeholder; never executed\n",
            "README.md": b"Synthetic package allowlist fixture.\n",
            "LICENSE": b"Synthetic project license placeholder.\n",
            "THIRD_PARTY_NOTICES.md": b"Synthetic notice placeholder.\n",
            "licenses/cargo-inventory.json": b"{}\n",
            "licenses/cargo/baseline/upstream/LICENSE": b"MIT License\nSynthetic license fixture.\n",
        }
        for relative_path, content in baseline_files.items():
            destination = package_root / relative_path
            destination.parent.mkdir(parents=True, exist_ok=True)
            destination.write_bytes(content)
        return {"licenses/cargo/baseline/upstream/LICENSE"}

    def test_minimal_allowlisted_package_passes(self) -> None:
        with tempfile.TemporaryDirectory(prefix="lassoink-preview-allowlist-positive-") as temporary:
            package_root = Path(temporary) / "package"
            package_root.mkdir()
            allowed_cargo_license_paths = self.write_minimal_allowlisted_package(package_root)

            accepted_files = AUDIT.validate_package_allowlist(
                package_root,
                set(),
                allowed_cargo_license_paths,
            )

        self.assertEqual(
            {path.relative_to(package_root).as_posix() for path in accepted_files},
            {
                "lassoink-capture-probe.exe",
                "README.md",
                "LICENSE",
                "THIRD_PARTY_NOTICES.md",
                "licenses/cargo-inventory.json",
                "licenses/cargo/baseline/upstream/LICENSE",
            },
        )

    def test_private_capture_provider_model_and_unexpected_executable_files_fail_closed(self) -> None:
        forbidden_or_unlisted = {
            "local_document/Plan.md": b"private planning fixture\n",
            "local_capture/project.inkj": b"synthetic journal placeholder\n",
            "local_capture/session.tsv": b"synthetic capture placeholder\n",
            "provider-config.json": b"{}\n",
            "models/recognizer.safetensors": b"synthetic model placeholder\n",
            "models/recognizer.onnx": b"synthetic model placeholder\n",
            "bin/helper.exe": b"synthetic unexpected executable path; never executed\n",
        }
        for relative_path, content in forbidden_or_unlisted.items():
            with self.subTest(path=relative_path), tempfile.TemporaryDirectory(
                prefix="lassoink-preview-allowlist-negative-"
            ) as temporary:
                package_root = Path(temporary) / "package"
                package_root.mkdir()
                allowed_cargo_license_paths = self.write_minimal_allowlisted_package(package_root)
                unexpected_path = package_root / relative_path
                unexpected_path.parent.mkdir(parents=True, exist_ok=True)
                unexpected_path.write_bytes(content)

                with self.assertRaises(ValueError):
                    AUDIT.validate_package_allowlist(
                        package_root,
                        set(),
                        allowed_cargo_license_paths,
                    )

    def test_nested_license_files_must_be_exactly_allowlisted(self) -> None:
        deceptive_paths = (
            "licenses/cargo/baseline/upstream/nested/LICENSE",
            "licenses/cargo/unexpected-package/NOTICE.txt",
        )
        for relative_path in deceptive_paths:
            with self.subTest(path=relative_path), tempfile.TemporaryDirectory(
                prefix="lassoink-preview-license-path-negative-"
            ) as temporary:
                package_root = Path(temporary) / "package"
                package_root.mkdir()
                allowed_cargo_license_paths = self.write_minimal_allowlisted_package(package_root)
                deceptive_path = package_root / relative_path
                deceptive_path.parent.mkdir(parents=True, exist_ok=True)
                deceptive_path.write_text("Synthetic nested notice placeholder.\n", encoding="utf-8")

                with self.assertRaisesRegex(ValueError, "outside its explicit allowlist"):
                    AUDIT.validate_package_allowlist(
                        package_root,
                        set(),
                        allowed_cargo_license_paths,
                    )


if __name__ == "__main__":
    unittest.main(verbosity=2)
