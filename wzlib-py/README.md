# wzlib — Python bindings for wzlib-rs

Python bindings for the MapleStory WZ, IMG, and v220+ MS file parser and editor, powered by [wzlib-rs](https://github.com/apredovic419/wzlib-rs) via PyO3.

## Installation

```bash
cd wzlib-py
pip install -e .
```

This installs:
- The `wzlib` Python package (`WzFile`, `WzImage`, `WzNode`, `MsFile`, plus single-IMG and MS helpers)
- The `wzltool` CLI for command-line WZ/IMG/MS file operations

## Agent Skill (`wzltool`)

Hand this repository to your AI coding agent and ask it to install the `wzltool` skill ([`skill/SKILL.md`](../skill/SKILL.md)) — prebuilt multi-platform wheels are available on [GitHub Releases](https://github.com/apredovic419/wzlib-rs/releases) (`py-wzlib-v*` tags), so the agent can install `wzltool` directly without building from source.

## Quick Start

### Python API

```python
import wzlib
from wzlib import MsFile, WzFile, WzImage

# Open a WZ archive (seek-based streaming via WzArchive; default version="auto")
wz = WzFile.open("Mob.wz")
print(wz.list_images())                # ['0100100.img', 'Mob/8800000.img', ...]

# Fast partial path read without parsing the full .img
hp_node = wz.parse_image_path("0100100.img", "info/maxHP")
print(hp_node.as_int())

# Load, edit, and save (unloaded images are copied verbatim; loaded images are re-serialized)
img = wz.image("0100100.img")
img["info/maxHP"].set(9999)
wz.save("Mob_patched.wz")

# Build a brand-new .img natively (no XML roundtrip needed)
new_img = WzImage.new("gms")
stand = new_img.add_subproperty("stand")
frame = stand.add_canvas_png("0", open("sprite.png", "rb").read())
frame.add_vector("origin", 16, 32)
new_img.save("0100100.img")

# Decode GMS/MSEA chunk-encrypted or scaled Canvas directly to PNG bytes (no Pillow needed)
png_bytes = frame.to_png()
rgba, w, h = frame.decode_canvas(strict=True)

# Single-IMG partial reading without loading the full tree
keys = wzlib.parse_img_root_keys("Mob/0100100.img")
origin = wzlib.parse_img_path_lazy("Mob/0100100.img", "stand/0/origin")
print(origin.as_vec())                 # (16, 32)

# Read/write v220+ .ms archives (v1 Snow2 & v2 ChaCha20)
ms = MsFile.open("Mob_00000.ms")
print(ms.version(), ms.list_images())
ms.image("Mob/0100100.img")["info/maxHP"].set(5000)
ms.save("Mob_00000_mod.ms")
```

### CLI (wzltool)

```bash
wzltool info Mob.wz
wzltool ls Mob.wz
wzltool tree Mob.wz "0100100.img" --depth 2
wzltool get Mob.wz "0100100.img/info/maxHP"
wzltool set Mob.wz "0100100.img/info/maxHP" 9999 -o Mob_patched.wz
wzltool add data.img "stand" -t subproperty
wzltool add data.img "stand/0" sprite.png -t canvas
wzltool add data.img "stand/0/origin" "16,32" -t vector
wzltool extract Character.wz "00002000.img/stand1/0" -o sprite.png
wzltool export Mob_00000.ms -o dump_dir --format img
wzltool build dump_dir -o Mob_rebuilt.ms --ms-version 2
wzltool --json ls Mob.wz   # JSON output for scripting / LLM usage
```

## API Overview

### Classes & Functions

| Symbol | Description |
|--------|-------------|
| `WzFile` | Seek-based WZ archive (PKG1 format) backed by `WzArchive`. Supports `list_images()`, `get_image_bytes()`, `image()`/`parse_image()`, `parse_image_path()`, `image_root_keys()`, `dump_image_raw()`, `build_to_file()`, `save()`. |
| `WzImage` | Single `.img` property tree. Supports `WzImage.new()`, `open()`, `from_bytes()`, `from_xml()`, `root_keys()`, `open_path()`, `parse_path_lazy()`, `set_property()`, all 16-type builders, `resolve_uol()`, and Pythonic container access (`len`, `in`, `[]`, `iter`, `items`). |
| `WzNode` | Hinted-index handle to a node in a property tree. Supports typed accessors (`as_int`, `as_int_coerced`, `as_float`, `as_str`, `as_vec`), `resolve_uol()`, `decode_canvas()`, `to_png()`, `replace_canvas[_png]()`, `extract_sound/raw_data/video()`, tree builders, and Pythonic container access. |
| `MsFile` | v220+ `.ms` archive (v1 Snow2 & v2 ChaCha20). Supports `open()`, `from_bytes()`, `list_images()`, `entries()`, `get_image_bytes()`, `image()`, `parse_image_path()`, `image_root_keys()`, `set_entry_bytes()`, `remove_entry()`, `build_to_file()`, `build()`, `save()`. |
| `parse_ms_file` / `build_ms_file` | Functional read/write entry points for `.ms` archives (file path or bytes). |
| `parse_img_path_lazy` / `parse_img_root_keys` / `detect_image_iv` | Single-IMG partial reading and IV detection helpers (file path or bytes). |

### Encryption Versions

| Version string | Regions |
|---------------|---------|
| `"auto"` | Default — auto-detects GMS / EMS / BMS |
| `"bms"` / `"classic"` | BMS, Classic, KMS, TMS, CMS (zero IV) |
| `"gms"` | GMS |
| `"ems"` / `"msea"` | EMS, MSEA |

### Property Types

All 16 WZ property types can be read, constructed, and serialized:

| Type | Read with | Build with |
|------|-----------|------------|
| Short, Int, Long | `as_int()` / `as_int_coerced()` | `add()` / `add_typed(name, "short"\|"int"\|"long", v)` |
| Float, Double | `as_float()` | `add()` / `add_typed(name, "float"\|"double", v)` |
| String, UOL | `as_str()`, `resolve_uol()` | `add()` / `add_typed(name, "string"\|"uol", s)` |
| Null | `node_type() == "Null"` | `add_typed(name, "null")` |
| SubProperty | `children()`, `items()`, `node[k]` | `add_subproperty(name)` / `set_property(..., create_parents=True)` |
| Vector | `as_vec()` | `add_vector(name, x, y)` |
| Convex | `items()`, `values()` | `add_convex(name, [(x, y), ...])` |
| Canvas | `decode_canvas()`, `to_png()`, `canvas_size/format/scale()` | `add_canvas[_rgba](name, rgba, w, h)` / `add_canvas_png(name, png)` |
| Sound | `extract_sound()`, `sound_duration/header()` | `add_sound(name, data, duration_ms)` |
| RawData | `extract_raw_data()`, `raw_data_type()` | `add_raw_data(name, data, raw_type=1)` |
| Video | `extract_video()`, `video_type()` | `add_video(name, data, video_type=0)` |
| Lua | `extract_raw_data()` | `add(name, b"...")` / `add_typed(name, "lua", b"...")` (sole root property of an image only) |

## Type Stubs

Full type stubs are provided in `wzlib/__init__.pyi` for IDE autocompletion and type checking. The package is PEP 561 compliant (`py.typed` marker included).

## Testing

```bash
cd wzlib-py
pytest tests/
```
