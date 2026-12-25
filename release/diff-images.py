#!/usr/bin/env python3
"""Prints what differs between two images in OCI archives.

    release/diff-images.py <first.tar> <second.tar>

First the manifest and the config, then, layer by layer, the files that differ,
with their type, mode, owner, size, mtime and hash. File contents are not
printed. check-image-reproducible.sh runs it when two builds differ.
"""

import difflib
import hashlib
import json
import sys
import tarfile


def blob(archive, descriptor):
    algorithm, digest = descriptor["digest"].split(":")
    return archive.extractfile(f"blobs/{algorithm}/{digest}")


def read(archive):
    """The image's manifest and config."""
    index = json.load(archive.extractfile("index.json"))
    manifest = json.load(blob(archive, index["manifests"][0]))
    config = json.load(blob(archive, manifest["config"]))
    return manifest, config


def diff_json(title, first, second):
    lines = [json.dumps(value, indent=2, sort_keys=True).splitlines() for value in (first, second)]
    delta = list(difflib.unified_diff(*lines, "first", "second", lineterm="", n=2))
    print(f"--- {title}: {'differs' if delta else 'the same'}")
    for line in delta:
        print(line)


def files(archive, descriptor):
    """Each entry of a layer by its path, in the layer's order."""
    entries = {}
    with tarfile.open(fileobj=blob(archive, descriptor), mode="r|*") as layer:
        for member in layer:
            digest = "-"
            if member.isreg():
                digest = hashlib.file_digest(layer.extractfile(member), "sha256").hexdigest()[:16]
            entry = (
                f"type={member.type.decode()} mode={member.mode:o} owner={member.uid}:{member.gid} "
                f"size={member.size} mtime={member.mtime} sha256={digest}"
            )
            if member.linkname:
                entry += f" link={member.linkname}"
            if member.pax_headers:
                entry += f" pax={sorted(member.pax_headers.items())}"
            entries[member.name] = entry
    return entries


def diff_layer(number, first, second):
    print(f"--- layer {number}: {first[1]['digest']} and {second[1]['digest']}")
    a, b = files(*first), files(*second)
    changed = sorted(path for path in a.keys() | b.keys() if a.get(path) != b.get(path))
    for path in changed:
        print(path)
        print(f"  first:  {a.get(path, 'absent')}")
        print(f"  second: {b.get(path, 'absent')}")
    if not changed:
        order = "the order of the entries" if list(a) != list(b) else "only the archive or its compression"
        print(f"no entry differs: {order}")


def main(first_path, second_path):
    with tarfile.open(first_path) as first, tarfile.open(second_path) as second:
        (manifest_a, config_a), (manifest_b, config_b) = read(first), read(second)
        diff_json("manifest", manifest_a, manifest_b)
        diff_json("config", config_a, config_b)
        layers_a, layers_b = manifest_a["layers"], manifest_b["layers"]
        if len(layers_a) != len(layers_b):
            print(f"--- layers: {len(layers_a)} and {len(layers_b)}")
        for number, (a, b) in enumerate(zip(layers_a, layers_b), start=1):
            if a["digest"] != b["digest"]:
                diff_layer(number, (first, a), (second, b))


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(f"usage: {sys.argv[0]} <first.tar> <second.tar>")
    main(*sys.argv[1:])
