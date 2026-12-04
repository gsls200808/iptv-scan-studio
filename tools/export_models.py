"""把 videologo 训练包导出为 ONNX + 纯权重文件，供 Rust/Tauri 端推理。

在远端训练机执行（venv 内有 torch / transformers / ultralytics / onnxruntime）：
  cd /home/hello/videologo
  HF_HUB_CACHE=work/offline_portable/hf_cache venv/bin/python \
      /tmp/export_models.py --out work/onnx_export

产物：
  clip_vision.onnx   1x3x224x224 -> 1x512（已 L2 归一化）
  yolo_logo.onnx     1x3x640x640 -> 1x5x8400
  hier.onnx          1x3x64x192  -> 1x20 logits
  paid.onnx          1x3x64x192  -> 1x24 logits
  head_weight.f32 / head_bias.f32 / classvec.f32 / textvec.f32
  logo_meta.json
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path

import numpy as np
import torch
import torch.nn as nn


def _patch_onnx() -> None:
    """torch.onnx.export 会为元数据 import onnx；训练机没有该包，打桩跳过。"""
    import torch.onnx._internal.onnx_proto_utils as pu

    pu._add_onnxscript_fn = lambda proto, *a, **k: proto


def write_f32(path: Path, arr: np.ndarray) -> None:
    Path(path).write_bytes(np.ascontiguousarray(arr, dtype="<f4").tobytes())


def check_ort(path: Path, input_name: str, sample: np.ndarray):
    import onnxruntime as ort

    sess = ort.InferenceSession(str(path), providers=["CPUExecutionProvider"])
    got = sess.get_inputs()[0]
    out = sess.run(None, {input_name: sample})
    return {
        "input_shape": [int(v) if isinstance(v, int) else str(v) for v in got.shape],
        "output_shapes": [list(map(lambda v: int(v) if isinstance(v, int) else str(v), o.shape))
                          for o in sess.get_outputs()],
        "probe": [float(np.asarray(o).ravel()[0]) for o in out],
    }


def export_clip(pkg: dict, out: Path, verify_img: np.ndarray | None):
    from transformers import ChineseCLIPModel, ChineseCLIPProcessor

    cache = pkg["clip"]["cachedir"]
    name = pkg["clip"]["model"]
    model = ChineseCLIPModel.from_pretrained(name, cache_dir=cache, local_files_only=True)
    proc = ChineseCLIPProcessor.from_pretrained(name, cache_dir=cache, local_files_only=True)
    ip = proc.image_processor

    def as_dict(v, fallback_key):
        try:
            return {str(k): int(val) for k, val in dict(v).items()}
        except Exception:
            return {fallback_key: int(v)}

    size = getattr(ip, "size", {})
    crop = getattr(ip, "crop_size", {})
    meta = {
        "size": as_dict(size, "shortest_edge"),
        "crop_size": as_dict(crop, "height"),
        "mean": [float(v) for v in ip.image_mean],
        "std": [float(v) for v in ip.image_std],
        "resample": int(getattr(ip, "resample", 3)),
    }

    class Wrapper(nn.Module):
        def __init__(self, m):
            super().__init__()
            self.m = m

        def forward(self, pixel_values):
            out = self.m.vision_model(pixel_values=pixel_values)
            pooled = out.pooler_output
            emb = self.m.visual_projection(pooled)
            return emb / emb.norm(dim=-1, keepdim=True).clamp_min(1e-8)

    w = Wrapper(model)
    w.train(False)
    dummy = torch.zeros(1, 3, 224, 224)
    torch.onnx.export(w, dummy, str(out / "clip_vision.onnx"),
                      input_names=["pixel_values"], output_names=["embedding"],
                      dynamic_axes={"pixel_values": {0: "batch"}, "embedding": {0: "batch"}},
                      opset_version=14, do_constant_folding=True, dynamo=False)

    # 数值校验：ONNX 输出 vs PyTorch
    with torch.no_grad():
        ref = w(dummy).numpy()[0]
    import onnxruntime as ort

    sess = ort.InferenceSession(str(out / "clip_vision.onnx"), providers=["CPUExecutionProvider"])
    got = sess.run(None, {"pixel_values": dummy.numpy()})[0][0]
    err = float(np.abs(ref - got).max())
    print(f"[clip] max|diff|={err:.2e} dim={len(got)}", flush=True)
    if err > 1e-3:
        raise SystemExit("CLIP ONNX 数值偏差过大")

    if verify_img is not None:
        px = proc(images=[verify_img], return_tensors="pt")["pixel_values"].numpy()
        with torch.no_grad():
            r = w(torch.from_numpy(px)).numpy()
        g = sess.run(None, {"pixel_values": px})[0]
        print(f"[clip] real-image max|diff|={np.abs(r - g).max():.2e}", flush=True)
        # 动态 batch 校验
        px3 = np.repeat(px, 3, axis=0)
        g3 = sess.run(None, {"pixel_values": px3})[0]
        print(f"[clip] batch3 out={g3.shape} max|diff|={np.abs(g3[0] - g[0]).max():.2e}", flush=True)
    return meta


def export_yolo(pkg: dict, out: Path, verify_frame: np.ndarray | None):
    from ultralytics import YOLO

    weights = out / "best.pt"
    weights.write_bytes(pkg["yolo_weights_bytes"])
    y = YOLO(str(weights))
    det = y.model
    det.train(False)
    det.model[-1].export = True
    det.model[-1].format = "onnx"
    dummy = torch.zeros(1, 3, 640, 640)
    torch.onnx.export(det, dummy, str(out / "yolo_logo.onnx"),
                      input_names=["images"], output_names=["output0"],
                      opset_version=12, do_constant_folding=True, dynamo=False)
    info = check_ort(out / "yolo_logo.onnx", "images", dummy.numpy())
    print(f"[yolo] out={info['output_shapes']}", flush=True)

    # 用真实帧对比：ultralytics 预处理结果 vs 导出 ONNX 输出
    if verify_frame is not None:
        from ultralytics.data.augment import LetterBox

        lb = LetterBox((640, 640), auto=False, scaleup=True)
        im = lb(image=verify_frame.copy())
        x = im[:, :, ::-1].transpose(2, 0, 1)[None].astype(np.float32) / 255.0
        with torch.no_grad():
            ref = det(torch.from_numpy(x))[0].numpy()
        import onnxruntime as ort

        sess = ort.InferenceSession(str(out / "yolo_logo.onnx"),
                                    providers=["CPUExecutionProvider"])
        got = sess.run(None, {"images": x})[0][0]
        print(f"[yolo] real-frame max|diff|={np.abs(ref - got).max():.2e}", flush=True)
    return {"imgsz": 640, "nc": int(det.model[-1].nc)}


def export_cnn(state: dict, nclass: int, shape, dst: Path) -> None:
    import torchvision

    net = torchvision.models.mobilenet_v2(weights=None)
    net.classifier = nn.Sequential(nn.Dropout(0.25), nn.Linear(net.last_channel, nclass))
    net.load_state_dict(state)
    net.train(False)
    dummy = torch.zeros(1, 3, shape[0], shape[1])
    torch.onnx.export(net, dummy, str(dst), input_names=["input"], output_names=["logits"],
                      opset_version=12, do_constant_folding=True, dynamo=False)
    info = check_ort(dst, "input", dummy.numpy())
    print(f"[cnn] {dst.name} out={info['output_shapes']}", flush=True)


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--pkg", default="work/full_train/model/videologo.pt")
    ap.add_argument("--out", default="work/onnx_export")
    ap.add_argument("--frames", default="work/ln_eval_frames_p0p1")
    args = ap.parse_args()

    _patch_onnx()
    root = Path(".").resolve()
    pkg = torch.load(str(root / args.pkg), map_location="cpu", weights_only=False)
    out = root / args.out
    out.mkdir(parents=True, exist_ok=True)
    classes = list(pkg["classes"])
    print(f"[pkg] {len(classes)} classes, created_at={pkg.get('created_at')}", flush=True)

    verify_img = None
    verify_frame = None
    fdir = root / args.frames
    if fdir.exists():
        cands = sorted(fdir.glob("*/*.jpg"))
        if cands:
            import cv2
            from PIL import Image

            frame = cv2.imread(str(cands[0]))
            verify_frame = frame
            verify_img = Image.fromarray(frame[:, :, ::-1])

    clip_meta = export_clip(pkg, out, verify_img)
    yolo_meta = export_yolo(pkg, out, verify_frame)

    hier = pkg["hier"]
    hsize = hier["size"] if isinstance(hier["size"], (list, tuple)) else [int(hier["size"]), int(hier["size"])]
    export_cnn(hier["state_dict"], len(hier["classes"]), hsize, out / "hier.onnx")
    paid = pkg["paid"]
    psize = paid["size"] if isinstance(paid["size"], (list, tuple)) else [int(paid["size"]), int(paid["size"])]
    export_cnn(paid["state_dict"], len(paid["classes"]), psize, out / "paid.onnx")

    head = pkg["head_state_dict"]
    write_f32(out / "head_weight.f32", np.asarray(head["weight"], dtype=np.float32))
    write_f32(out / "head_bias.f32", np.asarray(head["bias"], dtype=np.float32))
    write_f32(out / "classvec.f32", np.asarray(pkg["classvectors"], dtype=np.float32))
    write_f32(out / "textvec.f32", np.asarray(pkg["textvectors"], dtype=np.float32))

    hcls = list(hier["classes"])
    pcls = list(paid["classes"])
    meta = {
        "format_version": 1,
        "created_at": str(pkg.get("created_at")),
        "classes": classes,
        "embed_dim": int(pkg["clip"]["embeddim"]),
        "image": clip_meta,
        "fusion": pkg["fusion"],
        "thresholds": pkg["thresholds"],
        "yolo": {
            **yolo_meta,
            "imgsz": 640,
            "conf": 0.35,
            "aspect": [1.2, 8.0],
            "area": [0.0003, 0.15],
            "relax_conf": 0.08,
            "relax_aspect_min": 0.55,
            "relax_area_min": 0.0002,
            "relax_region": 0.45,
            "relax_extra_prob": 0.03,
            "cluster_iou": 0.3,
            "min_frames": 2,
            "pad": [0.04, 0.04, 0.04, 0.04],
        },
        "hier": {
            "enable": bool(hier.get("enabled")),
            "size": hsize,
            "classes": hcls,
            "cctv_cols": [i for i, c in enumerate(hcls) if c != "__neg__"],
            "neg_col": next((i for i, c in enumerate(hcls) if c == "__neg__"), None),
            "box_expand": dict(hier.get("box_expand") or {}),
            "tau_gate": 0.83,
            "resolve_tau": 0.95,
            "resolve_conf": 0.90,
            "resolve_margin": 0.50,
        },
        "paid": {
            "enable": True,
            "size": psize,
            "classes": pcls,
            "classes_paid": [c for c in pcls if c != "__neg__"],
            "neg_col": next((i for i, c in enumerate(pcls) if c == "__neg__"), None),
            "box_expand": dict(paid.get("box_expand") or {}),
            "mode": str(paid.get("mode") or "down"),
            "prep": str(paid.get("prep") or "none"),
            "geom": dict(paid.get("geom") or {}),
            "gate": dict(paid.get("gate") or {}),
            "text": dict(paid.get("text") or {}),
        },
        "corner": dict(pkg.get("corner") or {}),
        "cetv": {"min_score": 0.80, "exact_score": 0.95},
        "browser_ua": (
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 "
            "(KHTML, like Gecko) Chrome/157.0.0.0 Safari/537.36"
        ),
    }
    (out / "logo_meta.json").write_text(json.dumps(meta, ensure_ascii=False, indent=1),
                                       encoding="utf-8")
    for f in sorted(out.iterdir()):
        print(f"{f.name}\t{f.stat().st_size / 1e6:.1f} MB", flush=True)
    print("[done]", flush=True)


if __name__ == "__main__":
    main()
