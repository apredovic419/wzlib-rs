"""wzltool — CLI for inspecting and editing MapleStory WZ/IMG/MS files.

Designed for both human and LLM usage. Use --json for machine-readable output.
"""

import argparse
import json
import os
import sys
from pathlib import Path

from wzlib import MsFile, WzFile, WzImage, WzNode, detect_image_iv


CONTAINER_OR_OPTIONAL_VALUE_TYPES = {
    "null",
    "subproperty",
    "sub",
    "imgdir",
    "convex",
    "canvas",
    "sound",
    "rawdata",
    "raw",
    "video",
}

PNG_MAGIC = b"\x89PNG\r\n\x1a\n"


# ── Helpers ──────────────────────────────────────────────────────────────

def _detect_file_kind(path: str) -> str:
    """Detect whether a file is a .wz archive, .ms archive, or standalone .img."""
    ext = Path(path).suffix.lower()
    if ext == ".ms":
        return "ms"
    if ext == ".wz":
        with open(path, "rb") as f:
            magic = f.read(4)
        if magic == b"PKG1":
            return "wz"
        return "img"  # hotfix Data.wz — no PKG1 header
    return "img"  # .img or anything else treated as standalone image


def _open(path: str, version: str, patch_version=None):
    """Open a file, returning either (WzFile|MsFile, None) or (None, WzImage)."""
    kind = _detect_file_kind(path)
    if kind == "wz":
        wz = WzFile.open(path, version=version, patch_version=patch_version)
        return wz, None
    elif kind == "ms":
        ms = MsFile.open(path)
        return ms, None
    else:
        img = WzImage.open(path, version=version)
        return None, img


def _list_dir_children(archive, prefix: str):
    """List immediate children (subdirs, images) under an archive directory prefix.

    Empty prefix means the root. Returns (subdirs, images) as sorted lists.
    """
    norm = prefix.strip("/")
    subdirs = set()
    images_here = []
    for img_path in archive.list_images():
        if norm:
            if not img_path.startswith(norm + "/"):
                continue
            rest = img_path[len(norm) + 1:]
        else:
            rest = img_path
        parts = rest.split("/", 1)
        if len(parts) == 1:
            images_here.append(parts[0])
        else:
            subdirs.add(parts[0])
    return sorted(subdirs), sorted(images_here)


def _is_image_path(path: str) -> bool:
    """A path that points at an image (or a property inside one) contains
    a segment ending in `.img`. Bare directory paths do not."""
    return any(p.endswith(".img") for p in path.split("/"))


def _split_wz_path(node_path: str):
    """Split a WZ/MS-relative path into (image_path, prop_path).

    Image paths can include subdirectories (e.g. "UI/UIWindow.img"). The
    image segment is identified by the rightmost component ending in ".img".
    Falls back to "first slash" if no such segment exists.
    """
    parts = [p for p in node_path.split("/") if p]
    last_img = -1
    for i, p in enumerate(parts):
        if p.endswith(".img"):
            last_img = i
    if last_img >= 0:
        return "/".join(parts[:last_img + 1]), "/".join(parts[last_img + 1:])
    if len(parts) > 1:
        return parts[0], "/".join(parts[1:])
    return (parts[0] if parts else ""), ""


def _resolve_path(archive, img, node_path: str):
    """Given a node path, return (WzImage, Optional[WzNode]).

    For .wz/.ms files the path is "[Sub/Dirs/]ImageName.img/prop/path".
    For .img files the path is "prop/path".
    """
    if archive is not None:
        image_name, prop_path = _split_wz_path(node_path)
        img_obj = archive.image(image_name)
        if not prop_path:
            return img_obj, None
        node = img_obj.get(prop_path)
        return img_obj, node
    else:
        if not node_path:
            return img, None
        node = img.get(node_path)
        return img, node


def _parse_vector_value(raw):
    """Parse a Vector value from (x, y), [x, y], {'x': x, 'y': y}, or 'x,y'."""
    if isinstance(raw, dict):
        return (int(raw["x"]), int(raw["y"]))
    if isinstance(raw, (list, tuple)) and len(raw) == 2:
        return (int(raw[0]), int(raw[1]))
    if isinstance(raw, str):
        s = raw.strip()
        if s.startswith("[") or s.startswith("{"):
            return _parse_vector_value(json.loads(s))
        s = s.strip("()")
        if "," in s:
            xs, ys = s.split(",", 1)
            return (int(xs.strip()), int(ys.strip()))
    raise ValueError(f"Invalid vector value: {raw!r}. Use 'x,y', [x, y], or {{\"x\": x, \"y\": y}}.")


def _load_image_rgba(path: str):
    """Load an image file and return (rgba_bytes, width, height) using Pillow."""
    try:
        from PIL import Image
    except ImportError:
        raise ImportError(
            "Pillow is required for non-PNG image formats: pip install Pillow"
        )
    img = Image.open(path).convert("RGBA")
    width, height = img.size
    return bytes(img.tobytes()), width, height


def _load_canvas_input(value):
    """Prepare a Canvas input for add_typed('canvas', ...) without requiring Pillow for PNGs."""
    if value is None or value == "":
        return None
    if isinstance(value, (bytes, bytearray)):
        return bytes(value)
    if isinstance(value, dict):
        return value
    if not isinstance(value, str):
        raise ValueError(f"Invalid canvas value: {value!r}")
    if not os.path.isfile(value):
        raise FileNotFoundError(f"Image file not found: {value}")
    with open(value, "rb") as f:
        raw = f.read()
    if raw.startswith(PNG_MAGIC):
        return raw
    return _load_image_rgba(value)


def _set_canvas(node, value_str: str) -> None:
    """Replace canvas pixel data from a PNG (built-in) or other image file (Pillow)."""
    if not os.path.isfile(value_str):
        raise FileNotFoundError(f"Image file not found: {value_str}")
    with open(value_str, "rb") as f:
        raw = f.read()
    if raw.startswith(PNG_MAGIC):
        node.replace_canvas_png(raw)
    else:
        rgba, width, height = _load_image_rgba(value_str)
        node.replace_canvas(rgba, width, height)


def _parse_bytes_input(value, allow_empty: bool = False):
    """Parse binary input from None, bytes, file path, or hex string."""
    if value is None:
        return None if allow_empty else b""
    if isinstance(value, (bytes, bytearray)):
        return bytes(value)
    if isinstance(value, str):
        if value == "" and allow_empty:
            return b""
        if os.path.isfile(value):
            with open(value, "rb") as f:
                return f.read()
        try:
            return bytes.fromhex(value)
        except ValueError:
            raise ValueError(
                f"Not an existing file or valid hex string: {value!r}"
            ) from None
    raise ValueError(f"Expected file path, hex string, or bytes; got {type(value).__name__}")


def _parse_value(raw_value, type_hint: str = None):
    """Parse a CLI or JSON-op value into the Python object expected by wzlib."""
    if type_hint:
        hint = type_hint.lower()
        if hint == "null":
            return None
        if hint in ("short", "int", "long"):
            return int(raw_value)
        if hint in ("float", "double"):
            return float(raw_value)
        if hint in ("string", "str", "uol"):
            return str(raw_value)
        if hint in ("lua", "bytes"):
            return _parse_bytes_input(raw_value, allow_empty=False)
        if hint in ("vector", "vec"):
            return _parse_vector_value(raw_value)
        if hint in ("subproperty", "sub", "imgdir"):
            if raw_value is None or raw_value == "":
                return None
            if isinstance(raw_value, dict):
                return raw_value
            if isinstance(raw_value, str):
                parsed = json.loads(raw_value)
                if not isinstance(parsed, dict):
                    raise ValueError("subproperty value must be a JSON object")
                return parsed
            raise ValueError("subproperty value must be None or a dict")
        if hint == "convex":
            if raw_value is None or raw_value == "":
                return None
            if isinstance(raw_value, str):
                raw_value = json.loads(raw_value)
            if isinstance(raw_value, list):
                return [_parse_vector_value(p) for p in raw_value]
            raise ValueError("convex value must be a JSON array of [x, y] points")
        if hint == "canvas":
            return _load_canvas_input(raw_value)
        if hint in ("sound", "rawdata", "raw", "video"):
            if isinstance(raw_value, dict):
                return raw_value
            return _parse_bytes_input(raw_value, allow_empty=True)
        # Let Rust validate and report unknown type hints consistently.
        return raw_value

    if raw_value is None:
        return None
    if isinstance(raw_value, (int, float, bytes, dict)):
        return raw_value
    value_str = str(raw_value)
    try:
        return int(value_str)
    except ValueError:
        pass
    try:
        return float(value_str)
    except ValueError:
        pass
    return value_str


def _json_safe_value(value, raw_arg=None):
    """Convert parsed Python values (including bytes/tuples) to JSON-serializable summaries."""
    if isinstance(value, (bytes, bytearray)):
        return raw_arg if isinstance(raw_arg, str) else f"<{len(value)} bytes>"
    if isinstance(value, tuple):
        if len(value) == 2 and all(isinstance(v, int) for v in value):
            return {"x": value[0], "y": value[1]}
        if value and isinstance(value[0], (bytes, bytearray)):
            return raw_arg if isinstance(raw_arg, str) else f"<{len(value[0])} bytes>"
        return list(value)
    if isinstance(value, list):
        return [_json_safe_value(v) for v in value]
    return value


def _add_to_target(archive, img, path: str, value, type_hint: str = None):
    """Add a child node at `path` in an archive or standalone WzImage. Returns error string or None."""
    if "/" in path:
        parent_path, name = path.rsplit("/", 1)
    else:
        parent_path, name = "", path

    if archive is not None:
        if not parent_path:
            return "cannot add at the image level in an archive"
        image_name, inner_parent = _split_wz_path(parent_path)
        img_obj = archive.image(image_name)
        if inner_parent:
            parent_node = img_obj.get(inner_parent)
            if parent_node is None:
                return f"parent path not found: {parent_path}"
            if type_hint:
                parent_node.add_typed(name, type_hint, value)
            else:
                parent_node.add(name, value)
        else:
            if type_hint:
                img_obj.add_typed(name, type_hint, value)
            else:
                img_obj.add(name, value)
    else:
        if parent_path:
            parent_node = img.get(parent_path)
            if parent_node is None:
                return f"parent path not found: {parent_path}"
            if type_hint:
                parent_node.add_typed(name, type_hint, value)
            else:
                parent_node.add(name, value)
        else:
            if type_hint:
                img.add_typed(name, type_hint, value)
            else:
                img.add(name, value)
    return None


# ── Commands ─────────────────────────────────────────────────────────────

def cmd_info(args):
    """Show file information."""
    kind = _detect_file_kind(args.file)
    result = {"file": args.file, "kind": kind}

    if kind == "wz":
        wz = WzFile.open(args.file, version=args.version)
        images = wz.list_images()
        result.update({
            "version": wz.version(),
            "is_64bit": wz.is_64bit(),
            "image_count": len(images),
        })
    elif kind == "ms":
        ms = MsFile.open(args.file)
        images = ms.list_images()
        result.update({
            "ms_version": ms.version(),
            "salt": ms.salt(),
            "image_count": len(images),
        })
    else:
        try:
            keys = WzImage.root_keys(args.file, version=args.version)
            detected = detect_image_iv(args.file, version=args.version)
        except RuntimeError:
            # 0x01 Lua images have no property list header; fall back to full open.
            img = WzImage.open(args.file, version=args.version)
            keys = img.children()
            detected = img.version()
        result.update({
            "encryption": detected,
            "root_nodes": len(keys),
        })

    if args.json:
        print(json.dumps(result, indent=2))
    else:
        print(f"File: {args.file}")
        print(f"Kind: {kind}")
        if kind == "wz":
            print(f"Patch version: {result['version']}")
            print(f"64-bit format: {result['is_64bit']}")
            print(f"Images: {result['image_count']}")
        elif kind == "ms":
            print(f"MS version: v{result['ms_version']}")
            print(f"Salt: {result['salt']}")
            print(f"Images: {result['image_count']}")
        else:
            print(f"Encryption: {result['encryption']}")
            print(f"Root nodes: {result['root_nodes']}")


def cmd_ls(args):
    """List contents."""
    archive, img = _open(args.file, args.version)

    if archive is not None:
        if args.path and not _is_image_path(args.path):
            subdirs, images_here = _list_dir_children(archive, args.path)
            if not subdirs and not images_here:
                print(f"Error: directory not found or empty: {args.path}", file=sys.stderr)
                return 1
            items = ([{"name": s, "type": "Directory"} for s in subdirs]
                     + [{"name": n, "type": "Image"} for n in images_here])
            if args.json:
                print(json.dumps(items, indent=2))
            else:
                for item in items:
                    print(f"  {item['type']:15s} {item['name']}")
            return
        if args.path:
            image_name, prop_path = _split_wz_path(args.path)
            img_obj = archive.image(image_name)

            if prop_path:
                node = img_obj.get(prop_path)
                if node is None:
                    print(f"Error: path not found: {args.path}", file=sys.stderr)
                    return 1
                items = [{"name": n, "type": c.node_type()} for n, c in node.items()]
            else:
                items = [{"name": n, "type": c.node_type()} for n, c in img_obj.items()]
        else:
            images = archive.list_images()
            items = [{"name": img_name, "type": "Image"} for img_name in images]
    else:
        if args.path:
            node = img.get(args.path)
            if node is None:
                print(f"Error: path not found: {args.path}", file=sys.stderr)
                return 1
            items = [{"name": n, "type": c.node_type()} for n, c in node.items()]
        else:
            items = [{"name": n, "type": c.node_type()} for n, c in img.items()]

    if args.json:
        print(json.dumps(items, indent=2))
    else:
        for item in items:
            print(f"  {item['type']:15s} {item['name']}")


def cmd_tree(args):
    """Show property tree."""
    archive, img = _open(args.file, args.version)

    if archive is not None:
        if not args.path:
            images = archive.list_images()
            if args.json:
                print(json.dumps([{"name": n, "type": "Image"} for n in images], indent=2))
            else:
                for name in images:
                    print(f"  {name}")
            return

        image_name, prop_path = _split_wz_path(args.path)
        img_obj = archive.image(image_name)

        if prop_path:
            node = img_obj.get(prop_path)
            if node is None:
                print(f"Error: path not found: {args.path}", file=sys.stderr)
                return 1
            _print_tree(node, args)
        else:
            _print_tree(img_obj, args)
    else:
        if args.path:
            node = img.get(args.path)
            if node is None:
                print(f"Error: path not found: {args.path}", file=sys.stderr)
                return 1
            _print_tree(node, args)
        else:
            _print_tree(img, args)


def _print_tree(obj, args):
    """Print a WzNode or WzImage as tree or JSON using Rust-side traversal."""
    if args.json:
        print(json.dumps(json.loads(obj.to_json(args.depth)), indent=2))
    else:
        print(obj.to_tree_str(args.depth))


def _get_node_result(node, path: str) -> dict:
    """Extract a node's value/type/children into a result dict."""
    ntype = node.node_type()
    value = None
    if ntype in ("Short", "Int", "Long"):
        value = node.as_int()
    elif ntype in ("Float", "Double"):
        value = node.as_float()
    elif ntype in ("String", "UOL"):
        value = node.as_str()
    elif ntype == "Vector":
        vec = node.as_vec()
        if vec is not None:
            value = {"x": vec[0], "y": vec[1]}

    result = {"path": path, "type": ntype, "value": value}
    if ntype == "Canvas":
        w, h = node.canvas_size()
        result["width"] = w
        result["height"] = h
        result["format"] = node.canvas_format()
        scale = node.canvas_scale()
        if scale:
            result["scale"] = scale
    children = node.children()
    if children:
        result["children"] = children
    return result


def cmd_get(args):
    """Get one or more node values."""
    kind = _detect_file_kind(args.file)
    paths = args.path
    results = []
    exit_code = 0

    if kind == "img" and len(paths) == 1:
        # Streaming partial parse: skip sibling subtrees for single-path lookup.
        path = paths[0]
        try:
            node = WzImage.open_path(args.file, path, version=args.version) if path else None
        except RuntimeError:
            node = WzImage.open(args.file, version=args.version).get(path) if path else None
        if node is None:
            if args.json:
                results.append({"path": path, "error": "not found"})
            else:
                print(f"Error: path not found: {path}", file=sys.stderr)
            exit_code = 1
        else:
            results.append(_get_node_result(node, path))
    else:
        archive, img = _open(args.file, args.version)
        use_partial = archive is not None and len(paths) == 1
        for path in paths:
            if use_partial:
                image_name, prop_path = _split_wz_path(path)
                if prop_path:
                    node = archive.parse_image_path(image_name, prop_path)
                else:
                    _, node = _resolve_path(archive, img, path)
            else:
                _, node = _resolve_path(archive, img, path)
            if node is None:
                if args.json:
                    results.append({"path": path, "error": "not found"})
                else:
                    print(f"Error: path not found: {path}", file=sys.stderr)
                exit_code = 1
                continue
            results.append(_get_node_result(node, path))

    if args.json:
        output = results[0] if len(results) == 1 else results
        print(json.dumps(output, indent=2))
    else:
        for r in results:
            if "error" in r:
                continue
            if len(paths) > 1:
                print(f"--- {r['path']} ---")
            print(f"Path: {r['path']}")
            print(f"Type: {r['type']}")
            if r["value"] is not None:
                if r["type"] == "Vector" and isinstance(r["value"], dict):
                    print(f"Value: ({r['value']['x']}, {r['value']['y']})")
                else:
                    print(f"Value: {r['value']}")
            elif r["type"] == "Null":
                print("Value: null")
            if r["type"] == "Canvas":
                print(f"Size: {r['width']}x{r['height']}")
                print(f"Format: {r['format']}")
                if r.get("scale"):
                    print(f"Scale: {r['scale']}")
            if r.get("children"):
                print(f"Children: {', '.join(r['children'])}")

    return exit_code or None


def cmd_set(args):
    """Set a node value (or replace Canvas pixel data / Vector coordinates)."""
    archive, img = _open(args.file, args.version)
    img_obj, node = _resolve_path(archive, img, args.path)

    if node is None:
        print(f"Error: path not found: {args.path}", file=sys.stderr)
        return 1

    ntype = node.node_type()
    if ntype == "Canvas":
        _set_canvas(node, args.value)
        display_value = f"<image:{args.value}>"
        json_val = None
    elif ntype == "Vector":
        vec = _parse_vector_value(args.value)
        node.set(vec)
        display_value = repr(vec)
        json_val = {"x": vec[0], "y": vec[1]}
    else:
        value = _parse_value(args.value, args.type)
        node.set(value)
        display_value = repr(value)
        json_val = _json_safe_value(value, args.value)

    output = args.output or args.file
    if archive is not None:
        archive.save(output)
    else:
        img_obj.save(output)

    if args.json:
        result = {"status": "ok", "path": args.path, "output": output}
        if ntype == "Canvas":
            result["canvas_source"] = args.value
        else:
            result["value"] = json_val
        print(json.dumps(result))
    else:
        print(f"Set {args.path} = {display_value}")
        print(f"Saved to: {output}")


def cmd_add(args):
    """Add a new node (scalar, vector, container, canvas, sound, rawdata, video)."""
    hint = args.type.lower() if args.type else None
    if args.value is None and hint not in CONTAINER_OR_OPTIONAL_VALUE_TYPES:
        print(
            "Error: value is required unless -t is one of: "
            + ", ".join(sorted(CONTAINER_OR_OPTIONAL_VALUE_TYPES)),
            file=sys.stderr,
        )
        return 1

    archive, img = _open(args.file, args.version)
    value = _parse_value(args.value, args.type)

    err = _add_to_target(archive, img, args.path, value, args.type)
    if err is not None:
        print(f"Error: {err}", file=sys.stderr)
        return 1

    output = args.output or args.file
    if archive is not None:
        archive.save(output)
    else:
        img.save(output)

    if args.json:
        res = {"status": "ok", "path": args.path, "output": output}
        if args.type:
            res["type"] = args.type
        if hint == "canvas" and args.value:
            res["canvas_source"] = args.value
        elif value is not None:
            res["value"] = _json_safe_value(value, args.value)
        print(json.dumps(res))
    else:
        disp = f"[{args.type}]" if value is None and args.type else repr(_json_safe_value(value, args.value))
        print(f"Added {args.path} = {disp}")
        print(f"Saved to: {output}")


def cmd_rm(args):
    """Remove a node."""
    archive, img = _open(args.file, args.version)

    if "/" in args.path:
        parent_path, name = args.path.rsplit("/", 1)
    else:
        parent_path = ""
        name = args.path

    removed = False

    if archive is not None:
        image_name, inner_parent = _split_wz_path(parent_path or name)
        img_obj = archive.image(image_name)

        if parent_path and inner_parent:
            parent_node = img_obj.get(inner_parent)
            if parent_node is None:
                print(f"Error: parent path not found: {parent_path}", file=sys.stderr)
                return 1
            removed = parent_node.remove(name)
        else:
            removed = img_obj.remove(name)
    else:
        if parent_path:
            parent_node = img.get(parent_path)
            if parent_node is None:
                print(f"Error: parent path not found: {parent_path}", file=sys.stderr)
                return 1
            removed = parent_node.remove(name)
        else:
            removed = img.remove(name)

    if not removed:
        print(f"Error: node not found: {args.path}", file=sys.stderr)
        return 1

    output = args.output or args.file
    if archive is not None:
        archive.save(output)
    else:
        img.save(output)

    if args.json:
        print(json.dumps({"status": "ok", "path": args.path, "removed": True, "output": output}))
    else:
        print(f"Removed {args.path}")
        print(f"Saved to: {output}")


def _apply_op(archive, img, op: dict) -> dict:
    """Apply a single patch operation. Returns a result dict."""
    kind = op.get("op")
    path = op.get("path", "")

    if kind == "get":
        _, node = _resolve_path(archive, img, path)
        if node is None:
            return {"op": "get", "path": path, "error": "not found"}
        return {"op": "get", **_get_node_result(node, path)}

    elif kind == "set":
        _, node = _resolve_path(archive, img, path)
        if node is None:
            return {"op": "set", "path": path, "error": "not found"}
        ntype = node.node_type()
        if ntype == "Canvas":
            canvas_src = str(op["value"])
            try:
                _set_canvas(node, canvas_src)
            except (FileNotFoundError, ImportError, ValueError, RuntimeError) as e:
                return {"op": "set", "path": path, "error": str(e)}
            return {"op": "set", "path": path, "canvas_source": canvas_src}
        if ntype == "Vector":
            vec = _parse_vector_value(op["value"])
            node.set(vec)
            return {"op": "set", "path": path, "value": {"x": vec[0], "y": vec[1]}}
        value = _parse_value(op["value"], op.get("type"))
        node.set(value)
        return {"op": "set", "path": path, "value": _json_safe_value(value, op["value"])}

    elif kind == "add":
        type_hint = op.get("type")
        raw_val = op.get("value")
        try:
            value = _parse_value(raw_val, type_hint)
            err = _add_to_target(archive, img, path, value, type_hint)
        except (FileNotFoundError, ImportError, ValueError, RuntimeError, KeyError) as e:
            return {"op": "add", "path": path, "error": str(e)}
        if err is not None:
            return {"op": "add", "path": path, "error": err}
        res = {"op": "add", "path": path}
        if type_hint:
            res["type"] = type_hint
        if type_hint and type_hint.lower() == "canvas" and isinstance(raw_val, str):
            res["canvas_source"] = raw_val
        elif value is not None:
            res["value"] = _json_safe_value(value, raw_val)
        return res

    elif kind == "rm":
        if "/" in path:
            parent_path, name = path.rsplit("/", 1)
        else:
            parent_path, name = "", path

        removed = False
        if archive is not None:
            image_name, inner_parent = _split_wz_path(parent_path or name)
            img_obj = archive.image(image_name)
            if parent_path and inner_parent:
                parent_node = img_obj.get(inner_parent)
                if parent_node is None:
                    return {"op": "rm", "path": path, "error": f"parent not found: {parent_path}"}
                removed = parent_node.remove(name)
            else:
                removed = img_obj.remove(name)
        else:
            if parent_path:
                parent_node = img.get(parent_path)
                if parent_node is None:
                    return {"op": "rm", "path": path, "error": f"parent not found: {parent_path}"}
                removed = parent_node.remove(name)
            else:
                removed = img.remove(name)

        if not removed:
            return {"op": "rm", "path": path, "error": "not found"}
        return {"op": "rm", "path": path, "removed": True}

    else:
        return {"op": kind, "path": path, "error": f"unknown op: {kind!r}"}


def cmd_patch(args):
    """Apply multiple get/set/add/rm operations in a single file open/save cycle."""
    try:
        ops = json.loads(args.ops)
    except json.JSONDecodeError as e:
        print(f"Error: invalid JSON in --ops: {e}", file=sys.stderr)
        return 1

    if not isinstance(ops, list):
        print("Error: --ops must be a JSON array", file=sys.stderr)
        return 1

    archive, img = _open(args.file, args.version)
    results = []
    has_writes = False
    has_errors = False

    for op in ops:
        result = _apply_op(archive, img, op)
        results.append(result)
        if "error" in result:
            has_errors = True
        if op.get("op") in ("set", "add", "rm") and "error" not in result:
            has_writes = True

    if has_writes:
        output = args.output or args.file
        if archive is not None:
            archive.save(output)
        else:
            img.save(output)
        for r in results:
            if r.get("op") in ("set", "add", "rm") and "error" not in r:
                r["saved_to"] = output

    if args.json:
        print(json.dumps(results, indent=2))
    else:
        for r in results:
            op = r.get("op")
            path = r.get("path", "")
            if "error" in r:
                print(f"Error [{op}] {path}: {r['error']}", file=sys.stderr)
            elif op == "get":
                ntype = r.get("type", "?")
                value = r.get("value")
                print(f"get  {path} ({ntype}) = {value!r}")
                if r.get("children"):
                    print(f"     children: {', '.join(r['children'])}")
            elif op == "set":
                disp = r.get("value", f"<image:{r['canvas_source']}>" if "canvas_source" in r else None)
                print(f"set  {path} = {disp!r}  → {r.get('saved_to', '(pending)')}")
            elif op == "add":
                disp = r.get("value", f"<{r.get('type', 'node')}>")
                print(f"add  {path} = {disp!r}  → {r.get('saved_to', '(pending)')}")
            elif op == "rm":
                print(f"rm   {path}  → {r.get('saved_to', '(pending)')}")

    return 1 if has_errors else None


def cmd_xml(args):
    """Export a WZ/MS/IMG file (or subtree) as WZ XML."""
    archive, img = _open(args.file, args.version)
    mode = args.mode  # "server" or "client"

    if archive is not None:
        if not args.path:
            print("Error: path required when exporting from a .wz or .ms archive", file=sys.stderr)
            return 1
        image_name, prop_path = _split_wz_path(args.path)
        img_obj = archive.image(image_name)
        if prop_path:
            node = img_obj.get(prop_path)
            if node is None:
                print(f"Error: path not found: {args.path}", file=sys.stderr)
                return 1
            xml_str = node.to_xml(mode)
        else:
            xml_str = img_obj.to_xml(mode, image_name.split("/")[-1])
    else:
        if args.path:
            node = img.get(args.path)
            if node is None:
                print(f"Error: path not found: {args.path}", file=sys.stderr)
                return 1
            xml_str = node.to_xml(mode)
        else:
            img_name = os.path.basename(args.file)
            xml_str = img.to_xml(mode, img_name)

    if args.output:
        with open(args.output, "w", encoding="utf-8") as f:
            f.write(xml_str)
        if args.json:
            print(json.dumps({"status": "ok", "output": args.output}))
        else:
            print(f"XML exported to: {args.output}")
    else:
        print(xml_str)


def cmd_xml_import(args):
    """Import an XML file and save as WZ IMG."""
    with open(args.xml_file, encoding="utf-8") as f:
        xml_str = f.read()

    # xml-import writes a new IMG; map default "auto" to "bms" unless explicitly specified.
    ver = "bms" if args.version.lower() == "auto" else args.version
    img = WzImage.from_xml(xml_str, version=ver)
    output = args.output or (os.path.splitext(args.xml_file)[0] + ".img")
    img.save(output)

    if args.json:
        print(json.dumps({"status": "ok", "output": output}))
    else:
        print(f"Saved to: {output}")


def _collect_build_inputs(src_dir: Path):
    """Walk src_dir and return [(wz_path, source_file, kind)] in DFS order.

    Same-name conflicts (`X.img` and `X.img.xml` both present) → prefer .xml
    and warn on stderr. The .img sibling is silently dropped.
    """
    inputs = []
    warned = []

    def walk(dir_path: Path, wz_prefix: str):
        candidates = {}  # stripped_name -> (path, "xml"|"img")
        subdirs = []
        for child in sorted(dir_path.iterdir()):
            if child.is_dir():
                subdirs.append(child)
                continue
            name = child.name
            if name.endswith(".img.xml"):
                key, kind = name[:-4], "xml"
            elif name.endswith(".img"):
                key, kind = name, "img"
            else:
                continue
            existing = candidates.get(key)
            if existing is None:
                candidates[key] = (child, kind)
            elif existing[1] == "xml":
                warned.append((wz_prefix, key, "kept .xml, ignored .img"))
            else:
                candidates[key] = (child, kind)
                warned.append((wz_prefix, key, "replaced .img with .xml"))

        for key in sorted(candidates):
            path, kind = candidates[key]
            wz_path = f"{wz_prefix}/{key}" if wz_prefix else key
            inputs.append((wz_path, path, kind))

        for child in subdirs:
            sub_prefix = f"{wz_prefix}/{child.name}" if wz_prefix else child.name
            walk(child, sub_prefix)

    walk(src_dir, "")

    for prefix, key, msg in warned:
        loc = f"{prefix}/{key}" if prefix else key
        print(f"warning: conflict at {loc}: {msg}", file=sys.stderr)

    return inputs


def cmd_build(args):
    """Build a WZ or MS archive from a directory tree of .img / .img.xml files."""
    src_dir = Path(args.src_dir)
    if not src_dir.is_dir():
        print(f"Error: source is not a directory: {src_dir}", file=sys.stderr)
        return 1

    is_ms = args.output.lower().endswith(".ms") or args.ms_version is not None
    if is_ms:
        ms_version = args.ms_version if args.ms_version is not None else 1
        xml_encryption = "bms"  # .ms entries use BMS (zero IV) internally
    else:
        if args.encryption is None and args.patch_version is None:
            print("warning: using defaults --encryption gms --patch-version 83. "
                  "If the source was not GMS v83, pass -e and --patch-version explicitly "
                  "to preserve the original variant.", file=sys.stderr)
        encryption = args.encryption or "gms"
        patch_version = args.patch_version if args.patch_version is not None else 83
        xml_encryption = encryption

    inputs = _collect_build_inputs(src_dir)
    if not inputs:
        print(f"Error: no .img or .img.xml files found in {src_dir}", file=sys.stderr)
        return 1

    total = len(inputs)
    use_progress = not args.json and sys.stderr.isatty()
    progress_width = 0

    entries = []
    for i, (wz_path, src_path, kind) in enumerate(inputs, 1):
        if use_progress:
            line = f"[{i}/{total}] {kind:3s} {wz_path}"
            pad = max(0, progress_width - len(line))
            sys.stderr.write("\r" + line + " " * pad)
            sys.stderr.flush()
            progress_width = max(progress_width, len(line))
        elif not args.json:
            print(f"[{i}/{total}] {kind} {wz_path}", file=sys.stderr)

        if kind == "xml":
            with open(src_path, encoding="utf-8") as f:
                xml_str = f.read()
            img = WzImage.from_xml(xml_str, version=xml_encryption)
            entries.append((wz_path, img.build()))
        else:
            with open(src_path, "rb") as f:
                entries.append((wz_path, f.read()))

    if use_progress:
        sys.stderr.write("\r" + " " * progress_width + "\r")
        sys.stderr.flush()

    if not args.json:
        print(f"Assembling {total} images into {args.output}...", file=sys.stderr)

    if is_ms:
        size = MsFile.build_to_file(
            entries, args.output, salt=args.salt, version=ms_version
        )
        if args.json:
            print(json.dumps({
                "status": "ok",
                "format": "ms",
                "output": args.output,
                "size": size,
                "images": total,
                "ms_version": ms_version,
                "salt": args.salt,
            }))
        else:
            print(f"Built {args.output}: {size} bytes, {total} images (MS v{ms_version})",
                  file=sys.stderr)
    else:
        size = WzFile.build_to_file(
            entries, args.output,
            version=encryption,
            patch_version=patch_version,
            is_64bit=args.is_64bit,
        )
        if args.json:
            print(json.dumps({
                "status": "ok",
                "output": args.output,
                "size": size,
                "images": total,
                "encryption": encryption,
                "patch_version": patch_version,
                "is_64bit": args.is_64bit,
            }))
        else:
            print(f"Built {args.output}: {size} bytes, {total} images "
                  f"(v{patch_version} {encryption}{' 64-bit' if args.is_64bit else ''})",
                  file=sys.stderr)


def cmd_export(args):
    """Export an entire WZ or MS archive to a directory tree of XML or IMG files."""
    archive, _ = _open(args.file, args.version)
    if archive is None:
        print("Error: export requires a .wz or .ms archive (got a standalone .img)",
              file=sys.stderr)
        return 1

    out_dir = Path(args.output)
    out_dir.mkdir(parents=True, exist_ok=True)

    images = archive.list_images()
    total = len(images)
    fmt = args.format
    mode = args.mode

    use_progress = not args.json and sys.stderr.isatty()
    progress_width = 0

    for i, img_path in enumerate(images, 1):
        parts = img_path.split("/")
        rel_parts = parts[:-1]
        leaf = parts[-1]
        target_dir = out_dir.joinpath(*rel_parts) if rel_parts else out_dir
        target_dir.mkdir(parents=True, exist_ok=True)

        if fmt == "xml":
            out_path = target_dir / f"{leaf}.xml"
        else:
            out_path = target_dir / leaf

        if use_progress:
            line = f"[{i}/{total}] {img_path}"
            pad = max(0, progress_width - len(line))
            sys.stderr.write("\r" + line + " " * pad)
            sys.stderr.flush()
            progress_width = max(progress_width, len(line))
        elif not args.json:
            print(f"[{i}/{total}] {img_path}", file=sys.stderr)

        if fmt == "xml":
            img = archive.image(img_path)
            xml_str = img.to_xml(mode, leaf)
            with open(out_path, "w", encoding="utf-8") as f:
                f.write(xml_str)
            archive.evict_image(img_path)
        else:
            archive.dump_image_raw(img_path, str(out_path))

    if use_progress:
        sys.stderr.write("\r" + " " * progress_width + "\r")
        sys.stderr.flush()

    if args.json:
        print(json.dumps({
            "status": "ok",
            "format": fmt,
            "exported": total,
            "output": str(out_dir),
        }))
    else:
        print(f"Exported {total} images ({fmt}) to {out_dir}", file=sys.stderr)


def cmd_extract(args):
    """Extract canvas image, sound audio, or raw binary data."""
    kind = _detect_file_kind(args.file)
    if kind == "img":
        try:
            node = WzImage.open_path(args.file, args.path, version=args.version) if args.path else None
        except RuntimeError:
            node = WzImage.open(args.file, version=args.version).get(args.path) if args.path else None
    else:
        archive, _ = _open(args.file, args.version)
        image_name, prop_path = _split_wz_path(args.path)
        if prop_path:
            node = archive.parse_image_path(image_name, prop_path)
        else:
            node = None

    if node is None:
        print(f"Error: path not found: {args.path}", file=sys.stderr)
        return 1

    ntype = node.node_type()
    output = args.output

    if ntype == "Canvas":
        if not output:
            output = "output.png"
        width, height = node.canvas_size()

        if Path(output).suffix.lower() == ".png":
            png_bytes = node.to_png()
            with open(output, "wb") as f:
                f.write(png_bytes)
            fmt = "PNG"
        else:
            rgba, width, height = node.decode_canvas()
            try:
                from PIL import Image
                pil_img = Image.frombytes("RGBA", (width, height), rgba)
                pil_img.save(output)
                fmt = Path(output).suffix.lstrip(".").upper() or "IMAGE"
            except ImportError:
                with open(output, "wb") as f:
                    f.write(width.to_bytes(4, "little"))
                    f.write(height.to_bytes(4, "little"))
                    f.write(rgba)
                fmt = "raw RGBA (use .png for built-in PNG or install Pillow)"

        if args.json:
            print(json.dumps({
                "status": "ok", "type": "Canvas",
                "width": width, "height": height,
                "format": fmt, "output": output,
            }))
        else:
            print(f"Extracted canvas: {width}x{height} ({fmt})")
            print(f"Saved to: {output}")

    elif ntype == "Sound":
        audio_data = node.extract_sound()
        if not output:
            output = "output.mp3"

        with open(output, "wb") as f:
            f.write(audio_data)

        if args.json:
            print(json.dumps({
                "status": "ok", "type": "Sound",
                "size": len(audio_data), "output": output,
            }))
        else:
            print(f"Extracted sound: {len(audio_data)} bytes")
            print(f"Saved to: {output}")

    elif ntype in ("RawData", "Lua", "Video"):
        raw_data = node.extract_raw_data()
        if not output:
            output = "output.bin"

        with open(output, "wb") as f:
            f.write(raw_data)

        if args.json:
            print(json.dumps({
                "status": "ok", "type": ntype,
                "size": len(raw_data), "output": output,
            }))
        else:
            print(f"Extracted {ntype}: {len(raw_data)} bytes")
            print(f"Saved to: {output}")

    else:
        print(f"Error: node is {ntype}, not Canvas, Sound, RawData, Lua, or Video", file=sys.stderr)
        return 1


# ── Main ─────────────────────────────────────────────────────────────────

def main():
    parser = argparse.ArgumentParser(
        prog="wzltool",
        description="CLI for inspecting and editing MapleStory WZ/IMG/MS files",
    )
    parser.add_argument("--json", action="store_true", help="JSON output mode")
    parser.add_argument("--version", "-V", default="auto",
                        help="Encryption version: auto, gms, ems, bms (default: auto)")

    sub = parser.add_subparsers(dest="command", required=True)

    # info
    p = sub.add_parser("info", help="Show file information")
    p.add_argument("file", help="WZ, MS, or IMG file path")

    # ls
    p = sub.add_parser("ls", help="List contents (images or properties)")
    p.add_argument("file", help="WZ, MS, or IMG file path")
    p.add_argument("path", nargs="?", default="", help="Path to list children of")

    # tree
    p = sub.add_parser("tree", help="Show property tree")
    p.add_argument("file", help="WZ, MS, or IMG file path")
    p.add_argument("path", nargs="?", default="", help="Path to show tree for")
    p.add_argument("--depth", "-d", type=int, default=-1,
                   help="Maximum depth to display (-1 = unlimited)")

    # get
    p = sub.add_parser("get", help="Get one or more node values")
    p.add_argument("file", help="WZ, MS, or IMG file path")
    p.add_argument("path", nargs="+", help="Node path(s) (e.g. 'Image.img/info/hp')")

    # set
    p = sub.add_parser("set", help="Set a node value")
    p.add_argument("file", help="WZ, MS, or IMG file path")
    p.add_argument("path", help="Node path")
    p.add_argument("value", help="New value (image path for Canvas, 'x,y' for Vector)")
    p.add_argument("--type", "-t", help="Type hint: short, int, long, float, double, string, uol, vector")
    p.add_argument("--output", "-o", help="Output file (default: overwrite input)")

    # add
    p = sub.add_parser("add", help="Add a new node")
    p.add_argument("file", help="WZ, MS, or IMG file path")
    p.add_argument("path", help="Path for new node (parent/newName)")
    p.add_argument("value", nargs="?", default=None,
                   help="Value for the new node (optional for container/null types)")
    p.add_argument(
        "--type", "-t",
        help=(
            "Type hint: null, short, int, long, float, double, string, uol, lua, "
            "vector, subproperty, convex, canvas, sound, rawdata, video"
        ),
    )
    p.add_argument("--output", "-o", help="Output file (default: overwrite input)")

    # rm
    p = sub.add_parser("rm", help="Remove a node")
    p.add_argument("file", help="WZ, MS, or IMG file path")
    p.add_argument("path", help="Path of node to remove")
    p.add_argument("--output", "-o", help="Output file (default: overwrite input)")

    # extract
    p = sub.add_parser("extract", help="Extract canvas image, sound audio, or raw binary data")
    p.add_argument("file", help="WZ, MS, or IMG file path")
    p.add_argument("path", help="Path to Canvas, Sound, RawData, Lua, or Video node")
    p.add_argument("--output", "-o", help="Output file path")

    # xml
    p = sub.add_parser("xml", help="Export WZ/MS/IMG to WZ XML format")
    p.add_argument("file", help="WZ, MS, or IMG file path")
    p.add_argument("path", nargs="?", default="", help="Subtree path to export (optional)")
    p.add_argument("--mode", "-m", default="server", choices=["server", "client"],
                   help="Export mode: server (metadata only) or client (with base64 binary data)")
    p.add_argument("--output", "-o", help="Output XML file (default: stdout)")

    # xml-import
    p = sub.add_parser("xml-import", help="Import WZ XML and save as IMG")
    p.add_argument("xml_file", help="XML file to import")
    p.add_argument("--output", "-o", help="Output IMG file (default: <xml_file>.img)")

    # build — rebuild a WZ or MS archive from a directory tree of .img / .img.xml
    p = sub.add_parser(
        "build",
        help="Build a WZ or MS archive from a directory tree of .img / .img.xml files",
        description=(
            "Walk <src_dir> and pack every .img / .img.xml into a complete "
            "WZ or MS archive (.ms selected by output extension or --ms-version). "
            "Mixed formats are allowed; on same-name conflict, .xml wins."
        ),
    )
    p.add_argument("src_dir", help="Source directory tree (mirrors archive structure)")
    p.add_argument("--output", "-o", required=True, help="Output WZ or MS file path")
    p.add_argument("--encryption", "-e", default=None, choices=["gms", "ems", "bms"],
                   help="Encryption variant for WZ output (default: gms)")
    p.add_argument("--patch-version", type=int, default=None,
                   help="Patch version number for WZ output (default: 83)")
    p.add_argument("--64bit", dest="is_64bit", action="store_true",
                   help="Produce a 64-bit (v770+) WZ file")
    p.add_argument("--ms-version", type=int, choices=[1, 2], default=None,
                   help="Build an MS archive with version 1 (Snow2) or 2 (ChaCha20)")
    p.add_argument("--salt", default="wzlib",
                   help="Salt string for MS archive output (default: wzlib)")

    # export — bulk export entire WZ/MS to a directory tree
    p = sub.add_parser(
        "export",
        help="Export entire WZ or MS archive to a directory tree (XML or IMG)",
        description=(
            "Walk the archive and write each image to a mirrored path under <output>/. "
            "XML mode writes <name>.img.xml files; IMG mode writes raw .img binaries."
        ),
    )
    p.add_argument("file", help="WZ or MS archive path")
    p.add_argument("--output", "-o", required=True, help="Output directory")
    p.add_argument("--format", "-f", choices=["xml", "img"], default="xml",
                   help="Export format: xml (HaRepacker-compatible) or img (raw binary). Default: xml")
    p.add_argument("--mode", "-m", default="client", choices=["server", "client"],
                   help="XML mode: server (metadata only) or client (with base64 binary). Default: client")

    # patch — batch get/set/add/rm in one file open/save cycle
    p = sub.add_parser(
        "patch",
        help="Apply multiple operations in one file open/save cycle",
        description=(
            "Apply a JSON array of operations to a WZ/MS/IMG file, parsing once and saving once.\n"
            "Each operation is an object with 'op' (get/set/add/rm), 'path', and optionally\n"
            "'value' and 'type'. Example:\n"
            '  --ops \'[{"op":"add","path":"info","type":"subproperty"},'
            '{"op":"add","path":"info/hp","value":9999}]\''
        ),
    )
    p.add_argument("file", help="WZ, MS, or IMG file path")
    p.add_argument(
        "--ops",
        required=True,
        help='JSON array of operations: [{"op":"get|set|add|rm","path":"...","value":..., "type":"..."}]',
    )
    p.add_argument("--output", "-o", help="Output file (default: overwrite input)")

    args = parser.parse_args()

    try:
        func = {
            "info": cmd_info,
            "ls": cmd_ls,
            "tree": cmd_tree,
            "get": cmd_get,
            "set": cmd_set,
            "add": cmd_add,
            "rm": cmd_rm,
            "extract": cmd_extract,
            "xml": cmd_xml,
            "xml-import": cmd_xml_import,
            "export": cmd_export,
            "build": cmd_build,
            "patch": cmd_patch,
        }[args.command]
        result = func(args)
        sys.exit(result or 0)
    except Exception as e:
        if args.json:
            print(json.dumps({"error": str(e)}), file=sys.stderr)
        else:
            print(f"Error: {e}", file=sys.stderr)
        sys.exit(1)


if __name__ == "__main__":
    main()
