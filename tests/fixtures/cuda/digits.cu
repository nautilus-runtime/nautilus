// One-nearest-neighbor inference. Input is 1797 rows of 64 pixels and a label.
#include <cuda_runtime.h>
#include <climits>
#include <cstdio>
#include <cstdlib>

constexpr int train = 1400, count = 1797, test = count - train;
struct Digit {
    unsigned char pixels[64], label;
};

void check(cudaError_t result) {
    if (result != cudaSuccess) {
        fprintf(stderr, "%s\n", cudaGetErrorString(result));
        exit(1);
    }
}

__host__ __device__ int predict(const Digit *data, int index) {
    int best = INT_MAX, label = -1;
    for (int i = 0; i < train; ++i) {
        int distance = 0;
        for (int j = 0; j < 64; ++j) {
            int diff = data[train + index].pixels[j] - data[i].pixels[j];
            distance += diff * diff;
        }
        if (distance < best) {
            best = distance;
            label = data[i].label;
        }
    }
    return label;
}

__global__ void infer(const Digit *data, int *result) {
    int i = blockIdx.x * blockDim.x + threadIdx.x;
    if (i < test)
        result[i] = predict(data, i);
}

int main() {
    Digit data[count], *device;
    int result[test], *out, devices;
    if (fread(data, sizeof(Digit), count, stdin) != count || getchar() != EOF)
        return 1;
    check(cudaGetDeviceCount(&devices));
    if (devices != 1)
        return 1;
    cudaDeviceProp props;
    check(cudaGetDeviceProperties(&props, 0));
    check(cudaMalloc(&device, sizeof(data)));
    check(cudaMalloc(&out, sizeof(result)));
    check(cudaMemcpy(device, data, sizeof(data), cudaMemcpyHostToDevice));
    infer<<<(test + 63) / 64, 64>>>(device, out);
    check(cudaGetLastError());
    check(cudaMemcpy(result, out, sizeof(result), cudaMemcpyDeviceToHost));
    check(cudaFree(out));
    check(cudaFree(device));
    int correct = 0;
    for (int i = 0; i < test; ++i) {
        if (result[i] != predict(data, i))
            return 1;
        correct += result[i] == data[train + i].label;
    }
    if (correct * 100 < 90 * test)
        return 1;
    printf("GPU=%s CPU_matches=%d correct=%d/%d\n", props.name, test, correct, test);
}
