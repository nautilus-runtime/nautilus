# Native CUDA acceptance

Use a disposable, idle Ubuntu worker with one designated NVIDIA GPU. This test starts a real kubelet and local k3s control plane if a plugin is provided. Use an isolated network with 192.0.2.41 assigned, an unused 10.238.91.0/24, systemd delegation, cgroup v2, iproute2, iptables, runc, CNI bridge/host-local/loopback in /opt/cni/bin, Nautilus, crictl and Python 3. The scheduler test needs k3s, kubectl and kubelet. Do not run on a registered node. Use trusted root-owned /etc/cdi/nvidia.yaml and /usr/bin/nvidia-cdi-hook. Check that the named device nvidia.com/gpu=0 belongs to the worker.

The image builder uses static BusyBox, glibc, native nvcc and local shared libraries on Ubuntu. It packages no driver libraries. The input is the [UCI optical digits dataset](https://archive.ics.uci.edu/dataset/80/optical+recognition+of+handwritten+digits) by Alpaydin and Kaynak as distributed by [scikit-learn](https://scikit-learn.org/1.7/modules/generated/sklearn.datasets.load_digits.html). The fixture checks the compressed input SHA-256 before converting the values to bytes. Run from the repository root in a fresh build directory. Choose the matching CUDA architecture for your card.

```bash
repo=$PWD
work=$(mktemp -d)
(cd tests/fixtures/cdi-plugin && go build -mod=readonly -o "$work/plugin" .)
cd "$work"
curl -fsSLO https://raw.githubusercontent.com/scikit-learn/scikit-learn/1.7.2/sklearn/datasets/data/digits.csv.gz
nvcc -O2 -arch=sm_121 -o digits "$repo/tests/fixtures/cuda/digits.cu"
python3 "$repo/tests/fixtures/cuda/image.py"
```

Transfer the archive and test plugin to the disposable worker. From the checkout there, run as root with the tools on PATH. Point the arguments at the transferred files.

```bash
for driver in libcontainer exec; do
  python3 tests/native_gpu.py --image /opt/test/digits.tar --driver "$driver" --plugin /opt/test/plugin || exit 1
done
```

The test checks failed allocation, denial of GPU access to an unassigned sibling and successful CRI inference. The optional test plugin advertises a single healthy device and returns its CDI name. The scheduler must report insufficient resources for the second Pod before the first releases the GPU. Both Pods run inference as their startup command. Every run requires a single visible CUDA device, identical CPU and GPU labels for all 397 queries, and at least 90% accuracy against held-out labels. The first 1,400 rows are the one-nearest-neighbor reference set. This checks the device path, allocation and cleanup. It does not measure throughput or exercise the NVIDIA production plugin.
