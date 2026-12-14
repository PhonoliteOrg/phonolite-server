# VIBE v1 weights

`vibe-small-v1.bin` is the VIBE v1 embedding model in the form the server builds into its binary. The `vibe` module
reads it at compile time.

## Source

| Item | Value |
| --- | --- |
| Model | `vibe-small-v1` (0.62 million weights) |
| Repository | [adamuremek/vibe-v1](https://huggingface.co/adamuremek/vibe-v1) |
| Revision | `2b9f1251ebc5cc5ace67a2805a65a3526b1ef188` |
| `vibe-small-v1.safetensors` SHA-256 | `9674b078f6eb07b0a7706301604f27ed4ddfaae0016673fcca58455bf292cc80` |
| `mel_bank.npy` SHA-256 | `e63fbdc7af04a1f6b688cefcbe5886459cfed4aca66e76d87db2f9f792d2009a` |
| `vibe-small-v1.bin` SHA-256 | `91a0f20954ca3961d3da627091e4ef44c55f00bc6b6c79f488d9d77ddace0d46` |

The blob folds batch normalisation into each convolution, stores weights in half precision and biases in single
precision, and keeps the mel filter bank as one run of weights per band. `scripts/vibe_model.py` documents the layout.

## Regenerating

Download `vibe-small-v1.safetensors` and `mel_bank.npy` at the revision above into one folder, then run from the
repository root:

```text
python -I scripts/vibe_model.py weights FOLDER crates/server/resources/vibe/vibe-small-v1.bin
```

The script needs Python 3 and numpy. The embedding test in `crates/server/src/vibe/tests.rs` holds reference vectors
from `python -I scripts/vibe_model.py reference FOLDER`; regenerate those with the weights.

## Licence

Copyright (C) 2026 Adam Uremek. The model weights are licensed under the GNU Affero General Public License, version 3,
as stated in the model repository at the revision above.
