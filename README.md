# wzlib-rs

MapleStory WZ file parser and writer — Rust core compiled to WebAssembly with a TypeScript wrapper.

Reads and writes `.wz` and `.ms` archives used by MapleStory — directory trees, property trees, canvas images, sound, and video — all in the browser via WASM.

## Features

- **Standard WZ** — parse and save directory trees, IMG properties, version auto-detection, 64-bit support, and seek-based `WzArchive<R>` on-demand reading
- **Hotfix & List WZ** — headerless Data.wz and pre-Big Bang List.wz path indices
- **MS archives** — v220+ `.ms` files: v1 (Snow2) and v2 (ChaCha20) with auto-detection, full read/write for both versions
- **Canvas decoding** — 14 pixel formats (DXT1/3/5, BC7, BGRA4444/8888, RGB565, etc.) → RGBA8888, including `CanvasProperty::decode_rgba` / `decode_canvas_auto` with automatic WZ-key chunk decryption
- **Lazy zero-copy parsing** — `BlobData::Ref` slices into shared `Arc<[u8]>` buffers for Canvas, Sound, RawData, Video, and Lua payloads, plus single-IMG helpers and `resolve_uol`
- **Sound extraction** — MP3/PCM for Web Audio playback
- **Video extraction** — MCV container parsing with frame metadata
- **Encryption** — GMS, EMS/MSEA, BMS/Classic with auto-detection and shared built-in IV keystream cache
- **File saving** — full WZ file packaging (header + directory + images), hotfix Data.wz, and MS file construction
- **Modular Cargo features** — optional `serde`, `xml`, `ms`, `write`, `dxt` (enabled by default); `--no-default-features` trims the Rust core to `aes`, `cipher`, `flate2`, and `thiserror`
- **Small footprint** — ~100KB WASM binary (LTO, `opt-level = "s"`)

## Quick Start

### Prerequisites

- [Rust](https://rustup.rs/) (stable)
- [wasm-pack](https://rustwasm.github.io/wasm-pack/): `cargo install wasm-pack`
- [Node.js](https://nodejs.org/) 18+

### Build

```bash
# Build WASM package (--features wasm is required)
wasm-pack build --target web --out-dir ts-wrapper/wasm-pkg --features wasm

# Build TypeScript wrapper
cd ts-wrapper
npm install
npx tsc
```

### Test

```bash
cargo test
cargo test --no-default-features  # minimal read-only Rust core
cargo llvm-cov --lib              # coverage (requires cargo-llvm-cov)
```

### Cargo Features (Rust Crate)

Default features (`default = ["serde", "xml", "ms", "write", "dxt"]`) preserve full compatibility. Read-only Rust consumers can disable defaults and opt into only what they need:

```toml
# Minimal read-only WZ/IMG parser (aes, cipher, flate2, thiserror)
wzlib-rs = { version = "0.1.6", default-features = false }

# Add DXT/BC7 decoding or .ms support as needed
wzlib-rs = { version = "0.1.6", default-features = false, features = ["dxt", "ms"] }
```

| Feature | Enables |
| --- | --- |
| `serde` | `Serialize`/`Deserialize` derives on properties and metadata |
| `xml` | `export_wz_xml` / `import_wz_xml` (implies `write`) |
| `ms` | v220+ `.ms` archive parsing and writing |
| `write` | `WzFile::save`, `write_image`, `encode_pixels`, `compress_png_data` |
| `dxt` | DXT1 (BC1) and BC7 decompression via `texture2ddecoder` (DXT3/DXT5 are built-in) |
| `wasm` | `wasm-bindgen` JS/TS exports (enables all core features above) |

### Run Demo

```bash
node demo/serve.mjs
# Open http://localhost:8080
```

Drop a `.wz` or `.ms` file to explore directory trees, view images, play sounds, and inspect video metadata.

## Usage

### Rust

```rust
use std::fs::File;
use std::io::BufReader;
use std::sync::Arc;
use wzlib_rs::{
    parse_img_lazy, resolve_uol, DecodeOptions, WzArchive, WzMapleVersion, WzProperty,
};

// Seek-based .wz archive reading without loading the full file into memory
let file = BufReader::new(File::open("Mob.wz")?);
let mut archive = WzArchive::open(file, WzMapleVersion::Gms, Some(83))?;
let parsed = archive.parse_image_lazy("0100100.img")?;
let max_hp = wzlib_rs::get_property_path(&parsed.properties, &["info", "maxHP"])
    .and_then(WzProperty::as_int_coerced);

// Single .img lazy parse + UOL resolution + Canvas auto-decrypt decode
let raw: Arc<[u8]> = Arc::from(std::fs::read("0100100.img")?);
let img = parse_img_lazy(raw, None)?;
if let Some(canvas) = resolve_uol(&img.properties, &["walk", "0"]).and_then(WzProperty::as_canvas) {
    let rgba = canvas.decode_rgba(DecodeOptions::with_iv(img.detected_iv))?;
}
```

### TypeScript / WASM

```typescript
import { WzParser } from "wzlib";

const parser = await WzParser.create();

// Parse a .wz file
const wzData = new Uint8Array(await fetch("Map.wz").then(r => r.arrayBuffer()));
const root = parser.parseFile(wzData, "gms", 83);

// Navigate the tree
const mob = root.resolve("Mob/100100.img");
console.log(mob?.childNames);

// Decode a canvas
const rgba = parser.decodeCanvas(compressedPng, 64, 64, 2);
const imageData = parser.toImageData(rgba, 64, 64);
ctx.putImageData(imageData, 0, 0);

// Parse a .ms file (v220+)
const msData = new Uint8Array(await fetch("Data.ms").then(r => r.arrayBuffer()));
const entries = parser.parseMsFile(msData, "Data.ms");
const imgTree = parser.parseMsImage(msData, "Data.ms", 0);

// Edit and rebuild a hotfix Data.wz
const { properties, blobs } = parser.parseHotfixForEdit(wzData, "bms");
properties.find(p => p.name === "hp").value = 9999;
const saved = parser.buildImage(properties, blobs, "bms");

// Build a .ms file from entries (version: 1 = Snow2, 2 = ChaCha20)
const msEntries = [{ name: "Mob/test.img", entryKey: [...key16] }];
const msSaved = parser.buildMsFile("output.ms", "salt", msEntries, [imageBlob], 2);
```

## Agent Skill (`wzltool`)

Hand this repository to your AI coding agent (Claude Code, Codex, Antigravity, etc.) and ask it to install the `wzltool` skill ([`skill/SKILL.md`](skill/SKILL.md)).

- Prebuilt multi-platform wheels for `wzlib` / `wzltool` are available on [GitHub Releases](https://github.com/apredovic419/wzlib-rs/releases) (`py-wzlib-v*` tags) so your agent can install the CLI directly without building from source.
- See [`wzlib-py/README.md`](wzlib-py/README.md) for the Python API and `wzltool` CLI reference.

## Architecture

```
src/                  Rust core (also compiled to WASM)
├── crypto/           AES, Snow2, ChaCha20, custom encryption, CRC32
├── wz/               WZ/MS/List file parsing + writing, MCV video, properties
├── image/            Pixel format decoders/encoders (DXT, BC7, etc.) → RGBA8888
└── wasm_api.rs       wasm-bindgen exports (parse + save)

wzlib-py/             PyO3 Python bindings (`wzlib`) & `wzltool` CLI
skill/                AI agent skill definition (`SKILL.md` for `wzltool`)

ts-wrapper/src/       TypeScript wrapper
├── wz-parser.ts      High-level WzParser class
├── wz-node.ts        Tree navigation (resolve, walk)
└── types.ts          Shared type definitions

demo/                 Browser file explorer SPA
├── js/               Modular JS (state, tree, property, search, media…)
├── index.html        Entry page
└── styles.css        Styles
```

## Ported From

[Harepacker-resurrected](https://github.com/lastbattle/Harepacker-resurrected) — MapleLib
[WzComparerR2](https://github.com/Kagamia/WzComparerR2) - WzLib
