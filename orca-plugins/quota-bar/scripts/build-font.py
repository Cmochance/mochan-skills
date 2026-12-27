#!/usr/bin/env python3
"""Offline brand vector icon font generator & verifier for orca-plugins/quota-bar.

Builds a minimal TrueType-outline WOFF1 font (`provider-icons.woff`) containing
five Unicode Private Use Area (PUA) glyphs:

  - U+E900: Antigravity (antigravity.svg, lobehub/lobe-icons, MIT)
  - U+E901: OpenAI Codex (codex.svg, lobehub/lobe-icons, MIT)
  - U+E902: Kiro (kiro.svg, lobehub/lobe-icons, MIT)
  - U+E903: OpenCode (opencode.svg, lobehub/lobe-icons, MIT)
  - U+E904: E2B (E2BSquareBadge inner glyph, e2b-dev/dashboard@18e935b, Apache-2.0;
            modified via coordinate scaling, y-flip, and cubic-to-quadratic conversion;
            full Apache-2.0 text shipped in orca-plugins/mochan-bar/plugin/LICENSE-APACHE-2.0)

No ASCII, digit, or CJK glyphs are included so Orca's IDE font fallback chain
(`Geist, QuotaBarIcons (local.mochan-bar)`) renders normal UI text with Geist.
Runtime and CI do not depend on Python; the generated `.woff` is committed.
"""

from __future__ import annotations

import argparse
import base64
import re
import array
import io
import os
import sys
from pathlib import Path

from fontTools.fontBuilder import FontBuilder
from fontTools.pens.cu2quPen import Cu2QuPen
from fontTools.pens.recordingPen import RecordingPen
from fontTools.pens.transformPen import TransformPen
from fontTools.pens.ttGlyphPen import TTGlyphPen
from fontTools.svgLib.path import parse_path
from fontTools.ttLib import TTFont

FAMILY_NAME = "QuotaBarIcons"
STYLE_NAME = "Regular"
UNITS_PER_EM = 1000
ASCENDER = 950
DESCENDER = -250
LINE_GAP = 0
ICON_ADVANCE = 1000
SPACE_ADVANCE = 250
TARGET_BOX = 840.0
OFFSET_X = 80.0
OFFSET_Y = -60.0
WOFF1_TT_MAGIC = b"wOFF\x00\x01\x00\x00"
DETERMINISTIC_MAC_EPOCH = 3848400000  # Fixed timestamp for reproducible builds

# Tuple format: (codepoint, glyph_name, svg_path_d, expected_contours, view_box_size)
# - U+E900..U+E903: lobehub/lobe-icons (MIT), viewBox="0 0 24 24"
# - U+E904: e2b-dev/dashboard@18e935b src/ui/brand.tsx E2BSquareBadge (Apache-2.0), viewBox="0 0 20 20"
ICON_SPECS: list[tuple[int, str, str, int, float]] = [
    (
        0xE900,
        "antigravity",
        "M21.751 22.607c1.34 1.005 3.35.335 1.508-1.508C17.73 15.74 18.904 1 12.037 1 5.17 1 6.342 15.74.815 21.1c-2.01 2.009.167 2.511 1.507 1.506 5.192-3.517 4.857-9.714 9.715-9.714 4.857 0 4.522 6.197 9.714 9.715z",
        1,
        24.0,
    ),
    (
        0xE901,
        "codex",
        "M8.086.457a6.105 6.105 0 013.046-.415c1.333.153 2.521.72 3.564 1.7a.117.117 0 00.107.029c1.408-.346 2.762-.224 4.061.366l.063.03.154.076c1.357.703 2.33 1.77 2.918 3.198.278.679.418 1.388.421 2.126a5.655 5.655 0 01-.18 1.631.167.167 0 00.04.155 5.982 5.982 0 011.578 2.891c.385 1.901-.01 3.615-1.183 5.14l-.182.22a6.063 6.063 0 01-2.934 1.851.162.162 0 00-.108.102c-.255.736-.511 1.364-.987 1.992-1.199 1.582-2.962 2.462-4.948 2.451-1.583-.008-2.986-.587-4.21-1.736a.145.145 0 00-.14-.032c-.518.167-1.04.191-1.604.185a5.924 5.924 0 01-2.595-.622 6.058 6.058 0 01-2.146-1.781c-.203-.269-.404-.522-.551-.821a7.74 7.74 0 01-.495-1.283 6.11 6.11 0 01-.017-3.064.166.166 0 00.008-.074.115.115 0 00-.037-.064 5.958 5.958 0 01-1.38-2.202 5.196 5.196 0 01-.333-1.589 6.915 6.915 0 01.188-2.132c.45-1.484 1.309-2.648 2.577-3.493.282-.188.55-.334.802-.438.286-.12.573-.22.861-.304a.129.129 0 00.087-.087A6.016 6.016 0 015.635 2.31C6.315 1.464 7.132.846 8.086.457zm-.804 7.85a.848.848 0 00-1.473.842l1.694 2.965-1.688 2.848a.849.849 0 001.46.864l1.94-3.272a.849.849 0 00.007-.854l-1.94-3.393zm5.446 6.24a.849.849 0 000 1.695h4.848a.849.849 0 000-1.696h-4.848z",
        3,
        24.0,
    ),
    (
        0xE902,
        "kiro",
        "M4.594 6.677C6.67-2.226 18.746-2.211 21.16 6.632c.353 1.297 1.725 7.582-1.673 13.747-1.545 2.797-5.841 5.49-6.99 1.883C8.6 25.477 3.315 24.1 5.789 18.609l-.318.143c-3.57 1.305-3.863-1.208-3.173-2.513.45-.84.727-1.335.937-1.897.353-.975.458-1.568.593-2.498.27-1.837.277-3.607.765-5.167zm8.37.01a.92.92 0 00-.81.428c-.217.323-.33.825-.33 1.462 0 .705.15 1.89 1.14 1.89h.008c.757 0 1.214-.705 1.214-1.89 0-.622-.127-1.125-.367-1.455a1.014 1.014 0 00-.855-.435zm4.08 0a.92.92 0 00-.81.428c-.217.323-.33.825-.33 1.462 0 .705.15 1.89 1.14 1.89h.008c.757 0 1.215-.705 1.215-1.89 0-.622-.128-1.125-.368-1.455a1.014 1.014 0 00-.855-.435z",
        3,
        24.0,
    ),
    (
        0xE903,
        "opencode",
        "M16 6H8v12h8V6zm4 16H4V2h16v20z",
        2,
        24.0,
    ),
    (
        0xE904,
        "e2b",
        "M16.6843 4V7.16433H6.71704C6.41211 7.16444 6.16433 7.41209 6.16433 7.71704V7.955C6.16433 8.25995 6.41211 8.5076 6.71704 8.50771H16.6843V11.672H6.71704C6.41211 11.6722 6.16433 11.9198 6.16433 12.2248V12.4627C6.16442 12.7676 6.41216 13.0145 6.71704 13.0146H16.6843V16.1797H5.11568C3.9473 16.1795 3.00001 15.2317 3 14.0632V6.11568C3.00019 4.94737 3.9474 4.00029 5.11568 4H16.6843Z",
        1,
        20.0,
    ),
]


def signed_area(pts: list[tuple[int, int]]) -> float:
    """Shoelace formula in y-up coordinates: negative = CW (outer), positive = CCW (hole)."""
    n = len(pts)
    if n < 3:
        return 0.0
    total = 0.0
    for i in range(n):
        x1, y1 = pts[i]
        x2, y2 = pts[(i + 1) % n]
        total += float(x1 * y2 - x2 * y1)
    return 0.5 * total


def contour_bbox(pts: list[tuple[int, int]]) -> tuple[int, int, int, int]:
    xs = [p[0] for p in pts]
    ys = [p[1] for p in pts]
    return (min(xs), min(ys), max(xs), max(ys))


def bbox_strictly_contains(
    outer: tuple[int, int, int, int], inner: tuple[int, int, int, int]
) -> bool:
    return (
        outer[0] <= inner[0]
        and outer[1] <= inner[1]
        and outer[2] >= inner[2]
        and outer[3] >= inner[3]
        and outer != inner
    )


def normalize_tt_glyph_winding(glyph) -> None:
    """Ensure outer contours are CW (signed_area < 0) and inner holes are CCW (> 0)."""
    if glyph.numberOfContours <= 0:
        return
    ends = list(glyph.endPtsOfContours)
    coords = list(glyph.coordinates)
    flags = list(glyph.flags)

    ranges: list[tuple[int, int]] = []
    start = 0
    for end in ends:
        ranges.append((start, end + 1))
        start = end + 1

    bboxes = [contour_bbox([(int(x), int(y)) for (x, y) in coords[s:e]]) for (s, e) in ranges]
    areas = [signed_area([(int(x), int(y)) for (x, y) in coords[s:e]]) for (s, e) in ranges]

    for idx, (s, e) in enumerate(ranges):
        depth = 0
        for other_idx, other_box in enumerate(bboxes):
            if other_idx == idx:
                continue
            if bbox_strictly_contains(other_box, bboxes[idx]) and abs(areas[other_idx]) > abs(
                areas[idx]
            ):
                depth += 1
        want_cw = (depth % 2) == 0
        is_cw = areas[idx] < 0.0
        if want_cw != is_cw:
            seg_coords = coords[s:e]
            seg_flags = flags[s:e]
            # Keep first point anchored if possible, reverse remaining points for standard TT winding flip
            coords[s:e] = [seg_coords[0]] + list(reversed(seg_coords[1:]))
            flags[s:e] = [seg_flags[0]] + list(reversed(seg_flags[1:]))

    glyph.coordinates = type(glyph.coordinates)(coords)
    glyph.flags = array.array("B", flags)


def build_svg_glyph(path_d: str, view_box: float = 24.0):
    """Parse SVG path (viewBox 0 0 view_box view_box), transform to font EM box, convert cubic->quadratic."""
    rec = RecordingPen()
    scale = TARGET_BOX / view_box
    affine = (scale, 0.0, 0.0, -scale, OFFSET_X, view_box * scale + OFFSET_Y)
    tpen = TransformPen(rec, affine)
    parse_path(path_d, tpen)

    tt_pen = TTGlyphPen(None)
    cu2qu_pen = Cu2QuPen(tt_pen, max_err=1.0, reverse_direction=False)
    rec.replay(cu2qu_pen)

    glyph = tt_pen.glyph()
    # Round coordinates cleanly to integers and normalize winding for TrueType nonzero fill.
    glyph.coordinates = type(glyph.coordinates)(
        [(int(round(x)), int(round(y))) for (x, y) in glyph.coordinates]
    )
    normalize_tt_glyph_winding(glyph)
    glyph.recalcBounds(None)
    return glyph


def build_notdef_glyph():
    """Minimal empty-box .notdef glyph."""
    pen = TTGlyphPen(None)
    pen.moveTo((100, 0))
    pen.lineTo((100, 700))
    pen.lineTo((500, 700))
    pen.lineTo((500, 0))
    pen.closePath()
    pen.moveTo((160, 60))
    pen.lineTo((440, 60))
    pen.lineTo((440, 640))
    pen.lineTo((160, 640))
    pen.closePath()
    glyph = pen.glyph()
    glyph.recalcBounds(None)
    return glyph


def build_woff_bytes() -> bytes:
    """Compile deterministic WOFF1 bytes in memory."""
    fb = FontBuilder(UNITS_PER_EM, isTTF=True)
    glyph_order = [".notdef", "space"] + [name for (_, name, _, _, _) in ICON_SPECS]
    fb.setupGlyphOrder(glyph_order)

    cmap = {0x0020: "space"}
    for cp, name, _, _, _ in ICON_SPECS:
        cmap[cp] = name
    fb.setupCharacterMap(cmap)

    glyf_map = {
        ".notdef": build_notdef_glyph(),
        "space": TTGlyphPen(None).glyph(),
    }
    for _, name, path_d, _, view_box in ICON_SPECS:
        glyf_map[name] = build_svg_glyph(path_d, view_box)
    fb.setupGlyf(glyf_map)

    metrics = {
        ".notdef": (600, 100),
        "space": (SPACE_ADVANCE, 0),
    }
    for _, name, _, _, _ in ICON_SPECS:
        g = glyf_map[name]
        lsb = int(getattr(g, "xMin", 0))
        metrics[name] = (ICON_ADVANCE, lsb)
    fb.setupHorizontalMetrics(metrics)

    fb.setupHorizontalHeader(ascent=ASCENDER, descent=DESCENDER, lineGap=LINE_GAP)
    fb.setupNameTable(
        {
            "familyName": FAMILY_NAME,
            "styleName": STYLE_NAME,
            "uniqueFontIdentifier": f"1.000;MOCH;{FAMILY_NAME}-{STYLE_NAME}",
            "fullName": f"{FAMILY_NAME} {STYLE_NAME}",
            "version": "Version 1.000",
            "psName": f"{FAMILY_NAME}-{STYLE_NAME}",
            "licenseDescription": "MIT (U+E900..U+E903 lobehub/lobe-icons) + Apache-2.0 (U+E904 e2b-dev/dashboard)",
        }
    )
    fb.setupOS2(
        sTypoAscender=ASCENDER,
        sTypoDescender=DESCENDER,
        sTypoLineGap=LINE_GAP,
        usWinAscent=ASCENDER,
        usWinDescent=abs(DESCENDER),
        sxHeight=500,
        sCapHeight=700,
        fsType=0,
    )
    fb.setupPost()

    font = fb.font
    font["head"].created = DETERMINISTIC_MAC_EPOCH
    font["head"].modified = DETERMINISTIC_MAC_EPOCH
    font.flavor = "woff"

    buf = io.BytesIO()
    font.save(buf)
    return buf.getvalue()


def verify_woff_file(font_path: Path) -> list[str]:
    errors: list[str] = []
    if not font_path.is_file():
        return [f"font file missing: {font_path}"]

    disk_bytes = font_path.read_bytes()
    if len(disk_bytes) < 8 or disk_bytes[:8] != WOFF1_TT_MAGIC:
        errors.append(
            f"invalid WOFF1 TrueType magic header: got {disk_bytes[:8].hex()}, expected {WOFF1_TT_MAGIC.hex()}"
        )
        return errors

    expected_bytes = build_woff_bytes()
    if disk_bytes != expected_bytes:
        errors.append(
            f"font bytes drift from deterministic build (disk={len(disk_bytes)}B vs generated={len(expected_bytes)}B)"
        )

    tt = TTFont(io.BytesIO(disk_bytes))
    cmap = tt.getBestCmap() or {}
    expected_cps = {0x0020: "space", **{cp: name for (cp, name, _, _, _) in ICON_SPECS}}
    if cmap != expected_cps:
        errors.append(f"unexpected cmap: got {sorted(cmap.keys())}, expected {sorted(expected_cps.keys())}")

    glyf = tt["glyf"]
    for cp, name, _, expected_contours, _ in ICON_SPECS:
        g = glyf[name]
        if g.numberOfContours != expected_contours:
            errors.append(
                f"glyph {name} (U+{cp:04X}) contour count {g.numberOfContours} != {expected_contours}"
            )
            continue
        ends = list(g.endPtsOfContours)
        coords = list(g.coordinates)
        start = 0
        ranges = []
        for end in ends:
            ranges.append((start, end + 1))
            start = end + 1
        bboxes = [contour_bbox([(int(x), int(y)) for (x, y) in coords[s:e]]) for (s, e) in ranges]
        areas = [signed_area([(int(x), int(y)) for (x, y) in coords[s:e]]) for (s, e) in ranges]
        for idx, area in enumerate(areas):
            depth = sum(
                1
                for j, other in enumerate(bboxes)
                if j != idx and bbox_strictly_contains(other, bboxes[idx]) and abs(areas[j]) > abs(area)
            )
            want_cw = (depth % 2) == 0
            if want_cw and area >= 0.0:
                errors.append(f"glyph {name} outer contour #{idx} is not CW (area={area})")
            if not want_cw and area <= 0.0:
                errors.append(f"glyph {name} hole contour #{idx} is not CCW (area={area})")

    return errors


def default_out_path() -> Path:
    return (
        Path(__file__).resolve().parents[2]
        / "mochan-bar"
        / "plugin"
        / "fonts"
        / "provider-icons.woff"
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Build or check QuotaBarIcons WOFF1 font.")
    parser.add_argument(
        "--out",
        type=Path,
        default=default_out_path(),
        help="Output .woff path (default: orca-plugins/mochan-bar/plugin/fonts/provider-icons.woff)",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Verify the existing font file matches deterministic output, magic bytes, cmap, and winding.",
    )
    parser.add_argument("--rust-out", type=Path,
                        default=Path(__file__).resolve().parents[1] / "rust/src/icon_font_data.rs",
                        help="Rust source containing the same WOFF as a Base64 constant")
    args = parser.parse_args(argv)
    out_path: Path = args.out

    if args.check:
        errors = verify_woff_file(out_path)
        try:
            source = args.rust_out.read_text(encoding="ascii")
            match = re.search(r'^pub const PROVIDER_ICONS_WOFF_BASE64: &str = "([A-Za-z0-9+/]+=*)";$', source, re.M)
            if not match or base64.b64decode(match.group(1), validate=True) != out_path.read_bytes():
                errors.append("Rust font constant does not match the plugin WOFF")
        except (OSError, ValueError) as err:
            errors.append(f"Cannot verify Rust font constant: {err}")
        if errors:
            for err in errors:
                print(f"ERROR: {err}", file=sys.stderr)
            return 1
        size = out_path.stat().st_size
        print(f"OK: {out_path} ({size} bytes, wOFF TT magic, {len(ICON_SPECS)} PUA glyphs verified)")
        return 0

    data = build_woff_bytes()
    out_path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = out_path.with_name(f".{out_path.name}.{os.getpid()}.tmp")
    tmp_path.write_bytes(data)
    tmp_path.replace(out_path)
    args.rust_out.parent.mkdir(parents=True, exist_ok=True)
    payload = base64.b64encode(data).decode("ascii")
    args.rust_out.write_text(
        '//! Auto-generated by scripts/build-font.py - do not edit manually.\n'
        f'pub const PROVIDER_ICONS_WOFF_BASE64: &str = "{payload}";\n',
        encoding="ascii",
    )
    errors = verify_woff_file(out_path)
    if errors:
        for err in errors:
            print(f"ERROR: {err}", file=sys.stderr)
        return 1
    print(f"Generated {out_path} ({len(data)} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
