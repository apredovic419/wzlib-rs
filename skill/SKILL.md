---
name: wzltool
description: Inspect and edit MapleStory WZ/IMG/MS files using the wzltool CLI. Use this skill whenever the user wants to view WZ/MS file contents, extract images/sounds, modify property values, add/remove nodes, or rebuild WZ/MS archives. Trigger on keywords like "WZ", "IMG", "MS file", "MapleStory data", "wz file", "ms file", "extract sprite", "game data", or any reference to WZ/IMG/MS paths.
---

# WZ/IMG/MS File Operations

You have access to `wzltool`, a CLI for reading and writing MapleStory WZ, IMG, and v220+ MS files. Use it via the Bash tool.

## File Types

| Extension | Description |
|-----------|-------------|
| `.wz` (PKG1) | Standard WZ archive — contains a directory tree of `.img` entries (opened via streaming seek) |
| `.wz` (hotfix) | Headerless Data.wz — a single bare WzImage (first byte `0x73` / `0x1B` / `0x01`) |
| `.img` | Standalone image file — a property tree |
| `.ms` | v220+ MapleStory archive — v1 (Snow2) or v2 (ChaCha20) encrypted container of `.img` entries |

`wzltool` auto-detects the file kind. You do not need to specify it.

## Encryption Versions

Pass `--version` (`-V`) before the subcommand for `.wz` and `.img` files. Default is `auto` (auto-detects by checking the image header or picking the variant with the highest printable-ASCII rate in directory/image names). `.ms` archives derive their cipher keys automatically from the filename and header salt.

| Version | Regions |
|---------|---------|
| `auto` | Default — probe gms/ems/bms and pick the best fit |
| `bms` | BMS, Classic, KMS, TMS, CMS (zero IV) |
| `gms` | GMS |
| `ems` | EMS, MSEA |

## Path Convention

- **WZ / MS archives**: paths can include subdirectories. The image segment is identified by the rightmost component ending in `.img`. Property path follows.
  - `Mob/0100100.img/info/maxHP` → image `Mob/0100100.img`, property `info/maxHP`
  - `UI/Sub/Deep.img/x` → image `UI/Sub/Deep.img`, property `x`
- **Standalone .img**: paths are property-relative, e.g. `info/maxHP`
- **Directory listing**: `ls <archive> <dir-path>` (no `.img` suffix) lists immediate subdirs + images at that prefix.
- Separator is `/`.

## Commands Reference

### Read operations (no file modification)

```bash
# File info — kind, version/encryption/salt, image or root-node count
wzltool info <file>
wzltool --json info <file>

# List contents — images in a .wz/.ms, or properties in an image/node
wzltool ls <file> [path]
wzltool --json ls <file> [path]

# Property tree — recursive view with types and values
wzltool tree <file> [path] [--depth N]
wzltool --json tree <file> [path] [--depth N]

# Get one or more values — type + value + children names
wzltool get <file> <path> [<path2> ...]
wzltool --json get <file> <path>           # single → object (uses fast partial path read)
wzltool --json get <file> <p1> <p2> <p3>  # multiple → array
```

- Single-path `get` on `.img`, `.wz`, and `.ms` files uses partial path parsing (`open_path` / `parse_image_path`), skipping unrelated sibling subtrees.
- `Vector` nodes report `{"x": x, "y": y}` in JSON mode (and `(x, y)` in text mode); `Canvas` nodes also include `width`, `height`, `format`, and optional `scale`.

### Write operations (modify and save)

```bash
# Set an existing node's value (scalar, Vector "x,y", or Canvas image path)
wzltool set <file> <path> <value> [-o output] [-t type_hint]

# Add a new node (parent must be a container: SubProperty, Canvas, Convex, RawData type 1, Video)
# <value> is optional when -t is a container/null type
wzltool add <file> <path> [value] [-o output] [-t type_hint]

# Remove a node
wzltool rm <file> <path> [-o output]
```

- `-o` / `--output`: write to a different file (default: overwrite input)
- `-t` / `--type`:
  - On `add`: sets the new node's WZ type — `null`, `short`, `int`, `long`, `float`, `double`, `string`, `uol`, `lua`, `vector`, `subproperty`, `convex`, `canvas`, `sound`, `rawdata`, `video`
  - On `set`: only controls how the CLI literal `<value>` is parsed (e.g. `-t string` keeps `"123"` as text). When the parsed value matches the existing node's value family, the node's WZ type is preserved (`Short`/`Long` stay `Short`/`Long` for ints, `Double` stays `Double` for floats, `UOL` stays `UOL` for strings); otherwise the node changes type to match the parsed value (e.g. setting an int on a `Double` turns it into `Int`, or `-t double` on an `Int` turns it into `Float`). To explicitly replace a node with a specific WZ type, use `add -t <type>`
- Without `-t`, values are auto-detected: integers → Int, decimals → Float, otherwise → String
- For large integers (> i32), use `-t long`
- **Container nodes**: omit `<value>` (or pass JSON) to create empty containers:
  ```bash
  wzltool add data.img "stand" -t subproperty -o data_mod.img
  wzltool add data.img "stand/0" sprite.png -t canvas -o data_mod.img
  wzltool add data.img "stand/0/origin" "16,32" -t vector -o data_mod.img
  ```
- **Vector nodes**: pass `"x,y"`, `"[x, y]"`, or `'{"x": 10, "y": 20}'` for `add -t vector` or `set`.
- **Convex nodes**: only accept `Vector` children.
- **Canvas nodes**: pass a PNG file path (handled natively in Rust — no Pillow required) or another image format (requires Pillow). Encodes as BGRA8888. Omitting `<value>` on `add -t canvas` creates a 1×1 transparent placeholder canvas.
- **Binary nodes** (`lua`, `sound`, `rawdata`, `video`): pass a file path or hex string (optional for `sound`/`rawdata`/`video`). Note: WZ format requires a `Lua` property to be the **sole root property** of an image (it cannot live inside a container node or alongside other root properties).

```bash
wzltool set Mob.wz "0100100.img/stand/0" new_sprite.png -o Mob_modified.wz
```

For `patch`, `"op":"set"` on a Canvas node works the same way — `"value"` is treated as a file path:

```json
{"op": "set", "path": "0100100.img/stand/0", "value": "new_sprite.png"}
```

### Batch operations — `patch` (parse once, save once)

Use `patch` when making multiple changes to the same `.wz`, `.ms`, or `.img` file. It opens the file once and saves once, which is significantly faster than chaining individual `set`/`add`/`rm` calls.

```bash
wzltool patch <file> --ops '<json_array>' [-o output]
wzltool --json patch <file> --ops '<json_array>'
```

Each element of the JSON array is an operation object:

| Field | Required | Values |
|-------|----------|--------|
| `op` | yes | `"get"`, `"set"`, `"add"`, `"rm"` |
| `path` | yes | node path (same convention as other commands) |
| `value` | for scalar set/add | scalar, `[x, y]` / `{"x": x, "y": y}` / `"x,y"` (vector), `[[x, y], ...]` (convex), image file path (canvas), file path/hex (binary), or omitted for container/null types |
| `type` | no | type hint: `"null"`, `"short"`, `"int"`, `"long"`, `"float"`, `"double"`, `"string"`, `"uol"`, `"lua"`, `"vector"`, `"subproperty"`, `"convex"`, `"canvas"`, `"sound"`, `"rawdata"`, `"video"` |

Example — read values, create a container + vector + canvas, and remove a node in one call:

```bash
wzltool --json patch Mob.wz --ops '[
  {"op":"get",  "path":"0100100.img/info/maxHP"},
  {"op":"set",  "path":"0100100.img/info/maxHP",   "value":99999},
  {"op":"add",  "path":"0100100.img/custom",       "type":"subproperty"},
  {"op":"add",  "path":"0100100.img/custom/frame", "type":"canvas", "value":"sprite.png"},
  {"op":"add",  "path":"0100100.img/custom/frame/origin", "type":"vector", "value":[16, 32]},
  {"op":"rm",   "path":"0100100.img/info/exp"}
]' -o Mob_patched.wz
```

Output (JSON mode) is an array of result objects, one per operation, each with `"op"` and `"path"`. Errors include an `"error"` field; successful writes include `"saved_to"`. The file is saved only if at least one write operation succeeded.

### Extract operations

```bash
# Extract Canvas as PNG (built-in Rust PNG encoder — no Pillow required; auto-decrypts GMS/MSEA chunked & scaled canvases)
wzltool extract <file> <path> -o output.png

# Extract Sound as raw audio bytes
wzltool extract <file> <path> -o output.mp3

# Extract RawData / Lua / Video payload bytes
wzltool extract <file> <path> -o output.bin
```

`extract` uses partial path reading so extracting one sprite from a large `.wz`/`.ms`/`.img` avoids parsing unrelated subtrees. Non-`.png` image output formats (e.g., `.webp`, `.bmp`) use Pillow if installed.

### XML export / import

```bash
# Export entire image to WZ XML (server mode — metadata only, no binary data)
wzltool xml <file>                          # prints to stdout
wzltool xml <file> -o output.xml            # writes to file
wzltool xml Character.wz "00002000.img" -o 00002000.img.xml
wzltool xml Mob_00000.ms "Mob/0100100.img" -o 0100100.img.xml

# Export a subtree
wzltool xml Character.wz "00002000.img/walk1" -o walk1.xml

# Client mode — includes base64-encoded binary data (Canvas pixels, Sound, Lua, etc.)
wzltool xml <file> --mode client -o output.xml

# Import XML back to IMG (defaults to BMS when -V is auto; pass -V gms/ems if needed)
wzltool xml-import output.xml -o rebuilt.img
wzltool -V gms xml-import output.xml -o rebuilt_gms.img
```

- `--mode server` (default): metadata only — no binary data. Suitable for server tools.
- `--mode client`: binary data base64-encoded in `basedata` attributes. Enables round-trip.
- The XML format matches the WzLib/HaRepacker convention used by server emulators.

### Bulk export — `export`

Walk a `.wz` or `.ms` archive and dump every image to a mirrored directory tree. Useful when you want to edit many images at once or diff/version-control the contents.

```bash
# XML export (default, client mode — binary data preserved)
wzltool export <file.wz|file.ms> -o <out_dir>

# Raw IMG binary export (zero-loss, no XML parsing overhead)
wzltool export <file.wz|file.ms> -o <out_dir> --format img

# Server-mode XML (smaller, metadata only — Canvas/Sound data dropped)
wzltool export <file.wz|file.ms> -o <out_dir> --format xml --mode server
```

Output mirrors the archive folder structure:
```
out_dir/
  UI/UIWindow.img.xml      (xml format)
  Mob/0100100.img          (img format)
```

Defaults: `--format xml --mode client`. Progress is shown on stderr (single-line `\r`-overwrite when interactive).

### Build a WZ or MS archive from a directory tree — `build`

Inverse of `export`: pack a directory of `.img` and/or `.img.xml` files into a complete `.wz` or `.ms` archive.

```bash
# Build a standard WZ archive
wzltool build <src_dir> -o <file.wz> [-e gms|ems|bms] [--patch-version N] [--64bit]

# Build a v220+ MS archive (auto-selected when -o ends with .ms or --ms-version is passed)
wzltool build <src_dir> -o <file.ms> [--ms-version 1|2] [--salt <salt>]
```

- Walks `src_dir` recursively. Files with `.img.xml` are parsed as WZ XML; files with `.img` are treated as already-serialized WZ image binaries (read verbatim).
- **Mixed formats are allowed** — most images can stay as `.img` (fast) and only edited ones need to be `.img.xml`.
- **Same-name conflict** (both `X.img` and `X.img.xml` present): `.xml` wins, a warning is logged to stderr.
- WZ defaults: `-e gms`, `--patch-version 83`, 32-bit. Specify these explicitly to match the source file's region/version.
- MS defaults: `--ms-version 1` (Snow2; use `2` for ChaCha20), `--salt wzlib`. XML entries are automatically serialized with BMS keys inside `.ms` archives.

Round-trip example (export → edit → rebuild):

```bash
wzltool export Custom.wz -o /tmp/dump
# Edit /tmp/dump/UI/UIWindow.img.xml ...
wzltool build /tmp/dump -o Custom.modified.wz -e gms --patch-version 83
```

Note: the rebuilt file is **structurally equivalent** to the original but **not byte-identical** (offsets and string-dedup order are recomputed).

### JSON mode

Add `--json` before the subcommand for machine-readable output. All commands support it.

```bash
wzltool --json tree Base.wz "StandardPDD.img" --depth 2
```

## Property Types

| Type | Value accessor | Description |
|------|---------------|-------------|
| Short | integer | 16-bit signed int |
| Int | integer | 32-bit signed int |
| Long | integer | 64-bit signed int |
| Float | decimal | 32-bit float |
| Double | decimal | 64-bit float |
| String | string | UTF-8 text |
| UOL | string | Path reference (symlink-like) |
| Null | null | No value |
| SubProperty | (container) | Named child nodes |
| Canvas | (binary) | Image data — use `extract` |
| Sound | (binary) | Audio data — use `extract` |
| Vector | (pair) | x, y coordinates |
| Convex | (container) | Array of vectors |
| Lua | (binary) | Lua bytecode blob |
| RawData | (container) | Raw binary with optional child properties (`raw_type == 1`) |
| Video | (binary) | Video data with optional child properties |

Container types (SubProperty, Canvas, Convex, RawData type 1, Video) can have children.
Only containers accept `add` / `rm` operations.

## Typical Workflows

### Inspect a WZ or MS file structure

```bash
wzltool info Character.wz
wzltool ls Character.wz
wzltool ls Character.wz "00002000.img"
wzltool tree Character.wz "00002000.img" --depth 3

wzltool info Mob_00000.ms
wzltool ls Mob_00000.ms Mob
```

### Read specific values

```bash
# Single value (fast partial path parse)
wzltool get Mob.wz "0100100.img/info/maxHP"

# Multiple values in one call
wzltool --json get Mob.wz "0100100.img/info/maxHP" "0100100.img/info/level"
```

### Modify a value and save

```bash
# Save to a new file (safe — preserves original)
wzltool set Mob.wz "0100100.img/info/maxHP" 50000 -o Mob_modified.wz

# Or overwrite in place
wzltool set Mob.wz "0100100.img/info/maxHP" 50000
```

### Apply multiple changes at once (preferred for LLM tool calls)

```bash
# Parse once, apply all changes, save once — much faster than chaining set/add/rm
wzltool --json patch Mob.wz --ops '[
  {"op":"set", "path":"0100100.img/info/maxHP", "value":99999},
  {"op":"set", "path":"0100100.img/info/level", "value":10},
  {"op":"add", "path":"0100100.img/info/newProp", "value":"hello", "type":"string"}
]' -o Mob_modified.wz
```

### Add containers, vectors, and sprites

```bash
wzltool add data.img "stand" -t subproperty -o data_modified.img
wzltool add data_modified.img "stand/0" frame0.png -t canvas
wzltool add data_modified.img "stand/0/origin" "16,32" -t vector
```

### Bulk edit via export + build

When making large or sweeping edits, the dump-edit-rebuild flow is often simpler than chaining `set` / `patch`:

```bash
# 1. Dump everything to XML (works for both .wz and .ms)
wzltool export Custom.wz -o /tmp/dump

# 2. Edit the XMLs in /tmp/dump (any text editor / scripted xmllint / sed)

# 3. Repack
wzltool build /tmp/dump -o Custom.modified.wz -e gms --patch-version 83
```

For partial edits, only the files you change need to be `.img.xml`; leave the rest as `.img` (export with `--format img` first to get them).

### Extract a sprite image

```bash
wzltool extract Character.wz "00002000.img/0/0" -o sprite.png
```

### Extract background music

```bash
wzltool extract Sound.wz "BgmGL.img/Amoria" -o amoria.mp3
```

## Important Notes

- Always use `--json` when you need to parse the output programmatically
- Use `-o` to write to a new file when the user hasn't explicitly asked to overwrite
- Large `.wz` archives use streaming seek-based reads (`WzArchive`) for read-only commands without loading the entire file into memory; `info`, `ls`, single-path `get`, and `extract` only read the directory table and target image/path
- For `.wz` archives, `save` copies unloaded (or evicted) images verbatim without re-parsing them and re-serializes any images currently loaded in cache; saving assembles the output archive in memory (~2–3× archive peak memory)
- Canvas extraction to `.png` and `set`/`add -t canvas` from `.png` use the built-in Rust PNG codec (no Pillow required) and automatically decode GMS/MSEA chunk-encrypted canvases, scaled (`format2`) canvases, and cached `/_Canvas/` `_outlink` shards. Pillow is only needed for non-PNG image formats
- `.ms` archives derive encryption keys from the filename (basename); renaming a `.ms` file prevents decryption unless re-saved under the new name (`save` and `build` automatically use the output filename)
- The default encryption version is `auto` — it probes gms/ems/bms and picks the best fit; pass `-V <version>` only if auto-detection produces wrong results
- `WzFile.detect_version(path)` (Python API) reads only header/directory bytes via seek (for `.wz`) or the image header (for `.img`) and returns the auto-detected variant name as a string
