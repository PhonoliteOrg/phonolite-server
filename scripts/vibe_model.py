"""Prepare the VIBE v1 model for the server, and the reference vectors its embedding test checks.

    python -I scripts/vibe_model.py weights MODEL_DIR crates/server/resources/vibe/vibe-small-v1.bin
    python -I scripts/vibe_model.py reference MODEL_DIR

MODEL_DIR holds vibe-small-v1.safetensors and mel_bank.npy from https://huggingface.co/adamuremek/vibe-v1.
Needs Python 3 and numpy.

`weights` writes the blob the server embeds: batch normalisation folded into each convolution, weights in half
precision, biases in single precision, and the mel filter bank as one contiguous run of weights per band.

`reference` prints the vectors for the server's synthetic test signal. It follows vibe.py step by step in numpy, with
the published single-precision weights and unfolded batch normalisation, so the test compares the blob and the Rust
spectrogram and network against the model as published.
"""

import json
from pathlib import Path
import struct
import sys

import numpy as np


MAGIC = b"PHVIBE\x00\x01"
HALF, SINGLE, INDEX = 1, 2, 3
STORAGE = {HALF: "<f2", SINGLE: "<f4", INDEX: "<u2"}
STAGES = 5
EPSILON = 1e-5

SR, N_FFT, HOP, N_MELS, CROP = 22050, 2048, 1024, 64, 256
BODY_FROM = int(30 * SR / HOP)
N_BODY = 4
DB_LOW, DB_HIGH = -50.0, 50.0

TEST_SECONDS = 70


def read_safetensors(path):
    raw = Path(path).read_bytes()
    size = struct.unpack("<Q", raw[:8])[0]
    header = json.loads(raw[8:8 + size])
    data = raw[8 + size:]
    tensors = {}
    for name, info in header.items():
        if name == "__metadata__" or info["dtype"] != "F32":
            continue

        start, end = info["data_offsets"]
        tensors[name] = np.frombuffer(data[start:end], "<f4").reshape(info["shape"])

    return tensors


def norm(tensors, prefix):
    return {key: tensors[f"{prefix}.{key}"] for key in ("weight", "bias", "running_mean", "running_var")}


# ------------------------------------------------------------------------------------------ the weights blob

def folded(weight, parameters):
    """A convolution followed by batch normalisation in evaluation mode, as one convolution with a bias."""
    scale = parameters["weight"].astype(np.float64) / np.sqrt(parameters["running_var"].astype(np.float64) + EPSILON)
    bias = parameters["bias"].astype(np.float64) - parameters["running_mean"].astype(np.float64) * scale

    return weight.astype(np.float64) * scale[:, None, None, None], bias


def tensor(name, kind, values):
    values = np.ascontiguousarray(values, STORAGE[kind])
    if not np.all(np.isfinite(values.astype(np.float64))):
        raise ValueError(f"{name} does not fit its storage type")

    header = bytes([len(name)]) + name.encode("ascii") + bytes([kind, values.ndim])

    return header + b"".join(struct.pack("<I", size) for size in values.shape) + values.tobytes()


def weights_blob(tensors, bank):
    entries = []

    def convolution(name, weight, parameters):
        weight, bias = folded(weight, parameters)
        entries.append(tensor(f"{name}.weight", HALF, weight))
        entries.append(tensor(f"{name}.bias", SINGLE, bias))

    convolution("stem", tensors["stem.0.weight"], norm(tensors, "stem.1"))
    for stage in range(STAGES):
        prefix = f"stages.{stage}"
        convolution(f"{prefix}.a", tensors[f"{prefix}.a.weight"], norm(tensors, f"{prefix}.na"))
        convolution(f"{prefix}.b", tensors[f"{prefix}.b.weight"], norm(tensors, f"{prefix}.nb"))
        if f"{prefix}.skip.weight" in tensors:
            entries.append(tensor(f"{prefix}.skip.weight", HALF, tensors[f"{prefix}.skip.weight"]))

    entries.append(tensor("embed.weight", HALF, tensors["embed.weight"]))
    entries.append(tensor("embed.bias", SINGLE, tensors["embed.bias"]))

    ranges, weights = [], []
    for band in bank:
        nonzero = np.nonzero(band)[0]
        start, end = int(nonzero[0]), int(nonzero[-1]) + 1
        if end - start != len(nonzero):
            raise ValueError("a mel band is not one contiguous run")

        ranges.append((start, end - start))
        weights.append(band[start:end])

    entries.append(tensor("mel.ranges", INDEX, np.array(ranges)))
    entries.append(tensor("mel.weights", SINGLE, np.concatenate(weights)))

    return MAGIC + struct.pack("<I", len(entries)) + b"".join(entries)


# ------------------------------------------------------------------------------------------ the reference vectors

def test_signal():
    """The server test's signal: 16-bit mono at 22.05 kHz, from integer arithmetic so Rust makes the same samples."""
    samples = np.empty(SR * TEST_SECONDS, np.int16)
    state = 1
    for i in range(len(samples)):
        state = (state * 1103515245 + 12345) % 2**31
        noise = (state >> 15) % 4096
        period = 40 + 13 * (i // (SR * 7))
        saw = (i % period) * 12000 // period - 6000
        burst = i % (SR // 2) < SR // 16
        value = saw + (noise * 4 - 8192 if burst else noise // 2 - 1024)
        samples[i] = max(-32768, min(32767, value))

    return samples.astype(np.float32) / np.float32(32768)


def excerpt_frames(n_frames, n_body=N_BODY):
    # As vibe.py.
    last = max(0, n_frames - CROP)
    first = min(BODY_FROM, last)
    frac = (np.arange(n_body) + 0.5) / n_body
    return [0] + [int(first + (last - first) * f) for f in frac]


def read_excerpt(signal, frame):
    # As vibe.py's _read_excerpt for a file already at 22.05 kHz, reading from an array instead of soundfile.
    sr = SR
    lo, n = frame * HOP - N_FFT // 2, (CROP - 1) * HOP + N_FFT
    margin = 2048
    a = int(np.floor(lo * sr / SR)) - margin
    b = int(np.ceil((lo + n) * sr / SR)) + margin
    pad_front = max(0, -a)
    y = signal[max(0, a):b]
    y = np.concatenate([np.zeros(pad_front, np.float32), y, np.zeros(max(0, (b - a) - pad_front - len(y)), np.float32)])
    skip = int(round(lo - a * SR / sr))
    y = y[skip:skip + n]
    return np.concatenate([y, np.zeros(max(0, n - len(y)), np.float32)])


def spectrogram(y, bank):
    # As vibe.py, with scipy's periodic Hann window written out.
    window = (0.5 - 0.5 * np.cos(2 * np.pi * np.arange(N_FFT) / N_FFT)).astype(np.float32)
    idx = np.arange(N_FFT)[None, :] + HOP * np.arange(CROP)[:, None]
    power = np.abs(np.fft.rfft(y[idx] * window, axis=1)) ** 2
    db = 10 * np.log10(power @ bank.T + 1e-10)
    return (np.clip((db - DB_LOW) / (DB_HIGH - DB_LOW), 0, 1) * 255).astype(np.uint8).T


def convolve(x, weight, stride=1):
    """torch.nn.Conv2d without bias, padding k // 2: x is [channels, height, width]."""
    k = weight.shape[-1]
    pad = k // 2
    channels, height, width = x.shape
    padded = np.pad(x, ((0, 0), (pad, pad), (pad, pad)))
    out_h, out_w = (height + 2 * pad - k) // stride + 1, (width + 2 * pad - k) // stride + 1
    columns = np.stack([padded[:, ky:ky + stride * (out_h - 1) + 1:stride, kx:kx + stride * (out_w - 1) + 1:stride]
                        for ky in range(k) for kx in range(k)], axis=1)
    return np.tensordot(weight.reshape(weight.shape[0], channels, k * k), columns, axes=([1, 2], [0, 1])).astype(np.float32)


def batch_norm(x, parameters):
    scale = parameters["weight"] / np.sqrt(parameters["running_var"] + np.float32(EPSILON))
    return (x - parameters["running_mean"][:, None, None]) * scale[:, None, None] + parameters["bias"][:, None, None]


def relu(x):
    return np.maximum(x, np.float32(0))


def network(tensors, mel):
    # As vibe.py's FacetNet(width=16, fast_stem=True) in evaluation mode.
    x = ((mel.astype(np.float32) / np.float32(255.0) - np.float32(0.5)) / np.float32(0.2))[None]
    x = relu(batch_norm(convolve(x, tensors["stem.0.weight"], stride=2), norm(tensors, "stem.1")))
    for stage in range(STAGES):
        prefix = f"stages.{stage}"
        y = relu(batch_norm(convolve(x, tensors[f"{prefix}.a.weight"]), norm(tensors, f"{prefix}.na")))
        y = batch_norm(convolve(y, tensors[f"{prefix}.b.weight"]), norm(tensors, f"{prefix}.nb"))
        skip = convolve(x, tensors[f"{prefix}.skip.weight"]) if f"{prefix}.skip.weight" in tensors else x
        x = relu(y + skip)
        if stage < 4:
            channels, height, width = x.shape
            x = x.reshape(channels, height // 2, 2, width // 2, 2).max(axis=(2, 4))

    pooled = np.concatenate([x.mean(axis=(1, 2)), x.max(axis=(1, 2))])
    z = (tensors["embed.weight"] @ pooled + tensors["embed.bias"]).astype(np.float32).reshape(9, 8)
    return (z / np.maximum(np.linalg.norm(z, axis=1, keepdims=True), 1e-12)).reshape(72)


def reference_vectors(tensors, bank):
    signal = test_signal()
    n_frames = int(len(signal) * SR / SR) // HOP + 1
    vectors = np.stack([network(tensors, spectrogram(read_excerpt(signal, frame), bank)) for frame in excerpt_frames(n_frames)])

    return vectors[0], vectors[1:].mean(0)


def rust_array(name, values):
    lines = [f"const {name}: [f32; 72] = ["]
    for row in range(0, 72, 8):
        lines.append("    " + ", ".join(f"{value:.6f}" for value in values[row:row + 8]) + ",")

    return "\n".join(lines + ["];"])


def main(arguments):
    if (arguments[:1], len(arguments)) not in ((["weights"], 3), (["reference"], 2)):
        sys.exit(__doc__)

    folder = Path(arguments[1])
    tensors = read_safetensors(folder / "vibe-small-v1.safetensors")
    bank = np.load(folder / "mel_bank.npy", allow_pickle=False)

    if arguments[0] == "weights":
        Path(arguments[2]).write_bytes(weights_blob(tensors, bank))
    else:
        opening, body = reference_vectors(tensors, bank)
        print(rust_array("REFERENCE_OPENING", opening))
        print(rust_array("REFERENCE_BODY", body))


if __name__ == "__main__":
    main(sys.argv[1:])
