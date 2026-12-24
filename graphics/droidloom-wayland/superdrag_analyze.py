#!/usr/bin/env python3
# Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later
"""Locate the text or image under a long-press in a Droidloom window screenshot.

Called by the Wayland presenter for touches that may become a system drag.
The Android application itself is never queried: many chat applications hide
their view tree from accessibility services, so the screenshot is the source
of truth.  Output is a single JSON object on stdout.

argv: <screenshot.png> <normalized-x> <normalized-y> <output-image.png>
"""
import base64
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile

from PIL import Image

np = None


def ensure_numpy():
    global np
    if np is None:
        import numpy as np_module
        np = np_module


def open_image(path):
    ensure_numpy()
    with Image.open(path) as image:
        return np.asarray(image.convert("RGB"), dtype=np.uint8)


def png_base64(image, max_side):
    ensure_numpy()
    h, w = image.shape[:2]
    if h <= 0 or w <= 0:
        return None
    picture = Image.fromarray(image)
    if max(h, w) > max_side:
        scale = float(max_side) / float(max(h, w))
        picture = picture.resize(
            (max(1, int(round(w * scale))), max(1, int(round(h * scale)))),
            Image.Resampling.LANCZOS,
        )
    output = io.BytesIO()
    picture.save(output, format="PNG", optimize=True)
    return base64.b64encode(output.getvalue()).decode("ascii")


def preview_base64(image, max_side):
    w, h = image.size
    if h <= 0 or w <= 0:
        return None
    picture = image
    if max(h, w) > max_side:
        scale = float(max_side) / float(max(h, w))
        picture = picture.resize(
            (max(1, int(round(w * scale))), max(1, int(round(h * scale)))),
            Image.Resampling.LANCZOS,
        )
    output = io.BytesIO()
    picture.save(output, format="PNG", optimize=True)
    return base64.b64encode(output.getvalue()).decode("ascii")


def tesseract_text(image, psm):
    binary = shutil.which("tesseract")
    if binary is None:
        return ""
    with tempfile.NamedTemporaryFile(suffix=".png", delete=False) as handle:
        path = handle.name
    try:
        Image.fromarray(image).save(path, format="PNG")
        output = subprocess.run(
            [binary, path, "stdout", "-l", "chi_sim+eng", "--psm", str(psm)],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=8, check=False,
        ).stdout.decode("utf-8", "replace")
        return output.strip()
    finally:
        try:
            os.unlink(path)
        except OSError:
            pass


def ocr_bubble(crop):
    """OCR a solid-colour bubble by subtracting its dominant fill colour."""
    ensure_numpy()
    if crop.size == 0:
        return ""
    pixels = crop.reshape(-1, 3)
    quantized = (pixels // 8) * 8
    values, counts = np.unique(quantized, axis=0, return_counts=True)
    mode = values[int(np.argmax(counts))]
    near = np.linalg.norm(pixels.astype(np.int16) - mode.astype(np.int16), axis=1) < 25
    if np.any(near):
        dominant = np.median(pixels[near], axis=0)
    else:
        dominant = mode.astype(np.float64)
    distance = np.linalg.norm(crop.astype(np.int16) - dominant.astype(np.int16), axis=2)
    height, width = distance.shape
    threshold = max(14.0, min(32.0, float(distance.max()) * 0.12))
    mask = (distance > threshold).astype(np.uint8)
    if mask.sum() == 0:
        return ""
    output = np.where(mask[..., None] > 0, 0, 255).astype(np.uint8).repeat(3, axis=2)
    scale = 2 if height < 600 else 1
    if scale > 1:
        picture = Image.fromarray(output).resize(
            (width * scale, height * scale), Image.Resampling.NEAREST
        )
        output = np.asarray(picture, dtype=np.uint8)
    text = tesseract_text(output, 6)
    if not text:
        text = tesseract_text(output, 11)
    lines = []
    for line in text.splitlines():
        line = line.strip()
        # Rounded bubble tails sometimes look like punctuation to tesseract.
        line = line.strip("{}|｜_")
        if line:
            lines.append(line)
    # Bubble text wraps visually. Rejoin wrapped lines instead of importing a
    # newline that was never part of the selected message.
    joined = []
    for line in lines:
        if not joined:
            joined.append(line)
            continue
        previous = joined[-1]
        if previous.endswith("-") or _cjk(previous[-1]) or _cjk(line[0]):
            joined[-1] = previous + line
        else:
            joined[-1] = previous + " " + line
    return " ".join(joined).strip()


def _cjk(character):
    return "\u2e80" <= character <= "\u9fff" or "\uf900" <= character <= "\ufaff"


def morphology(mask, size, maximum):
    ensure_numpy()
    from PIL import ImageFilter
    picture = Image.fromarray(mask)
    filt = ImageFilter.MaxFilter(size) if maximum else ImageFilter.MinFilter(size)
    for _ in range(2 if maximum else 1):
        picture = picture.filter(filt)
    return np.asarray(picture, dtype=np.uint8)


def components(mask):
    """Return connected component boxes/areas for a boolean mask using row runs."""
    height, width = mask.shape
    parents = []
    boxes = []  # [min_x, min_y, max_x, max_y, area]
    previous = []
    for y in range(height):
        row = mask[y]
        if not row.any():
            previous = []
            continue
        changes = np.flatnonzero(np.diff(np.concatenate(([False], row, [False]))))
        runs = []
        for index in range(0, len(changes), 2):
            x0 = int(changes[index])
            x1 = int(changes[index + 1]) - 1
            root = len(parents)
            parents.append(root)
            boxes.append([x0, y, x1, y, x1 - x0 + 1])
            # Merge with overlapping runs from the previous row.
            for px0, px1, proot in previous:
                if px1 < x0:
                    continue
                if px0 > x1:
                    break
                while parents[root] != root:
                    root = parents[root]
                while parents[proot] != proot:
                    proot = parents[proot]
                if root != proot:
                    if root < proot:
                        parents[proot] = root
                    else:
                        parents[root] = proot
                        root = proot
            runs.append((x0, x1, root))
        previous = runs
    merged = {}
    for index, box in enumerate(boxes):
        root = index
        while parents[root] != root:
            parents[root] = parents[parents[root]]
            root = parents[root]
        if root not in merged:
            merged[root] = box[:]
        else:
            m = merged[root]
            m[0] = min(m[0], box[0])
            m[1] = min(m[1], box[1])
            m[2] = max(m[2], box[2])
            m[3] = max(m[3], box[3])
            m[4] += box[4]
    return [(b[0], b[1], b[2] - b[0] + 1, b[3] - b[1] + 1, b[4]) for b in merged.values()]


def detect_component(image, px, py):
    ensure_numpy()
    height, width = image.shape[:2]
    samples = []
    y0 = max(0, py - height // 12)
    y1 = min(height, py + height // 12)
    for strip in (image[y0:y1, 0:min(30, width)], image[y0:y1, max(0, width - 30):width]):
        if strip.size:
            samples.append(strip.reshape(-1, 3))
    if not samples:
        return None
    sample = np.concatenate(samples, axis=0)
    background = np.median(sample, axis=0)
    # Work on a downscaled screenshot: components stay well separated and the
    # search becomes fast enough for a long-press interaction.
    factor = max(1, max(width, height) // 512)
    if factor > 1:
        thumb = Image.fromarray(image).resize(
            (max(1, width // factor), max(1, height // factor)),
            Image.Resampling.BOX,
        )
        small = np.asarray(thumb, dtype=np.uint8)
    else:
        small = image
    sh, sw = small.shape[:2]
    spx = int(round(px * sw / float(width)))
    spy = int(round(py * sh / float(height)))
    distance = np.linalg.norm(small.astype(np.int16) - background.astype(np.int16), axis=2)
    mask = (distance > 18).astype(np.uint8) * 255
    kernel_side = max(3, int(round(min(sw, sh) * 0.004)))
    if kernel_side % 2 == 0:
        kernel_side += 1
    mask = morphology(mask, kernel_side, True)
    mask = morphology(mask, 3, False)
    best = None
    best_distance = None
    for x, y, w, h, area in components(mask > 127):
        if area < 500.0 * (sw / float(width)) * (sh / float(height)):
            continue
        dx = max(x - spx, 0, spx - (x + w - 1))
        dy = max(y - spy, 0, spy - (y + h - 1))
        dist = (dx * dx + dy * dy) ** 0.5
        if dist > 80.0 * (max(sw, sh) / float(max(width, height))):
            continue
        if dist < 3 and area >= 500:
            dist = 0
        if best is None or dist < best_distance or (dist == best_distance and area > best[4]):
            best = (x, y, w, h, area)
            best_distance = dist
    if best is None:
        return None
    x, y, w, h, area = best
    x0 = int(round(x * width / float(sw)))
    y0 = int(round(y * height / float(sh)))
    x1 = int(round((x + w) * width / float(sw)))
    y1 = int(round((y + h) * height / float(sh)))
    x0 = max(0, min(width - 1, x0))
    y0 = max(0, min(height - 1, y0))
    x1 = max(x0 + 1, min(width, x1))
    y1 = max(y0 + 1, min(height, y1))
    full_area = int(round(area * (width / float(sw)) * (height / float(sh))))
    return (x0, y0, x1 - x0, y1 - y0, full_area)

def crop_from_hint(width, height, bounds):
    left, top, right, bottom = bounds
    left = min(1.0, max(0.0, left))
    top = min(1.0, max(0.0, top))
    right = min(1.0, max(0.0, right))
    bottom = min(1.0, max(0.0, bottom))
    x0 = int(round(left * width))
    y0 = int(round(top * height))
    x1 = int(round(right * width))
    y1 = int(round(bottom * height))
    x0 = max(0, min(width - 1, x0))
    y0 = max(0, min(height - 1, y0))
    x1 = max(x0 + 1, min(width, x1))
    y1 = max(y0 + 1, min(height, y1))
    return x0, y0, x1 - x0, y1 - y0


def analyze(path, nx, ny, output_image, hint_kind=None, hint_bounds=None):
    if hint_kind in ("text", "image") and hint_bounds is not None:
        with Image.open(path) as source:
            picture = source.convert("RGB")
        width, height = picture.size
        if height >= 64 and width >= 64:
            x, y, w, h = crop_from_hint(width, height, hint_bounds)
            if w >= 16 and h >= 16 and not (w > width * 0.92 and h > height * 0.85):
                crop = picture.crop((x, y, x + w, y + h))
                preview = preview_base64(crop, 180)
                if hint_kind == "image":
                    crop.save(output_image, format="PNG")
                    return {"kind": "image", "preview_b64": preview}
                return {"kind": "text", "preview_b64": preview}
    image = open_image(path)
    height, width = image.shape[:2]
    if height < 64 or width < 64:
        return {"kind": "none", "error": "small-window"}
    if hint_kind in ("text", "image") and hint_bounds is not None:
        x, y, w, h = crop_from_hint(width, height, hint_bounds)
        if w >= 16 and h >= 16 and not (w > width * 0.92 and h > height * 0.85):
            crop = image[y:y + h, x:x + w]
            preview = png_base64(crop, 180)
            if hint_kind == "image":
                Image.fromarray(crop).save(output_image, format="PNG")
                return {"kind": "image", "preview_b64": preview}
            return {"kind": "text", "preview_b64": preview}
    nx = min(1.0, max(0.0, float(nx)))
    ny = min(1.0, max(0.0, float(ny)))
    px = int(round(nx * width))
    py = int(round(ny * height))
    component = detect_component(image, px, py)
    if component is None:
        return {"kind": "none", "reason": "no-component"}
    x, y, w, h, area = component
    if w < width * 0.12 or h < height * 0.035:
        return {"kind": "none", "reason": "small-component"}
    if w > width * 0.92 and h > height * 0.85:
        return {"kind": "none", "reason": "whole-window"}
    crop = image[y:y + h, x:x + w]
    height_ratio = h / float(height)
    width_ratio = w / float(width)
    fill = area / float(max(1, w * h))
    text = ""
    if height_ratio < 0.22 and fill > 0.45 and width_ratio > 0.10:
        text = ocr_bubble(crop)
    preview = png_base64(crop, 180)
    if text:
        return {
            "kind": "text",
            "text": text,
            "preview_b64": preview,
        }
    if width_ratio < 0.25 and height_ratio < 0.12:
        # Small squareish avatar/icon: not content the user meant to drag.
        if 0.55 <= (w / float(h)) <= 1.8:
            return {"kind": "none", "reason": "icon"}
    Image.fromarray(crop).save(output_image, format="PNG")
    return {
        "kind": "image",
        "preview_b64": preview,
    }


def main():
    args = sys.argv[1:]
    positional = []
    hint_kind = None
    hint_bounds = None
    index = 0
    while index < len(args):
        if args[index] == "--hint-kind" and index + 1 < len(args):
            hint_kind = args[index + 1]
            index += 2
        elif args[index] == "--hint-bounds" and index + 1 < len(args):
            try:
                hint_bounds = tuple(float(value) for value in args[index + 1].split(","))
                if len(hint_bounds) != 4:
                    hint_bounds = None
            except ValueError:
                hint_bounds = None
            index += 2
        else:
            positional.append(args[index])
            index += 1
    if len(positional) != 4:
        print(json.dumps({"kind": "none", "error": "usage"}))
        return 2
    try:
        result = analyze(positional[0], positional[1], positional[2], positional[3],
                         hint_kind, hint_bounds)
    except Exception as error:  # keep the presenter alive on odd screenshots
        result = {"kind": "none", "error": type(error).__name__}
    print(json.dumps(result, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    sys.exit(main())
