#!/usr/bin/env python3
"""Push an OCI image archive into a registry, with nothing but the stdlib.

    push_image.py ARCHIVE REGISTRY NAME:TAG

The Reliaburger lab (lab.sh reset) runs this on node 1 to put gym-shop, the
benchmark's shop image (#1679, design 2), into the cluster's own registry,
Pickle, at `https://127.0.0.1:5050`, the way an operator on the node would
push. Pickle speaks the standard registry API and takes an API token as a
bearer token, read from REGISTRY_TOKEN, so no docker, skopeo or crane is
needed on the node. Its TLS certificate is the node's, which names the node
and not 127.0.0.1: `--ca-cert` checks the chain against the cluster's CAs and
leaves the name alone.

ARCHIVE is an OCI image layout as a tar (`container image save`, `docker
save` from Docker 25 on, `skopeo copy ... oci-archive:`). An index with
several platforms keeps only linux/arm64 or linux/amd64, whichever matches
`--platform` (default: this machine's).
"""
import argparse
import hashlib
import json
import os
import platform
import sys
import tarfile
import urllib.error
import urllib.parse
import urllib.request

INDEX_TYPES = ("application/vnd.oci.image.index.v1+json",
               "application/vnd.docker.distribution.manifest.list.v2+json")


class PushError(RuntimeError):
    """The archive isn't one we can push, or the registry refused it."""


def machine_platform():
    arch = {"x86_64": "amd64", "aarch64": "arm64", "arm64": "arm64"}.get(platform.machine(),
                                                                         platform.machine())
    return f"linux/{arch}"


class Archive:
    """An OCI image layout read from a tar."""

    def __init__(self, path):
        self.tar = tarfile.open(path)
        self.names = {member.name.lstrip("./"): member for member in self.tar.getmembers()}

    def read(self, name):
        member = self.names.get(name)
        if member is None:
            raise PushError(f"the archive has no {name}")
        return self.tar.extractfile(member).read()

    def blob(self, digest):
        algorithm, _, value = digest.partition(":")
        return self.read(f"blobs/{algorithm}/{value}")


def choose_manifest(archive, wanted):
    """The image manifest to push, and its media type: the archive's one
    image, or the `wanted` platform's from an index."""
    index = json.loads(archive.read("index.json"))
    descriptor = (index.get("manifests") or [None])[0]
    if descriptor is None:
        raise PushError("index.json lists no image")
    while descriptor.get("mediaType") in INDEX_TYPES:
        inner = json.loads(archive.blob(descriptor["digest"]))
        matches = [m for m in inner.get("manifests", [])
                   if "{os}/{architecture}".format(**(m.get("platform") or {"os": "", "architecture": ""}))
                   == wanted]
        if not matches:
            raise PushError(f"the archive's index has no {wanted} image")
        descriptor = matches[0]
    body = archive.blob(descriptor["digest"])
    media_type = descriptor.get("mediaType") or json.loads(body).get("mediaType")
    return body, media_type


# The TLS context every request uses; set by `main` from --ca-cert.
CONTEXT = None


def tls_context(ca_cert):
    """A context that checks the registry's chain against `ca_cert`, not its name."""
    import ssl

    context = ssl.create_default_context(cafile=ca_cert)
    context.check_hostname = False
    return context


def request(method, url, token, data=None, headers=None):
    headers = dict(headers or {})
    if token:
        headers["Authorization"] = f"Bearer {token}"
    try:
        with urllib.request.urlopen(urllib.request.Request(url, data=data, method=method,
                                                           headers=headers), timeout=300,
                                    context=CONTEXT) as reply:
            # The headers as they came: their names are case-insensitive
            # (Pickle sends `location`), which a dict's keys aren't.
            return reply.status, reply.headers, reply.read()
    except urllib.error.HTTPError as error:
        return error.code, error.headers, error.read()


def push_blob(registry, repository, digest, data, token):
    """Upload one blob unless the registry has it already."""
    status, _, _ = request("HEAD", f"{registry}/v2/{repository}/blobs/{digest}", token)
    if status == 200:
        return False
    status, headers, body = request("POST", f"{registry}/v2/{repository}/blobs/uploads/", token)
    if status not in (201, 202):
        raise PushError(f"starting the upload of {digest}: {status} {body[:200]!r}")
    location = urllib.parse.urljoin(f"{registry}/", headers.get("Location", ""))
    separator = "&" if "?" in location else "?"
    status, _, body = request("PUT", f"{location}{separator}digest={urllib.parse.quote(digest, safe=":")}",
                              token, data=data,
                              headers={"Content-Type": "application/octet-stream"})
    if status not in (201, 204):
        raise PushError(f"uploading {digest}: {status} {body[:200]!r}")
    return True


def push(archive_path, registry, reference, token, wanted):
    """Push the archive's image as `reference` (NAME:TAG); returns its digest."""
    repository, _, tag = reference.rpartition(":")
    if not repository or not tag:
        raise PushError(f"{reference!r} isn't NAME:TAG")
    archive = Archive(archive_path)
    body, media_type = choose_manifest(archive, wanted)
    manifest = json.loads(body)
    for descriptor in [manifest["config"], *manifest.get("layers", [])]:
        push_blob(registry, repository, descriptor["digest"], archive.blob(descriptor["digest"]),
                  token)
    status, _, answer = request("PUT", f"{registry}/v2/{repository}/manifests/{tag}", token,
                                data=body, headers={"Content-Type": media_type})
    if status not in (200, 201):
        raise PushError(f"putting the manifest: {status} {answer[:200]!r}")
    return "sha256:" + hashlib.sha256(body).hexdigest()


def archive_digest(archive_path, wanted):
    """The digest of the image manifest the archive holds for `wanted`: what
    versions.env pins as GYM_SHOP_IMAGE_DIGEST and Pickle stores."""
    body, _ = choose_manifest(Archive(archive_path), wanted)
    return "sha256:" + hashlib.sha256(body).hexdigest()


def main(argv=None):
    if argv is None:
        argv = sys.argv[1:]
    if argv[:1] == ["--digest"]:
        # `push_image.py --digest ARCHIVE`: the labs check the pin before
        # loading the archive anywhere.
        print(archive_digest(argv[1], machine_platform() if len(argv) < 3 else argv[2]))
        return 0
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("archive")
    parser.add_argument("registry", help="e.g. http://127.0.0.1:5050")
    parser.add_argument("reference", help="NAME:TAG")
    parser.add_argument("--platform", default=machine_platform())
    parser.add_argument("--ca-cert", help="the CAs an https registry's chain must lead to")
    args = parser.parse_args(argv)
    global CONTEXT
    if args.ca_cert:
        CONTEXT = tls_context(args.ca_cert)
    try:
        digest = push(args.archive, args.registry.rstrip("/"), args.reference,
                      os.environ.get("REGISTRY_TOKEN"), args.platform)
    except (PushError, OSError, KeyError, json.JSONDecodeError) as error:
        print(f"push_image: {error}", file=sys.stderr)
        return 1
    print(f"pushed {args.reference} ({digest})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
