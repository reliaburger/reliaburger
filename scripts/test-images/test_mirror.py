"""Tests for scripts/test-images/mirror.py's Dockerfile mode, which CI's
seeded appliance pair uses to build the tour's burger without pulling its
base images from ECR Public in the middle of the test (#3281).

    python3 -m unittest discover -s scripts/test-images -p 'test_*.py'
"""

import hashlib
import io
import json
import sys
import tempfile
import tomllib
import unittest
import urllib.error
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE))
import mirror  # noqa: E402

GOLANG = "sha256:" + "a" * 64
ALPINE = "sha256:" + "b" * 64


def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


class Response(io.BytesIO):
    def __init__(self, data, media_type=None):
        super().__init__(data)
        self.headers = {"Content-Type": media_type or "application/octet-stream"}


class FakeUpstream:
    """Serves one single-platform image by digest from the hosts named in
    `serving`; every other host answers 429, as ECR Public does when its
    anonymous data limit runs out."""

    def __init__(self, serving):
        self.serving = serving
        layer = b"layer bytes"
        config = b'{"architecture": "amd64"}'
        self.blobs = {digest(layer): layer, digest(config): config}
        manifest = json.dumps({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"digest": digest(config), "size": len(config)},
            "layers": [{"digest": digest(layer), "size": len(layer)}],
        }).encode()
        self.manifest_digest = digest(manifest)
        self.manifests = {self.manifest_digest: manifest}
        self.asked = []

    def open(self, host, repository, path, accept=None):
        self.asked.append((host, repository, path))
        if host not in self.serving:
            raise urllib.error.HTTPError(f"https://{host}/v2/{repository}/{path}", 429,
                                         "toomanyrequests: Data limit exceeded", {}, None)
        kind, wanted = path.split("/", 1)
        if kind == "manifests":
            return Response(self.manifests[wanted], "application/vnd.oci.image.manifest.v1+json")
        return Response(self.blobs[wanted])


class DockerfileReferences(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)

    def tearDown(self):
        self.tmp.cleanup()

    def references(self, text):
        path = self.dir / "Dockerfile"
        path.write_text(text)
        return mirror.dockerfile_references(path)

    def test_pinned_from_lines_are_read_with_their_tags_and_flags_dropped(self):
        found = self.references(
            f"FROM --platform=$BUILDPLATFORM public.ecr.aws/docker/library/golang:1.27.1-alpine@{GOLANG} AS build\n"
            "RUN true\n"
            f"from public.ecr.aws/docker/library/alpine@{ALPINE}\n")
        self.assertEqual(found, [f"public.ecr.aws/docker/library/golang@{GOLANG}",
                                 f"public.ecr.aws/docker/library/alpine@{ALPINE}"])

    def test_stages_and_unpinned_images_are_skipped_and_repeats_named_once(self):
        found = self.references(
            f"FROM localhost:5050/base:v1@{GOLANG} AS one\n"
            "FROM one AS two\n"
            "FROM alpine:3\n"
            f"FROM localhost:5050/base@{GOLANG}\n")
        self.assertEqual(found, [f"localhost:5050/base@{GOLANG}"])

    def test_the_burger_dockerfile_pins_both_base_images(self):
        found = mirror.dockerfile_references(ROOT / "examples/demo/burger/Dockerfile")
        self.assertEqual([reference.split("@")[0] for reference in found],
                         ["public.ecr.aws/docker/library/golang", "public.ecr.aws/docker/library/alpine"])


class Sources(unittest.TestCase):
    def test_ecr_public_docker_library_falls_back_to_docker_hub(self):
        self.assertEqual(mirror.sources("public.ecr.aws", "docker/library/golang"),
                         [("public.ecr.aws", "docker/library/golang"),
                          ("registry-1.docker.io", "library/golang")])

    def test_other_registries_have_only_themselves(self):
        self.assertEqual(mirror.sources("ghcr.io", "stefanprodan/podinfo"),
                         [("ghcr.io", "stefanprodan/podinfo")])
        self.assertEqual(mirror.sources("public.ecr.aws", "someone/tool"),
                         [("public.ecr.aws", "someone/tool")])


class Warm(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.cache = mirror.Cache(self.tmp.name)
        sleep = mock.patch.object(mirror.time, "sleep")
        sleep.start()
        self.addCleanup(sleep.stop)

    def tearDown(self):
        self.tmp.cleanup()

    def test_an_image_ecr_public_refuses_comes_from_docker_hub_by_the_same_digest(self):
        upstream = FakeUpstream(serving={"registry-1.docker.io"})
        reference = f"public.ecr.aws/docker/library/golang@{upstream.manifest_digest}"
        mirror.warm_image(upstream, self.cache, reference, ["amd64"])
        self.assertTrue(self.cache.verified(upstream.manifest_digest))
        for blob in upstream.blobs:
            self.assertTrue(self.cache.verified(blob))
        self.assertIn(("registry-1.docker.io", "library/golang", f"manifests/{upstream.manifest_digest}"),
                      upstream.asked)

    def test_a_warm_cache_asks_no_registry(self):
        upstream = FakeUpstream(serving={"public.ecr.aws"})
        reference = f"public.ecr.aws/docker/library/golang@{upstream.manifest_digest}"
        mirror.warm_image(upstream, self.cache, reference, ["amd64"])
        upstream.asked.clear()
        mirror.warm_image(FakeUpstream(serving=set()), self.cache, reference, ["amd64"])
        self.assertEqual(upstream.asked, [])

    def test_when_every_source_refuses_the_warm_fails(self):
        upstream = FakeUpstream(serving=set())
        reference = f"public.ecr.aws/docker/library/golang@{upstream.manifest_digest}"
        with self.assertRaises(RuntimeError):
            mirror.warm_image(upstream, self.cache, reference, ["amd64"])


class RegistriesConf(unittest.TestCase):
    def test_each_repository_is_mirrored_through_the_runner_first(self):
        text = mirror.registries_conf([f"public.ecr.aws/docker/library/golang@{GOLANG}",
                                       f"public.ecr.aws/docker/library/alpine@{ALPINE}",
                                       f"public.ecr.aws/docker/library/alpine@{GOLANG}"],
                                      "10.42.0.1:5099")
        registries = tomllib.loads(text)["registry"]
        self.assertEqual(registries, [
            {"prefix": "public.ecr.aws/docker/library/golang",
             "location": "public.ecr.aws/docker/library/golang",
             "mirror": [{"location": "10.42.0.1:5099/docker/library/golang", "insecure": True}]},
            {"prefix": "public.ecr.aws/docker/library/alpine",
             "location": "public.ecr.aws/docker/library/alpine",
             "mirror": [{"location": "10.42.0.1:5099/docker/library/alpine", "insecure": True}]},
        ])


class SeededPair(unittest.TestCase):
    """The appliance workflow's seeded pair builds the burger from the
    runner's mirror, not from ECR Public (#3281)."""

    def setUp(self):
        self.script = (ROOT / "image/tests/seeded-pair.sh").read_text()
        self.workflow = (ROOT / ".github/workflows/appliance.yml").read_text()

    def test_the_pair_warms_serves_and_points_both_nodes_at_the_mirror(self):
        for needle in ('"$mirror_py" warm --cache "$base_images" --dockerfile "$dockerfile"',
                       '"$mirror_py" serve --cache "$base_images" --listen "$mirror_listen"',
                       '"$mirror_py" registries-conf --dockerfile "$dockerfile"',
                       '/etc/containers/registries.conf.d/50-seeded-pair-mirror.conf',
                       'for ip in "${ips[@]}"; do'):
            self.assertIn(needle, self.script)
        build = self.script.index('"$relish" build "$burger"')
        self.assertLess(self.script.index('"$mirror_py" serve'), build)

    def test_a_refused_build_is_retried_after_minutes_not_seconds(self):
        self.assertIn("grep -q toomanyrequests", self.script)
        self.assertIn("sleep $((attempt * 120))", self.script)

    def test_the_workflow_caches_the_warmed_images_for_the_pair(self):
        self.assertIn("uses: actions/cache/restore@v4", self.workflow)
        self.assertIn("key: burger-base-images-${{ hashFiles('examples/demo/burger/Dockerfile'", self.workflow)
        self.assertIn("BASE_IMAGE_CACHE: ${{ runner.temp }}/burger-base-images", self.workflow)
        self.assertIn('      - "scripts/test-images/mirror.py"\n', self.workflow)


if __name__ == "__main__":
    unittest.main()
