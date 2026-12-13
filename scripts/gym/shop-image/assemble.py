#!/usr/bin/env python3
"""Assemble gym-shop's image without an image builder, stdlib only.

    assemble.py BASE.tar TESTAPP OUT.tar [--name docker.io/library/gym-shop:dev]

The Containerfile beside this is the usual way. This is the same image made
by hand, for when the host's builder is busy or too small to build the
crate: BASE.tar is Debian trixie-slim saved as an OCI archive (`container
image save --platform linux/arm64 docker.io/library/debian:trixie-slim -o
BASE.tar`), and TESTAPP a Linux `testapp` built against the same Debian (for
example in a `rust:1.99-trixie` container with the checkout mounted). It adds
one layer holding /testapp, sets the entrypoint and command the
Containerfile sets, and writes an OCI archive both labs read (#1679, design
2): k3s imports it by its `io.containerd.image.name`, and
rb-lab/push_image.py pushes it into Pickle.
"""
import argparse
import gzip
import hashlib
import io
import json
import sys
import tarfile

MANIFEST = "application/vnd.oci.image.manifest.v1+json"
INDEX_TYPES = ("application/vnd.oci.image.index.v1+json",
               "application/vnd.docker.distribution.manifest.list.v2+json")
LAYER = "application/vnd.oci.image.layer.v1.tar+gzip"
CONFIG = "application/vnd.oci.image.config.v1+json"


def digest_of(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def read_layout(path):
    """An OCI archive's files, by name."""
    with tarfile.open(path) as tar:
        return {m.name.lstrip("./"): tar.extractfile(m).read() for m in tar.getmembers()
                if m.isfile()}


def blob(files, digest):
    return files["blobs/sha256/" + digest.split(":", 1)[1]]


def base_manifest(files, platform):
    """The base image's manifest for `platform` (os/arch), and its digest."""
    descriptor = json.loads(files["index.json"])["manifests"][0]
    while descriptor.get("mediaType") in INDEX_TYPES:
        inner = json.loads(blob(files, descriptor["digest"]))
        descriptor = next(m for m in inner["manifests"]
                          if "{os}/{architecture}".format(**m.get("platform", {})) == platform)
    return json.loads(blob(files, descriptor["digest"]))


def app_layer(testapp):
    """A gzipped layer holding /testapp, made the same way every time."""
    raw = io.BytesIO()
    with tarfile.open(fileobj=raw, mode="w", format=tarfile.PAX_FORMAT) as tar:
        data = open(testapp, "rb").read()
        info = tarfile.TarInfo("testapp")
        info.size, info.mode, info.mtime = len(data), 0o755, 0
        tar.addfile(info, io.BytesIO(data))
    uncompressed = raw.getvalue()
    packed = io.BytesIO()
    with gzip.GzipFile(fileobj=packed, mode="wb", mtime=0) as stream:
        stream.write(uncompressed)
    return packed.getvalue(), digest_of(uncompressed)


def assemble(base, testapp, out, name, platform="linux/arm64"):
    files = read_layout(base)
    manifest = base_manifest(files, platform)
    config = json.loads(blob(files, manifest["config"]["digest"]))
    layer, diff_id = app_layer(testapp)
    config["rootfs"]["diff_ids"].append(diff_id)
    config.setdefault("config", {}).update(
        {"Entrypoint": ["/testapp"], "Cmd": ["--mode", "healthy", "--port", "8080"]})
    config.setdefault("history", []).append(
        {"created_by": "scripts/gym/shop-image/assemble.py: COPY testapp /testapp"})
    config_bytes = json.dumps(config, separators=(",", ":")).encode()
    new_manifest = {
        "schemaVersion": 2, "mediaType": MANIFEST,
        "config": {"mediaType": CONFIG, "digest": digest_of(config_bytes),
                   "size": len(config_bytes)},
        "layers": [*manifest["layers"],
                   {"mediaType": LAYER, "digest": digest_of(layer), "size": len(layer)}],
    }
    manifest_bytes = json.dumps(new_manifest, separators=(",", ":")).encode()
    os_name, architecture = platform.split("/")
    index = {"schemaVersion": 2, "mediaType": INDEX_TYPES[0], "manifests": [{
        "mediaType": MANIFEST, "digest": digest_of(manifest_bytes), "size": len(manifest_bytes),
        "platform": {"os": os_name, "architecture": architecture},
        "annotations": {"io.containerd.image.name": name,
                        "org.opencontainers.image.ref.name": name.rsplit(":", 1)[-1]}}]}
    blobs = {digest_of(b): b for b in (layer, config_bytes, manifest_bytes)}
    for descriptor in manifest["layers"]:
        blobs[descriptor["digest"]] = blob(files, descriptor["digest"])
    with tarfile.open(out, "w") as tar:
        entries = [("oci-layout", b'{"imageLayoutVersion":"1.0.0"}'),
                   ("index.json", json.dumps(index).encode()),
                   *[(f"blobs/sha256/{d.split(':', 1)[1]}", b) for d, b in sorted(blobs.items())]]
        for entry, data in entries:
            info = tarfile.TarInfo(entry)
            info.size, info.mode = len(data), 0o644
            tar.addfile(info, io.BytesIO(data))
    return digest_of(manifest_bytes)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("base")
    parser.add_argument("testapp")
    parser.add_argument("out")
    parser.add_argument("--name", default="docker.io/library/gym-shop:dev")
    parser.add_argument("--platform", default="linux/arm64")
    args = parser.parse_args(argv)
    print(f"{args.out}: {args.name} {assemble(args.base, args.testapp, args.out, args.name, args.platform)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
