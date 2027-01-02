# OCR models

`ppocrv6-small/` contains the PP-OCRv6 small detection and recognition ONNX
models plus the recognition character dictionary.  The files are compiled into
`hywoa.exe` with `include_bytes!`; the OCR subprocess never reads model files
from disk.

- Detection: `PaddlePaddle/PP-OCRv6_small_det_onnx`
- Recognition: `PaddlePaddle/PP-OCRv6_small_rec_onnx`
- Downloaded from the official Hugging Face repositories via `hf-mirror.com`
- Source date: 2026-12-30
- Detection ONNX: 9,880,512 bytes
- Recognition ONNX: 21,159,378 bytes
- Dictionary: 18,709 entries including the CTC space class

The dictionary is extracted from the recognition model's `inference.yml`
`PostProcess.character_dict`.  PaddleOCR appends one literal-space class at
inference time; because `paddleocr_rs_onnx` does not, a trailing space entry is
included in `rec/dict.txt`.  Without it, OCR output loses all spaces.

PaddleOCR and these models are distributed under the Apache License 2.0.
See <https://github.com/PaddlePaddle/PaddleOCR> for upstream source and
license information.
