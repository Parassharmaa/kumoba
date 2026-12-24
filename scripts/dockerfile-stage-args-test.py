#!/usr/bin/env python3
"""Unit tests for scripts/dockerfile-stage-args.py."""

from __future__ import annotations

import importlib.util
import json
import unittest
from pathlib import Path

MODULE_PATH = Path(__file__).with_name("dockerfile-stage-args.py")
SPEC = importlib.util.spec_from_file_location("dockerfile_stage_args", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
MOD = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MOD)


class DockerfileStageArgsTest(unittest.TestCase):
    def test_default_dockerfile_excludes_build_args_and_drops_default_home(self) -> None:
        default_df = (
            Path(__file__).resolve().parent.parent / "images/default/Dockerfile"
        ).read_text(encoding="utf-8")
        excludes, drop_home = MOD.analyze_dockerfile(default_df)
        self.assertIn("DEBIAN_FRONTEND", excludes)
        self.assertIn("NODE_VERSION", excludes)
        self.assertTrue(drop_home)

    def test_arg_promoted_to_env_is_not_excluded(self) -> None:
        df = """
        ARG GLOBAL_ONLY=1
        FROM debian:trixie-slim
        ARG BUILD_ONLY=secret
        ARG SHARED=val
        ENV SHARED=${SHARED} HOME=/custom/home
        ENV LEGACY_KEY legacy value with spaces
        """
        excludes, drop_home = MOD.analyze_dockerfile(df)
        self.assertEqual(excludes, ["BUILD_ONLY"])
        self.assertFalse(drop_home)

    def test_multistage_inheritance_and_continuations(self) -> None:
        df = """
        FROM alpine:3.21 AS base
        ARG BASE_ARG=1 \\
            # comment inside continuation
            SECOND_ARG=2
        ENV KEPT="a b" \\
            ALSO_KEPT=3

        FROM alpine:3.21 AS helper
        ARG HELPER_ONLY=9

        FROM base
        ARG FINAL_ARG
        ENV SECOND_ARG=promoted
        """
        excludes, drop_home = MOD.analyze_dockerfile(df)
        self.assertEqual(excludes, ["BASE_ARG", "FINAL_ARG"])
        self.assertTrue(drop_home)

    def test_from_image_wrapper(self) -> None:
        df = """
        ARG BASE
        FROM ${BASE}
        COPY --chmod=0755 kumoba-guest kumoba-view /usr/local/bin/
        COPY rootfs/ /
        """
        snippet = MOD.render_snippet(df)
        lines = snippet.strip().splitlines()
        self.assertEqual(lines[0], "USER 0")
        self.assertTrue(lines[1].startswith("RUN "))
        cmd = json.loads(lines[1][4:])
        self.assertEqual(
            cmd,
            [
                "/usr/local/bin/kumoba-guest",
                "--write-image-env",
                "/etc/kumoba/env.json",
                "--drop-default-home",
            ],
        )


if __name__ == "__main__":
    unittest.main()
