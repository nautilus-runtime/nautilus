"""Build a tiny native test archive from trusted local nvcc output and static busybox."""
import gzip
import hashlib
import io
import json
from pathlib import Path
import platform
import shutil
import subprocess
import tarfile
import tempfile


def sha(data):
    return hashlib.sha256(data).hexdigest()


def layer():
    csv = Path("digits.csv.gz").read_bytes()
    if sha(csv) != "09f66e6debdee2cd2b5ae59e0d6abbb73fc2b0e0185d2e1957e9ebb51e23aa22":
        raise ValueError("expected scikit-learn 1.7.2 digits.csv.gz")
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        for name in ("bin", "etc", "usr/bin", "sbin", "run", "tmp", "dev", "proc", "sys"):
            (root / name).mkdir(parents=True)
        (root / "digits.bin").write_bytes(bytes(
            int(n) for line in gzip.decompress(csv).splitlines() for n in line.split(b",")))
        shutil.copy("digits", root / "bin/digits")
        shutil.copy(shutil.which("busybox"), root / "bin/busybox")
        for app in ("sh", "sleep", "cat", "mknod"):
            (root / "bin" / app).symlink_to("busybox")
        # Only include the userspace runtime. CDI supplies the GPU libraries.
        for line in subprocess.check_output(["ldd", "./digits"], text=True).splitlines():
            path = line.partition("=>")[-1].strip() if "=>" in line else line.strip()
            if path.startswith("/"):
                src = path.split()[0]
                dst = root / src.lstrip("/")
                dst.parent.mkdir(exist_ok=True, parents=True)
                shutil.copy(src, dst)
        for soname in ("libdl.so.2", "libpthread.so.0", "librt.so.1"):
            src = Path("/lib", platform.machine() + "-linux-gnu", soname)
            shutil.copy(src, root / src.relative_to("/"))
        shutil.copy(shutil.which("ldconfig.real") or shutil.which("ldconfig"), root / "sbin/ldconfig")
        (root / "etc/ld.so.conf").touch()
        stream = io.BytesIO()
        with tarfile.open(fileobj=stream, mode="w") as tar:
            for path in sorted(root.iterdir()):
                tar.add(path, arcname=path.name)
        return stream.getvalue()


def main():
    arch = {"aarch64": "arm64", "x86_64": "amd64"}[platform.machine()]
    raw = layer()
    with tarfile.open("digits.tar", mode="x") as archive:
        def put(name, data):
            header = tarfile.TarInfo(name)
            header.size = len(data)
            archive.addfile(header, io.BytesIO(data))

        def blob(kind, obj):
            data = obj if isinstance(obj, bytes) else json.dumps(obj).encode()
            digest = sha(data)
            put("blobs/sha256/" + digest, data)
            return dict(mediaType="application/vnd.oci.image." + kind, size=len(data),
                        digest="sha256:" + digest)

        config = blob("config.v1+json", dict(architecture=arch, os="linux",
                      rootfs=dict(type="layers", diff_ids=["sha256:" + sha(raw)]),
                      config=dict(Env=["PATH=/bin:/usr/bin"], Cmd=["/bin/sh"])))
        desc = blob("manifest.v1+json", dict(schemaVersion=2,
                    mediaType="application/vnd.oci.image.manifest.v1+json",
                    config=config, layers=[blob("layer.v1.tar+gzip", gzip.compress(raw))]))
        put("oci-layout", b'{"imageLayoutVersion":"1.0.0"}')
        put("index.json", json.dumps(dict(schemaVersion=2, manifests=[desc])).encode())


if __name__ == "__main__":
    main()
