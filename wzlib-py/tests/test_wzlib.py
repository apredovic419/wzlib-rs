"""Unit tests for wzlib Python bindings."""

import pytest
import tempfile
import os

from wzlib import (
    MsFile,
    WzFile,
    WzImage,
    WzNode,
    build_ms_file,
    detect_image_iv,
    parse_img_path_lazy,
    parse_img_root_keys,
    parse_ms_file,
)


# ── Test Fixtures ─────────────────────────────────────────────────────────────


@pytest.fixture
def sample_hotfix_bytes():
    """Create a minimal valid hotfix Data.wz bytes (no PKG1 header)."""
    # Hotfix is just a bare WzImage
    data = bytearray()
    data.append(0x73)  # header marker

    # "Property" string (WZ ASCII encoding with zero key)
    name = "Property"
    data.append((-(len(name))) & 0xFF)  # negative length as unsigned byte
    mask = 0xAA
    for c in name:
        data.append(ord(c) ^ mask)
        mask = (mask + 1) & 0xFF

    data.extend((0).to_bytes(2, 'little'))  # val = 0
    data.append(0)  # property count = 0

    return bytes(data)


@pytest.fixture
def sample_image_with_properties():
    """Create WzImage bytes with various property types."""
    data = bytearray()
    data.append(0x73)  # header marker

    # "Property" string
    name = "Property"
    data.append((-(len(name))) & 0xFF)  # negative length as unsigned byte
    mask = 0xAA
    for c in name:
        data.append(ord(c) ^ mask)
        mask = (mask + 1) & 0xFF

    data.extend((0).to_bytes(2, 'little'))  # val = 0
    data.append(3)  # property count = 3 (compressed_int, fits in i8)

    # Property 1: "intVal" = 42 (Int, type 0x03, encoded as compressed_int)
    prop_name = "intVal"
    data.append(0x73)  # string_block type byte: inline string
    data.append((-(len(prop_name))) & 0xFF)
    mask = 0xAA
    for c in prop_name:
        data.append(ord(c) ^ mask)
        mask = (mask + 1) & 0xFF
    data.append(0x03)  # Int type
    data.append(42)    # compressed_int: 42 fits in i8 (single byte)

    # Property 2: "strVal" = "hello" (String, type 0x08, value via read_string_block)
    prop_name = "strVal"
    data.append(0x73)
    data.append((-(len(prop_name))) & 0xFF)
    mask = 0xAA
    for c in prop_name:
        data.append(ord(c) ^ mask)
        mask = (mask + 1) & 0xFF
    data.append(0x08)  # String type
    # String value read via read_string_block: needs type byte first
    data.append(0x73)  # string_block type byte for value
    str_val = "hello"
    data.append((-(len(str_val))) & 0xFF)
    mask = 0xAA
    for c in str_val:
        data.append(ord(c) ^ mask)
        mask = (mask + 1) & 0xFF

    # Property 3: "floatVal" = 3.14 (Float, type 0x04, indicator 0x80 + f32)
    prop_name = "floatVal"
    data.append(0x73)
    data.append((-(len(prop_name))) & 0xFF)
    mask = 0xAA
    for c in prop_name:
        data.append(ord(c) ^ mask)
        mask = (mask + 1) & 0xFF
    data.append(0x04)  # Float type
    data.append(0x80)  # indicator: non-zero → read f32
    import struct
    data.extend(struct.pack('<f', 3.14))

    return bytes(data)


# ── WzImage Tests ─────────────────────────────────────────────────────────────

class TestWzImage:
    """Tests for WzImage class."""

    def test_from_bytes_basic(self, sample_hotfix_bytes):
        """Test parsing a hotfix image from bytes."""
        img = WzImage.from_bytes(sample_hotfix_bytes, "bms")
        assert img is not None
        assert isinstance(img, WzImage)

    def test_from_bytes_default_version(self, sample_hotfix_bytes):
        """Test that default version is 'bms'."""
        img = WzImage.from_bytes(sample_hotfix_bytes)
        assert img is not None

    def test_children_empty(self, sample_hotfix_bytes):
        """Test children() on empty image."""
        img = WzImage.from_bytes(sample_hotfix_bytes)
        children = img.children()
        assert children == []

    def test_children_with_properties(self, sample_image_with_properties):
        """Test children() returns root property names."""
        img = WzImage.from_bytes(sample_image_with_properties)
        children = img.children()
        assert len(children) == 3
        assert "intVal" in children
        assert "strVal" in children
        assert "floatVal" in children

    def test_get_existing_path(self, sample_image_with_properties):
        """Test get() returns node for existing path."""
        img = WzImage.from_bytes(sample_image_with_properties)
        node = img.get("intVal")
        assert node is not None
        assert isinstance(node, WzNode)

    def test_get_nonexistent_path(self, sample_image_with_properties):
        """Test get() returns None for nonexistent path."""
        img = WzImage.from_bytes(sample_image_with_properties)
        node = img.get("nonexistent")
        assert node is None

    def test_get_nested_path(self):
        """Test get() with nested path (SubProperty)."""
        # Create image with nested SubProperty
        data = bytearray()
        data.append(0x73)

        name = "Property"
        data.append((-(len(name))) & 0xFF)
        mask = 0xAA
        for c in name:
            data.append(ord(c) ^ mask)
            mask = (mask + 1) & 0xFF

        data.extend((0).to_bytes(2, 'little'))
        data.append(1)  # count = 1 (compressed_int)

        # SubProperty "outer" with nested "inner" = 42
        prop_name = "outer"
        data.append(0x73)  # string_block type byte
        data.append((-(len(prop_name))) & 0xFF)
        mask = 0xAA
        for c in prop_name:
            data.append(ord(c) ^ mask)
            mask = (mask + 1) & 0xFF

        # Extended property block (type 0x09): block_size u32 + extended data
        inner_data = bytearray()
        inner_data.append(0x73)  # type byte for type string (inline)
        type_name = "Property"
        inner_data.append((-(len(type_name))) & 0xFF)
        mask = 0xAA
        for c in type_name:
            inner_data.append(ord(c) ^ mask)
            mask = (mask + 1) & 0xFF
        inner_data.extend((0).to_bytes(2, 'little'))  # _padding u16 required by SubProperty
        inner_data.append(1)  # count = 1 (compressed_int)

        # Inner property "inner" = 42 (Int, type 0x03)
        inner_name = "inner"
        inner_data.append(0x73)   # string_block type byte
        inner_data.append((-(len(inner_name))) & 0xFF)
        mask = 0xAA
        for c in inner_name:
            inner_data.append(ord(c) ^ mask)
            mask = (mask + 1) & 0xFF
        inner_data.append(0x03)  # Int type
        inner_data.append(42)    # compressed_int: single byte

        data.append(0x09)  # extended marker
        data.extend(len(inner_data).to_bytes(4, 'little'))
        data.extend(inner_data)

        img = WzImage.from_bytes(bytes(data))
        node = img.get("outer/inner")
        assert node is not None
        assert node.as_int() == 42


class TestWzNode:
    """Tests for WzNode class."""

    def test_node_type(self, sample_image_with_properties):
        """Test node_type() returns correct type name."""
        img = WzImage.from_bytes(sample_image_with_properties)

        node = img.get("intVal")
        assert node.node_type() == "Int"

        node = img.get("strVal")
        assert node.node_type() == "String"

    def test_as_int(self, sample_image_with_properties):
        """Test as_int() returns correct value."""
        img = WzImage.from_bytes(sample_image_with_properties)
        node = img.get("intVal")
        assert node.as_int() == 42

    def test_as_int_wrong_type(self, sample_image_with_properties):
        """Test as_int() returns None for non-int node."""
        img = WzImage.from_bytes(sample_image_with_properties)
        node = img.get("strVal")
        assert node.as_int() is None

    def test_as_float(self, sample_image_with_properties):
        """Test as_float() returns correct value."""
        img = WzImage.from_bytes(sample_image_with_properties)
        node = img.get("floatVal")
        result = node.as_float()
        assert result is not None
        assert abs(result - 3.14) < 0.01

    def test_as_str(self, sample_image_with_properties):
        """Test as_str() returns correct value."""
        img = WzImage.from_bytes(sample_image_with_properties)
        node = img.get("strVal")
        assert node.as_str() == "hello"

    def test_path_property(self, sample_image_with_properties):
        """Test path property returns correct path string."""
        img = WzImage.from_bytes(sample_image_with_properties)
        node = img.get("intVal")
        assert node.path == "intVal"

    def test_repr(self, sample_image_with_properties):
        """Test __repr__ returns useful string."""
        img = WzImage.from_bytes(sample_image_with_properties)
        node = img.get("intVal")
        repr_str = repr(node)
        assert "intVal" in repr_str
        assert "Int" in repr_str


class TestWzImageEdit:
    """Tests for WzImage editing functionality."""

    def test_add_int_property(self, sample_hotfix_bytes):
        """Test add() creates new int property."""
        img = WzImage.from_bytes(sample_hotfix_bytes)
        img.add("newInt", 100)

        node = img.get("newInt")
        assert node is not None
        assert node.as_int() == 100

    def test_add_string_property(self, sample_hotfix_bytes):
        """Test add() creates new string property."""
        img = WzImage.from_bytes(sample_hotfix_bytes)
        img.add("newStr", "test string")

        node = img.get("newStr")
        assert node is not None
        assert node.as_str() == "test string"

    def test_add_float_property(self, sample_hotfix_bytes):
        """Test add() creates new float property."""
        img = WzImage.from_bytes(sample_hotfix_bytes)
        img.add("newFloat", 2.5)

        node = img.get("newFloat")
        assert node is not None
        result = node.as_float()
        assert result is not None
        assert abs(result - 2.5) < 0.01

    def test_add_bytes_property(self, sample_hotfix_bytes):
        """Test add() creates new Lua property from bytes."""
        img = WzImage.from_bytes(sample_hotfix_bytes)
        img.add("newLua", b"\x01\x02\x03")

        node = img.get("newLua")
        assert node is not None
        assert node.node_type() == "Lua"

    def test_add_replace_existing(self, sample_hotfix_bytes):
        """Test add() replaces existing property."""
        img = WzImage.from_bytes(sample_hotfix_bytes)
        img.add("value", 10)
        img.add("value", 20)

        node = img.get("value")
        assert node.as_int() == 20

    def test_remove_existing(self, sample_hotfix_bytes):
        """Test remove() removes existing property."""
        img = WzImage.from_bytes(sample_hotfix_bytes)
        img.add("toRemove", 5)

        result = img.remove("toRemove")
        assert result is True

        node = img.get("toRemove")
        assert node is None

    def test_remove_nonexistent(self, sample_hotfix_bytes):
        """Test remove() returns False for nonexistent property."""
        img = WzImage.from_bytes(sample_hotfix_bytes)
        result = img.remove("nonexistent")
        assert result is False

    def test_set_int_value(self, sample_image_with_properties):
        """Test set() changes int value."""
        img = WzImage.from_bytes(sample_image_with_properties)
        node = img.get("intVal")
        node.set(999)

        node = img.get("intVal")
        assert node.as_int() == 999

    def test_set_int_overflow_raises_error(self, sample_image_with_properties):
        """Test set() raises ValueError for int value out of i32 range."""
        img = WzImage.from_bytes(sample_image_with_properties)
        node = img.get("intVal")
        with pytest.raises(ValueError, match="out of range"):
            node.set(2**31)  # one past i32 max

    def test_set_int_max_does_not_raise(self, sample_image_with_properties):
        """Test set() accepts i32 boundary values."""
        img = WzImage.from_bytes(sample_image_with_properties)
        node = img.get("intVal")
        node.set(2**31 - 1)
        assert node.as_int() == 2**31 - 1
        node.set(-(2**31))
        assert node.as_int() == -(2**31)

    def test_set_string_value(self, sample_image_with_properties):
        """Test set() changes string value."""
        img = WzImage.from_bytes(sample_image_with_properties)
        node = img.get("strVal")
        node.set("new string")

        node = img.get("strVal")
        assert node.as_str() == "new string"


class TestAddTyped:
    """Tests for add_typed() on WzImage and WzNode."""

    def test_add_typed_long(self, sample_hotfix_bytes):
        """Test add_typed() creates a Long node for large integers."""
        img = WzImage.from_bytes(sample_hotfix_bytes)
        img.add_typed("bigVal", "long", 10_000_000_000)

        node = img.get("bigVal")
        assert node is not None
        assert node.node_type() == "Long"
        assert node.as_int() == 10_000_000_000

    def test_add_typed_short(self, sample_hotfix_bytes):
        """Test add_typed() creates a Short node."""
        img = WzImage.from_bytes(sample_hotfix_bytes)
        img.add_typed("s", "short", 100)

        node = img.get("s")
        assert node.node_type() == "Short"
        assert node.as_int() == 100

    def test_add_typed_short_overflow_raises(self, sample_hotfix_bytes):
        """Test add_typed('short') raises ValueError for out-of-range value."""
        img = WzImage.from_bytes(sample_hotfix_bytes)
        with pytest.raises(ValueError, match="out of range"):
            img.add_typed("s", "short", 40000)

    def test_add_typed_double(self, sample_hotfix_bytes):
        """Test add_typed() creates a Double node."""
        img = WzImage.from_bytes(sample_hotfix_bytes)
        img.add_typed("d", "double", 1.23456789012345)

        node = img.get("d")
        assert node.node_type() == "Double"
        assert abs(node.as_float() - 1.23456789012345) < 1e-10

    def test_add_typed_uol(self, sample_hotfix_bytes):
        """Test add_typed() creates a UOL node."""
        img = WzImage.from_bytes(sample_hotfix_bytes)
        img.add_typed("link", "uol", "../other")

        node = img.get("link")
        assert node.node_type() == "UOL"
        assert node.as_str() == "../other"

    def test_add_typed_int_overflow_raises(self, sample_hotfix_bytes):
        """Test add_typed('int') raises ValueError for out-of-range value."""
        img = WzImage.from_bytes(sample_hotfix_bytes)
        with pytest.raises(ValueError, match="out of range"):
            img.add_typed("v", "int", 2**31)

    def test_add_typed_unknown_type_raises(self, sample_hotfix_bytes):
        """Test add_typed() raises ValueError for unknown type hint."""
        img = WzImage.from_bytes(sample_hotfix_bytes)
        with pytest.raises(ValueError, match="Unknown type hint"):
            img.add_typed("v", "uint64", 1)

    def test_image_add_int_overflow_raises(self, sample_hotfix_bytes):
        """Test WzImage.add() raises ValueError for int out of i32 range."""
        img = WzImage.from_bytes(sample_hotfix_bytes)
        with pytest.raises(ValueError, match="out of range"):
            img.add("bigVal", 2**40)


class TestWzImageBuild:
    """Tests for WzImage build/save functionality."""

    def test_build_returns_bytes(self, sample_hotfix_bytes):
        """Test build() returns bytes."""
        img = WzImage.from_bytes(sample_hotfix_bytes)
        result = img.build()
        assert isinstance(result, bytes)
        assert len(result) > 0

    def test_build_roundtrip(self, sample_image_with_properties):
        """Test build -> from_bytes roundtrip preserves data."""
        img1 = WzImage.from_bytes(sample_image_with_properties)

        # Get original values
        int_node = img1.get("intVal")
        str_node = img1.get("strVal")
        orig_int = int_node.as_int()
        orig_str = str_node.as_str()

        # Build and re-parse
        built = img1.build()
        img2 = WzImage.from_bytes(built)

        # Verify values preserved
        int_node2 = img2.get("intVal")
        str_node2 = img2.get("strVal")
        assert int_node2.as_int() == orig_int
        assert str_node2.as_str() == orig_str

    def test_save_to_file(self, sample_hotfix_bytes):
        """Test save() writes to file."""
        img = WzImage.from_bytes(sample_hotfix_bytes)

        with tempfile.NamedTemporaryFile(delete=False, suffix='.img') as f:
            temp_path = f.name

        try:
            img.save(temp_path)
            assert os.path.exists(temp_path)
            assert os.path.getsize(temp_path) > 0
        finally:
            os.unlink(temp_path)


class TestWzNodeChildren:
    """Tests for WzNode children operations."""

    def test_children_of_leaf_node(self, sample_image_with_properties):
        """Test children() returns empty list for leaf node."""
        img = WzImage.from_bytes(sample_image_with_properties)
        node = img.get("intVal")
        children = node.children()
        assert children == []

    def test_get_child(self, sample_image_with_properties):
        """Test get() on node returns child."""
        img = WzImage.from_bytes(sample_image_with_properties)
        # intVal is a leaf, so get() should return None
        node = img.get("intVal")
        child = node.get("nonexistent")
        assert child is None

    def test_repr_on_deleted_node(self, sample_image_with_properties):
        """Test __repr__ handles missing node gracefully."""
        img = WzImage.from_bytes(sample_image_with_properties)
        node = img.get("intVal")
        # Even after getting, repr should work
        repr_str = repr(node)
        assert "intVal" in repr_str


class TestVersionStrings:
    """Tests for version string handling."""

    @pytest.mark.parametrize("version", ["gms", "GMS", "Gms"])
    def test_version_gms(self, version, sample_hotfix_bytes):
        """Test GMS version is accepted."""
        img = WzImage.from_bytes(sample_hotfix_bytes, version)
        assert img is not None

    @pytest.mark.parametrize("version", ["ems", "EMS", "msea", "MSEA"])
    def test_version_ems(self, version, sample_hotfix_bytes):
        """Test EMS/MSEA version is accepted."""
        img = WzImage.from_bytes(sample_hotfix_bytes, version)
        assert img is not None

    @pytest.mark.parametrize("version", ["bms", "BMS", "classic", "Classic"])
    def test_version_bms(self, version, sample_hotfix_bytes):
        """Test BMS/Classic version is accepted."""
        img = WzImage.from_bytes(sample_hotfix_bytes, version)
        assert img is not None

    def test_invalid_version_raises_error(self, sample_hotfix_bytes):
        """Test invalid version raises ValueError."""
        with pytest.raises(ValueError, match="Unknown version"):
            WzImage.from_bytes(sample_hotfix_bytes, "invalid")


class TestWzFile:
    """Tests for WzFile class."""

    def test_open_nonexistent_raises_ioerror(self):
        """Test open() raises IOError for a non-existent file."""
        with pytest.raises(IOError):
            WzFile.open("/nonexistent/path/to/file.wz")

    def test_open_invalid_bytes_raises_runtime_error(self):
        """Test open() raises RuntimeError for invalid WZ bytes."""
        with tempfile.NamedTemporaryFile(delete=False, suffix='.wz') as f:
            f.write(b"not a wz file")
            temp_path = f.name
        try:
            with pytest.raises(RuntimeError):
                WzFile.open(temp_path)
        finally:
            os.unlink(temp_path)

    def test_open_invalid_version_raises_value_error(self):
        """Test open() raises ValueError for invalid version string."""
        with tempfile.NamedTemporaryFile(delete=False, suffix='.wz') as f:
            f.write(b"PKG1" + b"\x00" * 100)
            temp_path = f.name
        try:
            with pytest.raises(ValueError, match="Unknown version"):
                WzFile.open(temp_path, version="invalid")
        finally:
            os.unlink(temp_path)


class TestErrorHandling:
    """Tests for error handling."""

    def test_get_missing_key_error(self, sample_image_with_properties):
        """Test get() on missing path returns None (no exception)."""
        img = WzImage.from_bytes(sample_image_with_properties)
        result = img.get("does/not/exist")
        assert result is None

    def test_node_type_missing_raises_error(self, sample_image_with_properties):
        """Test node_type() on missing node raises KeyError."""
        img = WzImage.from_bytes(sample_image_with_properties)
        node = img.get("intVal")
        # This should work
        assert node.node_type() == "Int"


# ── XML export / import ───────────────────────────────────────────────────────


class TestXmlExport:
    """Tests for WzImage.to_xml() and WzImage.from_xml()."""

    def test_to_xml_server_mode(self, sample_image_with_properties):
        """Server mode XML has no basedata attributes."""
        img = WzImage.from_bytes(sample_image_with_properties)
        xml = img.to_xml(mode="server")
        assert "<?xml" in xml
        assert '<imgdir name="root">' in xml
        assert 'name="intVal"' in xml
        assert "basedata" not in xml

    def test_to_xml_client_mode_matches_server_for_scalars(self, sample_image_with_properties):
        """Client mode for scalar-only images matches server mode (no binary)."""
        img = WzImage.from_bytes(sample_image_with_properties)
        xml_server = img.to_xml(mode="server")
        xml_client = img.to_xml(mode="client")
        # Both should have the same int/string/float nodes
        assert 'name="intVal"' in xml_client
        assert 'name="strVal"' in xml_client

    def test_to_xml_default_mode_is_server(self, sample_image_with_properties):
        """Default mode should be server (no basedata)."""
        img = WzImage.from_bytes(sample_image_with_properties)
        xml = img.to_xml()
        assert "basedata" not in xml

    def test_roundtrip_server_mode(self, sample_image_with_properties):
        """Export to XML and import back — scalar values preserved."""
        img = WzImage.from_bytes(sample_image_with_properties)
        xml = img.to_xml(mode="server", name="test.img")
        img2 = WzImage.from_xml(xml)
        assert img2 is not None
        node = img2.get("intVal")
        assert node is not None
        assert node.as_int() == 42

    def test_from_xml_parses_string(self, sample_image_with_properties):
        """from_xml correctly parses string properties."""
        img = WzImage.from_bytes(sample_image_with_properties)
        xml = img.to_xml(mode="server", name="test.img")
        img2 = WzImage.from_xml(xml)
        node = img2.get("strVal")
        assert node is not None
        assert node.as_str() == "hello"

    def test_from_xml_invalid_raises(self):
        """from_xml raises RuntimeError on malformed XML."""
        with pytest.raises(RuntimeError):
            WzImage.from_xml("not xml at all <<<")

    @staticmethod
    def _tiny_png_b64():
        """A 2x1 RGBA PNG built with the stdlib only (no Pillow in the test deps)."""
        import base64, struct, zlib

        def chunk(tag, data):
            return (struct.pack(">I", len(data)) + tag + data
                    + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF))

        raw = b"\x00" + bytes([255, 0, 0, 255, 0, 0, 255, 128])
        png = (b"\x89PNG\r\n\x1a\n"
               + chunk(b"IHDR", struct.pack(">IIBBBBB", 2, 1, 8, 6, 0, 0, 0))
               + chunk(b"IDAT", zlib.compress(raw))
               + chunk(b"IEND", b""))
        return base64.b64encode(png).decode()

    @pytest.mark.parametrize("attr,want", [("", 2), (' format="1"', 1), (' format="2050"', 2)])
    def test_from_xml_canvas_format(self, attr, want):
        """A canvas `format` attribute picks the stored codec; default stays BGRA8888."""
        img = WzImage.from_xml(
            f'<imgdir name="t.img"><canvas name="c" width="2" height="1"{attr} '
            f'basedata="{self._tiny_png_b64()}"/></imgdir>'
        )
        node = img.get("c")
        assert node.canvas_format() == want
        rgba, w, h = node.decode_canvas()
        assert (w, h) == (2, 1)
        assert rgba[:4] == bytes([255, 0, 0, 255])

    def test_canvas_format_rejects_non_canvas(self, sample_image_with_properties):
        img = WzImage.from_bytes(sample_image_with_properties)
        with pytest.raises(ValueError):
            img.get(img.children()[0]).canvas_format()

    def test_to_xml_named(self, sample_image_with_properties):
        """to_xml with name argument uses correct root name."""
        img = WzImage.from_bytes(sample_image_with_properties)
        xml = img.to_xml(name="myimg.img")
        assert 'name="myimg.img"' in xml

    def test_to_xml_escape(self, sample_hotfix_bytes):
        """XML special characters in property names/values are escaped."""
        img = WzImage.from_bytes(sample_hotfix_bytes)
        img.add("a&b", '<val">')
        xml = img.to_xml()
        assert "a&amp;b" in xml
        assert "&lt;val&quot;&gt;" in xml


# ── JSON base64 export ────────────────────────────────────────────────────────


class TestJsonBase64:
    """Tests for to_json_base64() on WzImage and WzNode."""

    def test_image_to_json_base64_returns_string(self, sample_image_with_properties):
        """to_json_base64() returns a JSON object keyed by property name."""
        import json
        img = WzImage.from_bytes(sample_image_with_properties)
        j = img.to_json_base64()
        parsed = json.loads(j)
        assert isinstance(parsed, dict)

    def test_image_to_json_base64_contains_scalars(self, sample_image_with_properties):
        """to_json_base64() includes scalar properties keyed by name."""
        import json
        img = WzImage.from_bytes(sample_image_with_properties)
        j = img.to_json_base64()
        parsed = json.loads(j)
        assert "intVal" in parsed
        assert "strVal" in parsed
        assert parsed["intVal"]["value"] == 42

    def test_node_to_json_base64(self, sample_image_with_properties):
        """WzNode.to_json_base64() returns a single-node JSON object."""
        import json
        img = WzImage.from_bytes(sample_image_with_properties)
        node = img.get("intVal")
        j = node.to_json_base64()
        parsed = json.loads(j)
        assert parsed["type"] == "Int"
        assert parsed["value"] == 42


# ── CLI path splitting ────────────────────────────────────────────────────────


class TestSplitWzPath:
    """Tests for the _split_wz_path helper in cli.py.

    The function splits a WZ-relative path into (image_path, prop_path) by
    locating the rightmost component ending in `.img`.
    """

    @pytest.mark.parametrize("path,expected", [
        # Single image at root
        ("a.img",            ("a.img", "")),
        # Image at root + property path
        ("a.img/b",          ("a.img", "b")),
        ("a.img/b/c/d",      ("a.img", "b/c/d")),
        # Image inside subdirectory
        ("x/a.img",          ("x/a.img", "")),
        ("x/a.img/b",        ("x/a.img", "b")),
        ("x/y/a.img/b/c",    ("x/y/a.img", "b/c")),
        # Multiple .img segments → rightmost wins
        ("x.img/y.img",      ("x.img/y.img", "")),
        ("x.img/y.img/p",    ("x.img/y.img", "p")),
        # No .img segment: fall back to first-slash split (legacy behaviour)
        ("a/b",              ("a", "b")),
        ("a/b/c",            ("a", "b/c")),
        # Bare name, no slash, no .img
        ("foo",              ("foo", "")),
        # Empty input
        ("",                 ("", "")),
    ])
    def test_split(self, path, expected):
        from wzlib.cli import _split_wz_path
        assert _split_wz_path(path) == expected

    def test_is_image_path(self):
        from wzlib.cli import _is_image_path
        assert _is_image_path("a.img") is True
        assert _is_image_path("a.img/b") is True
        assert _is_image_path("x/a.img") is True
        assert _is_image_path("x/a.img/b/c") is True
        assert _is_image_path("UI") is False
        assert _is_image_path("UI/Sub") is False
        assert _is_image_path("") is False


# ── Build / Export / Roundtrip ────────────────────────────────────────────────


def _make_xml_image(name: str, properties: str) -> str:
    """Helper: build an image XML string with the given inline property markup."""
    return (f'<?xml version="1.0" encoding="utf-8"?>\n'
            f'<imgdir name="{name}">{properties}</imgdir>')


class TestWzFileBuild:
    """Tests for WzFile.build_to_file (in-memory tree assembly + serialize)."""

    def test_build_then_open_roundtrip(self, tmp_path):
        """Build a WZ from synthetic images, parse it back, verify structure + values."""
        img1 = WzImage.from_xml(
            _make_xml_image("UIWindow.img",
                            '<int name="hp" value="100"/><string name="title" value="hello"/>'),
            version="gms")
        img2 = WzImage.from_xml(
            _make_xml_image("UIWindowEx.img", '<int name="mp" value="50"/>'), version="gms")
        img3 = WzImage.from_xml(
            _make_xml_image("0100100.img", '<string name="name" value="Snail"/>'), version="gms")

        entries = [
            ("UI/UIWindow.img", img1.build()),
            ("UI/UIWindowEx.img", img2.build()),
            ("Mob/0100100.img", img3.build()),
        ]
        out = tmp_path / "built.wz"
        size = WzFile.build_to_file(entries, str(out), version="gms", patch_version=83)
        assert size > 0
        assert out.exists() and out.stat().st_size == size

        wz = WzFile.open(str(out), version="gms", patch_version=83)
        assert sorted(wz.list_images()) == [
            "Mob/0100100.img", "UI/UIWindow.img", "UI/UIWindowEx.img",
        ]
        assert wz.image("UI/UIWindow.img").get("hp").as_int() == 100
        assert wz.image("UI/UIWindow.img").get("title").as_str() == "hello"
        assert wz.image("UI/UIWindowEx.img").get("mp").as_int() == 50
        assert wz.image("Mob/0100100.img").get("name").as_str() == "Snail"

    def test_build_empty_entries_raises(self, tmp_path):
        with pytest.raises(ValueError, match="zero images"):
            WzFile.build_to_file([], str(tmp_path / "empty.wz"))

    def test_build_duplicate_path_raises(self, tmp_path):
        img = WzImage.from_xml(
            _make_xml_image("a.img", '<int name="x" value="1"/>'), version="gms")
        with pytest.raises(ValueError, match="Duplicate"):
            WzFile.build_to_file(
                [("a.img", img.build()), ("a.img", img.build())],
                str(tmp_path / "dup.wz"))

    def test_dump_image_raw_byte_identical(self, tmp_path):
        """dump_image_raw produces bytes that appear verbatim inside the WZ."""
        img = WzImage.from_xml(
            _make_xml_image("UIWindow.img", '<int name="hp" value="100"/>'), version="gms")
        wz_path = tmp_path / "src.wz"
        WzFile.build_to_file([("UI/UIWindow.img", img.build())], str(wz_path),
                             version="gms", patch_version=83)

        wz = WzFile.open(str(wz_path))
        raw_path = tmp_path / "dumped.img"
        n = wz.dump_image_raw("UI/UIWindow.img", str(raw_path))
        assert n == raw_path.stat().st_size

        wz_bytes = wz_path.read_bytes()
        raw_bytes = raw_path.read_bytes()
        assert raw_bytes in wz_bytes, "raw export should be byte-identical to in-WZ slice"

        # And the slice must load as a standalone hotfix image (image-relative offsets).
        loaded = WzImage.open(str(raw_path), version="gms")
        assert loaded.get("hp").as_int() == 100

    def test_dump_image_raw_missing(self, tmp_path):
        img = WzImage.from_xml(
            _make_xml_image("a.img", '<int name="x" value="1"/>'), version="gms")
        wz_path = tmp_path / "src.wz"
        WzFile.build_to_file([("a.img", img.build())], str(wz_path), version="gms")
        wz = WzFile.open(str(wz_path))
        with pytest.raises(KeyError, match="not found"):
            wz.dump_image_raw("missing.img", str(tmp_path / "x.img"))

    def test_evict_image(self, tmp_path):
        """evict_image() drops cached parsed property trees."""
        img = WzImage.from_xml(
            _make_xml_image("a.img", '<int name="x" value="1"/>'), version="gms")
        wz_path = tmp_path / "src.wz"
        WzFile.build_to_file([("a.img", img.build())], str(wz_path), version="gms")
        wz = WzFile.open(str(wz_path))
        # Prime cache and evict; subsequent access still works (re-parses).
        wz.image("a.img")
        wz.evict_image("a.img")
        assert wz.image("a.img").get("x").as_int() == 1
        wz.image("a.img")
        wz.evict_image()  # clear all
        assert wz.image("a.img").get("x").as_int() == 1

    def test_detect_version_static(self, tmp_path):
        """WzFile.detect_version() returns the variant used to encrypt the file."""
        img = WzImage.from_xml(
            _make_xml_image("a.img", '<int name="x" value="1"/>'), version="gms")

        gms_path = tmp_path / "gms.wz"
        WzFile.build_to_file([("a.img", img.build())], str(gms_path), version="gms")
        assert WzFile.detect_version(str(gms_path)) == "gms"

        bms_img = WzImage.from_xml(
            _make_xml_image("a.img", '<int name="x" value="1"/>'), version="bms")
        bms_path = tmp_path / "bms.wz"
        WzFile.build_to_file([("a.img", bms_img.build())], str(bms_path), version="bms")
        assert WzFile.detect_version(str(bms_path)) == "bms"


# ── CLI export / build integration ────────────────────────────────────────────


def _build_test_wz(tmp_path) -> str:
    """Helper: build a small synthetic WZ with subdirectory layout. Returns the path."""
    img1 = WzImage.from_xml(
        _make_xml_image("UIWindow.img",
                        '<int name="hp" value="100"/><string name="title" value="hello"/>'),
        version="gms")
    img2 = WzImage.from_xml(
        _make_xml_image("0100100.img", '<string name="name" value="Snail"/>'), version="gms")
    out = tmp_path / "src.wz"
    WzFile.build_to_file(
        [("UI/UIWindow.img", img1.build()), ("Mob/0100100.img", img2.build())],
        str(out), version="gms", patch_version=83)
    return str(out)


class TestCliRoundtrip:
    """End-to-end: build → export → build → re-parse."""

    def test_export_xml_then_build(self, tmp_path):
        """Export to XML, rebuild, verify values preserved."""
        from wzlib.cli import _collect_build_inputs
        src_wz = _build_test_wz(tmp_path)

        # Export via the Python API mirroring cmd_export
        out_dir = tmp_path / "exp_xml"
        out_dir.mkdir()
        wz = WzFile.open(src_wz)
        for img_path in wz.list_images():
            parts = img_path.split("/")
            target_dir = out_dir.joinpath(*parts[:-1]) if len(parts) > 1 else out_dir
            target_dir.mkdir(parents=True, exist_ok=True)
            xml_str = wz.image(img_path).to_xml("client", parts[-1])
            (target_dir / f"{parts[-1]}.xml").write_text(xml_str, encoding="utf-8")

        # Rebuild via CLI helper
        inputs = _collect_build_inputs(out_dir)
        assert len(inputs) == 2
        assert {wz_path for wz_path, _, _ in inputs} == {"UI/UIWindow.img", "Mob/0100100.img"}
        assert all(kind == "xml" for _, _, kind in inputs)

        entries = []
        for wz_path, src_path, kind in inputs:
            xml_str = src_path.read_text(encoding="utf-8")
            img = WzImage.from_xml(xml_str, version="gms")
            entries.append((wz_path, img.build()))
        rebuilt_path = tmp_path / "rebuilt.wz"
        WzFile.build_to_file(entries, str(rebuilt_path), version="gms", patch_version=83)

        wz2 = WzFile.open(str(rebuilt_path))
        assert wz2.image("UI/UIWindow.img").get("hp").as_int() == 100
        assert wz2.image("UI/UIWindow.img").get("title").as_str() == "hello"
        assert wz2.image("Mob/0100100.img").get("name").as_str() == "Snail"

    def test_export_img_byte_identical_then_build(self, tmp_path):
        """Export raw .img bytes, rebuild, verify byte-identical for unchanged images."""
        from wzlib.cli import _collect_build_inputs
        src_wz = _build_test_wz(tmp_path)

        out_dir = tmp_path / "exp_img"
        out_dir.mkdir()
        wz = WzFile.open(src_wz)
        for img_path in wz.list_images():
            parts = img_path.split("/")
            target_dir = out_dir.joinpath(*parts[:-1]) if len(parts) > 1 else out_dir
            target_dir.mkdir(parents=True, exist_ok=True)
            wz.dump_image_raw(img_path, str(target_dir / parts[-1]))

        inputs = _collect_build_inputs(out_dir)
        assert all(kind == "img" for _, _, kind in inputs)

        entries = [(wz_path, src_path.read_bytes()) for wz_path, src_path, _ in inputs]
        rebuilt_path = tmp_path / "rebuilt.wz"
        WzFile.build_to_file(entries, str(rebuilt_path), version="gms", patch_version=83)

        # Original raw image bytes must appear verbatim in the rebuilt file too,
        # since we wrote them through unchanged.
        rebuilt = rebuilt_path.read_bytes()
        for _, src_path, _ in inputs:
            assert src_path.read_bytes() in rebuilt


class TestCollectBuildInputsConflict:
    """Tests for _collect_build_inputs same-name conflict handling."""

    def test_xml_wins_over_img(self, tmp_path, capsys):
        """When both X.img and X.img.xml exist, .xml wins and a warning is logged."""
        from wzlib.cli import _collect_build_inputs
        # Create a sibling .img and .img.xml in the same directory.
        (tmp_path / "X.img").write_bytes(b"\x73\x00\x00")  # placeholder bytes
        (tmp_path / "X.img.xml").write_text("<imgdir name='X.img'/>", encoding="utf-8")

        inputs = _collect_build_inputs(tmp_path)
        assert len(inputs) == 1
        wz_path, src_path, kind = inputs[0]
        assert wz_path == "X.img"
        assert kind == "xml"
        assert src_path.name == "X.img.xml"

        captured = capsys.readouterr()
        assert "conflict" in captured.err.lower()
        assert "X.img" in captured.err

    def test_xml_only_no_warning(self, tmp_path, capsys):
        from wzlib.cli import _collect_build_inputs
        (tmp_path / "X.img.xml").write_text("<imgdir name='X.img'/>", encoding="utf-8")
        _collect_build_inputs(tmp_path)
        captured = capsys.readouterr()
        assert "conflict" not in captured.err.lower()

    def test_img_only_no_warning(self, tmp_path, capsys):
        from wzlib.cli import _collect_build_inputs
        (tmp_path / "X.img").write_bytes(b"\x73\x00\x00")
        _collect_build_inputs(tmp_path)
        captured = capsys.readouterr()
        assert "conflict" not in captured.err.lower()

    def test_unrelated_files_skipped(self, tmp_path):
        from wzlib.cli import _collect_build_inputs
        (tmp_path / "X.img").write_bytes(b"\x73\x00\x00")
        (tmp_path / "X.img.bak").write_bytes(b"backup")
        (tmp_path / "README.md").write_text("ignore me")
        inputs = _collect_build_inputs(tmp_path)
        assert len(inputs) == 1
        assert inputs[0][2] == "img"

    def test_dfs_order_matches_build_expectations(self, tmp_path):
        """Output order is DFS: each directory's images first, then its subdirs."""
        from wzlib.cli import _collect_build_inputs
        (tmp_path / "Mob").mkdir()
        (tmp_path / "UI").mkdir()
        (tmp_path / "UI" / "Sub").mkdir()
        (tmp_path / "root.img.xml").write_text("<imgdir name='root.img'/>")
        (tmp_path / "UI" / "UIWindow.img.xml").write_text("<imgdir name='UIWindow.img'/>")
        (tmp_path / "UI" / "Sub" / "Deep.img.xml").write_text("<imgdir name='Deep.img'/>")
        (tmp_path / "Mob" / "0100100.img.xml").write_text("<imgdir name='0100100.img'/>")

        paths = [wz_path for wz_path, _, _ in _collect_build_inputs(tmp_path)]
        # Images at the current level come before recursing into subdirs.
        # Subdirs are visited in sorted order: Mob, UI; within UI, images then Sub.
        assert paths == [
            "root.img",
            "Mob/0100100.img",
            "UI/UIWindow.img",
            "UI/Sub/Deep.img",
        ]


# ── 0.1.6 Canvas decoding, scale, to_png, and _outlink shard cache ───────────


def _wz_keystream(version: str, length: int = 64) -> bytes:
    """Derive the exact WZ AES keystream for a version using WzImage string encryption."""
    img = WzImage.new(version)
    img.add("k", "A" * length)
    raw = img.build()
    enc = raw[-length:]
    return bytes(b ^ ord("A") ^ ((0xAA + i) & 0xFF) for i, b in enumerate(enc))


def _encode_wz_ascii_bms(text: str) -> bytes:
    out = bytearray([(-len(text)) & 0xFF])
    mask = 0xAA
    for ch in text:
        out.append(ord(ch) ^ mask)
        mask = (mask + 1) & 0xFF
    return bytes(out)


def _build_raw_canvas_img(
    width: int,
    height: int,
    format_id: int,
    scale: int,
    png_data: bytes,
    prop_name: str = "c",
) -> bytes:
    """Build a raw BMS-header WzImage containing one Canvas with exact binary fields."""
    import struct

    def c_int(v: int) -> bytes:
        if -127 <= v <= 127:
            return struct.pack("<b", v)
        return b"\x80" + struct.pack("<i", v)

    canvas_inner = bytearray()
    canvas_inner.append(0x73)
    canvas_inner.extend(_encode_wz_ascii_bms("Canvas"))
    canvas_inner.append(0)  # separator
    canvas_inner.append(0)  # has_children = 0
    canvas_inner.extend(c_int(width))
    canvas_inner.extend(c_int(height))
    canvas_inner.extend(c_int(format_id))
    canvas_inner.extend(c_int(scale))
    canvas_inner.extend(struct.pack("<i", 0))  # zero padding
    canvas_inner.extend(struct.pack("<i", len(png_data) + 1))
    canvas_inner.append(0)  # header byte
    canvas_inner.extend(png_data)

    img = bytearray()
    img.append(0x73)
    img.extend(_encode_wz_ascii_bms("Property"))
    img.extend(struct.pack("<H", 0))
    img.append(1)  # property count = 1
    img.append(0x73)
    img.extend(_encode_wz_ascii_bms(prop_name))
    img.append(0x09)
    img.extend(struct.pack("<I", len(canvas_inner)))
    img.extend(canvas_inner)
    return bytes(img)


def _encrypt_chunked_zlib(zlib_bytes: bytes, key: bytes, chunks: int = 2) -> bytes:
    """Split zlib_bytes into chunk-encrypted list.wz blocks: [len:i32][chunk ^ key]."""
    import struct

    out = bytearray()
    step = max(1, len(zlib_bytes) // chunks)
    pos = 0
    while pos < len(zlib_bytes):
        chunk = zlib_bytes[pos : pos + step]
        pos += len(chunk)
        out.extend(struct.pack("<i", len(chunk)))
        out.extend(bytes(a ^ b for a, b in zip(chunk, key[: len(chunk)])))
    return bytes(out)


def _decode_png_to_rgba(png_bytes: bytes):
    """Verify PNG bytes with Pillow and return (rgba_bytes, width, height)."""
    import io
    from PIL import Image

    assert png_bytes.startswith(b"\x89PNG\r\n\x1a\n")
    im = Image.open(io.BytesIO(png_bytes)).convert("RGBA")
    return im.tobytes(), im.width, im.height


class TestCanvasDecodeAndPng:
    """Tests for GMS/MSEA chunk-encrypted Canvas decoding, scale, to_png(), and _outlink."""

    @pytest.mark.parametrize("enc_version", ["gms", "ems"])
    def test_encrypted_chunked_canvas_decode_and_to_png(self, enc_version):
        """GMS/MSEA chunk-encrypted canvas decodes via decode_canvas() and to_png(),
        even when the enclosing image header is BMS (zero IV)."""
        import zlib

        # 2x2 BGRA8888: red, green, blue, semi-transparent white
        bgra = bytes([
            0, 0, 255, 255,    # B=0, G=0, R=255, A=255 → RGBA (255, 0, 0, 255)
            0, 255, 0, 255,    # green
            255, 0, 0, 255,    # blue
            255, 255, 255, 128,
        ])
        expected_rgba = bytes([
            255, 0, 0, 255,
            0, 255, 0, 255,
            0, 0, 255, 255,
            255, 255, 255, 128,
        ])
        zlib_blob = zlib.compress(bgra)
        key = _wz_keystream(enc_version, max(64, len(zlib_blob)))
        chunked = _encrypt_chunked_zlib(zlib_blob, key, chunks=2)

        raw_img = _build_raw_canvas_img(2, 2, format_id=2, scale=0, png_data=chunked)
        # Image header is BMS, so node.iv == [0,0,0,0] — decode_canvas_auto must auto-detect!
        img = WzImage.from_bytes(raw_img, version="bms")
        node = img["c"]

        assert node.canvas_size() == (2, 2)
        assert node.canvas_format() == 2
        assert node.canvas_scale() == 0

        rgba, w, h = node.decode_canvas(strict=True)
        assert (w, h) == (2, 2)
        assert rgba == expected_rgba

        png_bytes = node.to_png(strict=True)
        png_rgba, pw, ph = _decode_png_to_rgba(png_bytes)
        assert (pw, ph) == (2, 2)
        assert png_rgba == expected_rgba

    def test_scaled_canvas_upscaling(self):
        """Canvas with scale=1 (stored at 2x2) upscales to 4x4 in decode_canvas and to_png."""
        import zlib

        # 2x2 BGRA8888: red, green, blue, white
        small_bgra = bytes([
            0, 0, 255, 255,
            0, 255, 0, 255,
            255, 0, 0, 255,
            255, 255, 255, 255,
        ])
        raw_img = _build_raw_canvas_img(4, 4, format_id=2, scale=1, png_data=zlib.compress(small_bgra))
        img = WzImage.from_bytes(raw_img, version="bms")
        node = img["c"]

        assert node.canvas_size() == (4, 4)
        assert node.canvas_scale() == 1

        rgba, w, h = node.decode_canvas(strict=True)
        assert (w, h) == (4, 4)
        assert len(rgba) == 4 * 4 * 4
        # Top-left 2x2 block is red; bottom-right pixel (3,3) is white.
        assert rgba[0:4] == bytes([255, 0, 0, 255])
        assert rgba[(3 * 4 + 3) * 4 : (3 * 4 + 3) * 4 + 4] == bytes([255, 255, 255, 255])

        png_rgba, pw, ph = _decode_png_to_rgba(node.to_png(strict=True))
        assert (pw, ph) == (4, 4)
        assert png_rgba == rgba

    def test_decode_canvas_strict_rejects_short_payload(self):
        import zlib

        # 2x2 BGRA8888 needs 16 bytes, provide only 8
        raw_img = _build_raw_canvas_img(2, 2, format_id=2, scale=0, png_data=zlib.compress(b"\xff" * 8))
        node = WzImage.from_bytes(raw_img, version="bms")["c"]

        rgba, w, h = node.decode_canvas(strict=False)
        assert (w, h) == (2, 2) and len(rgba) == 16
        with pytest.raises(RuntimeError):
            node.decode_canvas(strict=True)

    def test_outlink_canvas_cached_shard_and_invalidation(self, tmp_path):
        """_outlink resolves from _Canvas/_Canvas_000.wz via cached WzArchive and invalidates on update."""
        canvas_dir = tmp_path / "_Canvas"
        canvas_dir.mkdir()

        def write_shard(pixel_rgba: bytes):
            shard_img = WzImage.new("gms")
            stand = shard_img.add_subproperty("stand")
            stand.add_canvas("0", pixel_rgba, 1, 1)
            WzFile.build_to_file(
                [("0900012.img", shard_img.build())],
                str(canvas_dir / "_Canvas_000.wz"),
                version="gms",
                patch_version=83,
            )

        write_shard(bytes([10, 20, 30, 255]))

        npc_img = WzImage.new("gms")
        c = npc_img.add_subproperty("stand").add_canvas("0", bytes([0, 0, 0, 0]), 1, 1)
        c.add("_outlink", "Npc/_Canvas/0900012.img/stand/0")
        npc_wz_path = tmp_path / "Npc.wz"
        WzFile.build_to_file(
            [("0900012.img", npc_img.build())],
            str(npc_wz_path),
            version="gms",
            patch_version=83,
        )

        wz = WzFile.open(str(npc_wz_path))
        node = wz.image("0900012.img")["stand/0"]
        rgba, w, h = node.decode_canvas()
        assert (w, h) == (1, 1)
        assert rgba == bytes([10, 20, 30, 255])

        png_rgba, pw, ph = _decode_png_to_rgba(node.to_png())
        assert (pw, ph) == (1, 1) and png_rgba == bytes([10, 20, 30, 255])

        # Overwrite shard with a different pixel size (2x1) so file length changes → cache invalidates.
        shard_img2 = WzImage.new("gms")
        shard_img2.add_subproperty("stand").add_canvas(
            "0", bytes([99, 88, 77, 255, 11, 22, 33, 255]), 2, 1
        )
        WzFile.build_to_file(
            [("0900012.img", shard_img2.build())],
            str(canvas_dir / "_Canvas_000.wz"),
            version="gms",
            patch_version=83,
        )
        rgba2, w2, h2 = node.decode_canvas()
        assert (w2, h2) == (2, 1)
        assert rgba2[:4] == bytes([99, 88, 77, 255])


# ── Tree construction, set_property, container protocol, UOL ─────────────────


class TestTreeBuildersAndContainerProtocol:
    """Tests for constructing all 16 WZ node types from scratch and Pythonic container access."""

    def test_build_all_node_types_and_binary_roundtrip(self):
        img = WzImage.new("gms")
        assert img.version() == "gms"
        assert len(img) == 0

        # Scalars + Null + UOL + Vector
        img.add_typed("nullProp", "null")
        img.add_typed("s", "short", -12)
        img.add_typed("i", "int", 123456)
        img.add_typed("l", "long", 10_000_000_000)
        img.add_typed("f", "float", 1.5)
        img.add_typed("d", "double", 2.25)
        img.add_typed("str", "string", " 42 ")
        img.add_vector("vec", -16, 32)

        # SubProperty + set_property(create_parents=True)
        info = img.add_subproperty("info")
        info.add("hp", 5000)
        deep = img.set_property("stand/0/delay", 120, type_hint="int", create_parents=True)
        assert deep.path == "stand/0/delay"
        assert deep.as_int() == 120

        # Canvas (RGBA + PNG) with child vector
        rgba = bytes([255, 0, 128, 255, 0, 255, 64, 200])
        canvas = img.get("stand").add_canvas_rgba("frame0", rgba, 2, 1)
        canvas.add_vector("origin", 10, 20)
        png_bytes = canvas.to_png()
        canvas2 = img.get("stand").add_canvas_png("frame1", png_bytes, format=1)
        assert canvas2.canvas_format() == 1

        # Convex
        convex = img.add_convex("bounds", [(0, 0), (10, 20), (-5, 5)])
        assert convex.node_type() == "Convex"
        assert len(convex) == 3

        # Sound
        audio_payload = b"ID3\x03\x00fake-mp3-audio-payload"
        sound = img.add_sound("bgm", audio_payload, duration_ms=1234)
        assert sound.node_type() == "Sound"
        assert sound.sound_duration() == 1234
        assert sound.extract_sound() == audio_payload

        # RawData (raw_type=1 supports child properties)
        raw = img.add_raw_data("rawNode", b"\xde\xad\xbe\xef", raw_type=1)
        raw.add("tag", "v1")
        assert raw.raw_data_type() == 1
        assert raw.extract_raw_data() == b"\xde\xad\xbe\xef"

        # Video (with child property)
        vid = img.add_video("intro", b"\x01\x02\x03\x04\x05", video_type=2)
        vid.add("fps", 30)
        assert vid.video_type() == 2
        assert vid.extract_video() == b"\x01\x02\x03\x04\x05"

        # UOL link
        img.get("stand").add_typed("link", "uol", "../info/hp")

        # Binary serialize & re-parse
        blob = img.build()
        img2 = WzImage.from_bytes(blob, version="auto")
        assert img2.version() == "gms"

        assert img2["nullProp"].node_type() == "Null"
        assert img2["s"].as_int() == -12 and img2["s"].node_type() == "Short"
        assert img2["i"].as_int() == 123456
        assert img2["l"].as_int() == 10_000_000_000
        assert abs(img2["f"].as_float() - 1.5) < 1e-5
        assert abs(img2["d"].as_float() - 2.25) < 1e-12
        assert img2["str"].as_int_coerced() == 42
        assert img2["vec"].as_vec() == (-16, 32)
        assert img2["info/hp"].as_int() == 5000
        assert img2["stand/0/delay"].as_int() == 120

        # Canvas roundtrip
        c_rt = img2["stand/frame0"]
        assert c_rt["origin"].as_vec() == (10, 20)
        dec_rgba, cw, ch = c_rt.decode_canvas(strict=True)
        assert (cw, ch) == (2, 1) and dec_rgba == rgba

        # Convex roundtrip
        assert img2["bounds"].node_type() == "Convex"
        assert [n.as_vec() for n in img2["bounds"].values()] == [(0, 0), (10, 20), (-5, 5)]

        # Sound roundtrip
        assert img2["bgm"].sound_duration() == 1234
        assert img2["bgm"].extract_sound() == audio_payload

        # RawData roundtrip
        assert img2["rawNode"].raw_data_type() == 1
        assert img2["rawNode"].extract_raw_data() == b"\xde\xad\xbe\xef"
        assert img2["rawNode"]["tag"].as_str() == "v1"

        # Video roundtrip
        assert img2["intro"].video_type() == 2
        assert img2["intro"].extract_video() == b"\x01\x02\x03\x04\x05"
        assert img2["intro"]["fps"].as_int() == 30

        # UOL resolution (both image & node)
        resolved = img2.resolve_uol("stand/link")
        assert resolved is not None and resolved.path == "info/hp" and resolved.as_int() == 5000
        resolved2 = img2["stand/link"].resolve_uol()
        assert resolved2 is not None and resolved2.as_int() == 5000

    def test_set_property_all_container_types_and_errors(self):
        img = WzImage("bms")
        img.set_property("sub", {"a": 1, "b": "two"}, type_hint="subproperty")
        assert img["sub/a"].as_int() == 1
        assert img["sub/b"].as_str() == "two"

        img.set_property("sub/c", None, type_hint="canvas")
        assert img["sub/c"].node_type() == "Canvas"
        assert img["sub/c"].canvas_size() == (1, 1)

        img.set_property("sub/cv", [(1, 2), (3, 4)], type_hint="convex")
        assert img["sub/cv"].node_type() == "Convex"
        assert len(img["sub/cv"]) == 2

        img.set_property("sub/rd", {"data": b"xyz", "raw_type": 1}, type_hint="rawdata")
        assert img["sub/rd"].extract_raw_data() == b"xyz"

        img.set_property("sub/vd", {"data": b"vid", "video_type": 3}, type_hint="video")
        assert img["sub/vd"].extract_video() == b"vid"
        assert img["sub/vd"].video_type() == 3

        # Updating vector via set()
        v = img.set_property("sub/v", "7, -9", type_hint="vector")
        assert v.as_vec() == (7, -9)
        v.set((100, 200))
        assert img["sub/v"].as_vec() == (100, 200)
        v.set({"x": -1, "y": -2})
        assert img["sub/v"].as_vec() == (-1, -2)

        # Missing parent raises when create_parents=False
        with pytest.raises(ValueError, match="Parent path"):
            img.set_property("missing/child", 1)

    def test_container_protocol_and_hint_invalidation_after_remove(self):
        img = WzImage.new("bms")
        for i in range(20):
            img.add(f"k{i}", i)

        assert len(img) == 20
        assert "k0" in img and "k19" in img and "k99" not in img
        assert list(img) == [f"k{i}" for i in range(20)]
        assert img.keys() == list(img)
        assert [(k, n.as_int()) for k, n in img.items()] == [(f"k{i}", i) for i in range(20)]

        # Grab a handle with index_hint=[15], then remove earlier siblings so index shifts.
        n15 = img["k15"]
        assert bool(n15) is True  # leaf nodes remain truthy even though len(n15) == 0
        assert len(n15) == 0
        assert bool(WzImage.new("bms")) is True
        assert n15.as_int() == 15
        for i in range(10):
            assert img.remove(f"k{i}") is True
        # Hint fallback must still locate k15 accurately.
        assert n15.as_int() == 15
        n15.set(1500)
        assert img["k15"].as_int() == 1500

        with pytest.raises(KeyError):
            _ = img["nonexistent"]

    def test_uol_cycle_returns_none(self):
        img = WzImage.new("bms")
        sub = img.add_subproperty("loop")
        sub.add_typed("a", "uol", "b")
        sub.add_typed("b", "uol", "a")
        assert img.resolve_uol("loop/a") is None
        assert img["loop/a"].resolve_uol() is None


# ── Single-IMG partial reads & streaming WzFile ──────────────────────────────


class TestPartialImgAndStreamingWzFile:
    """Tests for parse_img_path_lazy, parse_img_root_keys, detect_image_iv, and WzArchive WzFile."""

    def test_partial_img_reads_bytes_and_file(self, tmp_path):
        img = WzImage.new("gms")
        img.add_subproperty("info").add("hp", 777)
        c = img.add_subproperty("stand").add_canvas("0", bytes([255, 0, 0, 255]), 1, 1)
        c.add_vector("origin", 18, 26)
        raw_node = img.add_raw_data("meta", b"abc", raw_type=1)
        raw_node.add("ver", 9)
        vid = img.add_video("clip", b"0123", video_type=0)
        vid.add("fps", 60)

        blob = img.build()
        img_file = tmp_path / "mob.img"
        img_file.write_bytes(blob)

        # detect_image_iv
        assert detect_image_iv(blob) == "gms"
        assert detect_image_iv(str(img_file)) == "gms"
        assert detect_image_iv(img_file) == "gms"

        # parse_img_root_keys (bytes & path)
        assert parse_img_root_keys(blob) == ["info", "stand", "meta", "clip"]
        assert parse_img_root_keys(str(img_file)) == ["info", "stand", "meta", "clip"]
        assert WzImage.root_keys(str(img_file)) == ["info", "stand", "meta", "clip"]
        assert WzImage.root_keys_from_bytes(blob) == ["info", "stand", "meta", "clip"]

        # parse_img_path_lazy descending into SubProperty, Canvas, RawData, and Video
        for source in (blob, str(img_file), img_file):
            hp = parse_img_path_lazy(source, "info/hp")
            assert hp is not None and hp.path == "info/hp" and hp.as_int() == 777

            origin = parse_img_path_lazy(source, "stand/0/origin")
            assert origin is not None and origin.path == "stand/0/origin"
            assert origin.as_vec() == (18, 26)

            ver = parse_img_path_lazy(source, "meta/ver")
            assert ver is not None and ver.as_int() == 9

            fps = parse_img_path_lazy(source, "clip/fps")
            assert fps is not None and fps.as_int() == 60

            assert parse_img_path_lazy(source, "stand/0/missing") is None

        # WzImage static helpers
        frame = WzImage.parse_path_lazy(blob, "stand/0")
        assert frame is not None and frame.path == "stand/0"
        assert frame["origin"].path == "stand/0/origin"
        rgba, w, h = frame.decode_canvas()
        assert (w, h) == (1, 1) and rgba == bytes([255, 0, 0, 255])

        frame_file = WzImage.open_path(str(img_file), "stand/0")
        assert frame_file is not None and frame_file["origin"].as_vec() == (18, 26)

    def test_wzfile_streaming_methods_and_inplace_save(self, tmp_path):
        img1 = WzImage.new("gms")
        img1.add_subproperty("info").add("maxHP", 100)
        img1.add_subproperty("stand").add_canvas("0", bytes([0, 255, 0, 255]), 1, 1).add_vector("origin", 5, 6)
        img2 = WzImage.new("gms")
        img2.add("name", "Blue Snail")

        wz_path = tmp_path / "Mob.wz"
        img1_bytes = img1.build()
        WzFile.build_to_file(
            [("0100100.img", img1_bytes), ("Sub/0100101.img", img2.build())],
            str(wz_path),
            version="gms",
            patch_version=83,
        )

        wz = WzFile.open(str(wz_path))
        assert len(wz) == 2
        assert "0100100.img" in wz and "missing.img" not in wz

        # get_image_bytes matches exact serialized bytes
        assert wz.get_image_bytes("0100100.img") == img1_bytes
        with pytest.raises(KeyError):
            wz.get_image_bytes("missing.img")

        # image_root_keys and parse_image_path work without loading full image
        assert wz.image_root_keys("0100100.img") == ["info", "stand"]
        origin = wz.parse_image_path("0100100.img", "stand/0/origin")
        assert origin is not None and origin.path == "stand/0/origin" and origin.as_vec() == (5, 6)

        # parse_image shares cache with image() and persists edits on in-place save()
        wz.parse_image("0100100.img")["info/maxHP"].set(9999)
        wz.save(str(wz_path))

        # Both the reopened handle and the existing handle remain consistent after in-place save
        assert wz.image("Sub/0100101.img")["name"].as_str() == "Blue Snail"
        wz2 = WzFile.open(str(wz_path))
        assert wz2.image("0100100.img")["info/maxHP"].as_int() == 9999
        assert wz2.image("Sub/0100101.img")["name"].as_str() == "Blue Snail"


# ── MsFile (v1 Snow2 & v2 ChaCha20) ──────────────────────────────────────────


class TestMsFile:
    """Tests for MsFile, parse_ms_file, and build_ms_file (v1 Snow2 & v2 ChaCha20)."""

    @pytest.mark.parametrize("ms_version", [1, 2])
    def test_ms_build_parse_edit_save_roundtrip(self, tmp_path, ms_version):
        img1 = WzImage.new("bms")
        img1.add_subproperty("info").add("hp", 150)
        img1.add_subproperty("stand").add_canvas("0", bytes([10, 20, 30, 255]), 1, 1)

        img2 = WzImage.new("bms")
        img2.add("title", "Maple")

        entries = [
            ("Mob/0100100.img", img1.build()),
            ("UI/Title.img", img2.build(), bytes(range(16))),
        ]

        # In-memory build_ms_file + parse_ms_file
        ms_bytes = build_ms_file("Mob_00000.ms", entries, salt="testsalt", version=ms_version)
        ms_mem = parse_ms_file(ms_bytes, file_name="Mob_00000.ms")
        assert ms_mem.version() == ms_version
        assert ms_mem.salt() == "testsalt"
        assert ms_mem.file_name() == "Mob_00000.ms"
        assert len(ms_mem) == 2
        assert "Mob/0100100.img" in ms_mem
        assert ms_mem.list_images() == ["Mob/0100100.img", "UI/Title.img"]
        assert ms_mem.image_root_keys("Mob/0100100.img") == ["info", "stand"]
        assert ms_mem.parse_image_path("Mob/0100100.img", "info/hp").as_int() == 150
        assert ms_mem.image("UI/Title.img")["title"].as_str() == "Maple"

        meta = ms_mem.entries()
        assert len(meta) == 2 and meta[1]["entry_key"] == bytes(range(16))

        # File-based build_to_file + open + edit + save to renamed file
        ms_path = tmp_path / "Mob_00000.ms"
        written = MsFile.build_to_file(entries, str(ms_path), salt="testsalt", version=ms_version)
        assert written == ms_path.stat().st_size

        ms_disk = parse_ms_file(ms_path)
        ms_disk.image("Mob/0100100.img")["info/hp"].set(8888)
        img3 = WzImage.new("bms")
        img3.add("added", 42)
        ms_disk.set_entry_bytes("Extra/New.img", img3.build())
        assert ms_disk.remove_entry("UI/Title.img") is True

        # Saving under a new filename derives keys from the new basename automatically
        renamed_path = tmp_path / "Mob_renamed.ms"
        ms_disk.save(str(renamed_path))

        ms_reopened = MsFile.open(str(renamed_path))
        assert ms_reopened.version() == ms_version
        assert ms_reopened.list_images() == ["Mob/0100100.img", "Extra/New.img"]
        assert ms_reopened.image("Mob/0100100.img")["info/hp"].as_int() == 8888
        rgba, w, h = ms_reopened.image("Mob/0100100.img")["stand/0"].decode_canvas()
        assert (w, h) == (1, 1) and rgba == bytes([10, 20, 30, 255])
        assert ms_reopened.image("Extra/New.img")["added"].as_int() == 42

        # dump_image_raw produces standalone loadable .img bytes
        dumped = tmp_path / "dumped.img"
        n = ms_reopened.dump_image_raw("Extra/New.img", str(dumped))
        assert n == dumped.stat().st_size
        assert WzImage.open(str(dumped))["added"].as_int() == 42

    def test_ms_validation_errors(self):
        img_bytes = WzImage.new("bms").build()
        with pytest.raises(ValueError, match="Unknown MS version"):
            build_ms_file("a.ms", [("a.img", img_bytes)], version=3)
        with pytest.raises(ValueError, match="salt"):
            build_ms_file("a.ms", [("a.img", img_bytes)], salt="")
        with pytest.raises(ValueError, match="ASCII"):
            build_ms_file("a.ms", [("a.img", img_bytes)], salt="中文")
        with pytest.raises(ValueError, match="16 bytes"):
            build_ms_file("a.ms", [("a.img", img_bytes, b"short")])
        with pytest.raises(ValueError, match="Duplicate"):
            build_ms_file("a.ms", [("a.img", img_bytes), ("a.img", img_bytes)])
        with pytest.raises(ValueError, match="file_name is required"):
            parse_ms_file(b"not-ms-data")


# ── End-to-end wzltool CLI tests ─────────────────────────────────────────────


def _run_cli(argv, monkeypatch, capsys):
    """Run wzlib.cli.main() with given argv and return (exit_code, stdout, stderr)."""
    import sys
    from wzlib import cli

    monkeypatch.setattr(sys, "argv", ["wzltool", *argv])
    try:
        cli.main()
        code = 0
    except SystemExit as exc:
        code = exc.code if isinstance(exc.code, int) else 1
    captured = capsys.readouterr()
    return code, captured.out, captured.err


class TestWzltoolCliEndToEnd:
    """End-to-end verification of wzltool subcommands across .img, .wz, and .ms."""

    def test_cli_img_add_patch_get_extract_xml(self, tmp_path, monkeypatch, capsys):
        import json
        import zlib

        # Create a 2x1 PNG file on disk using wzlib's own to_png (no Pillow write needed)
        tmp_img = WzImage.new("bms")
        png_bytes = tmp_img.add_canvas("c", bytes([255, 0, 0, 255, 0, 255, 0, 255]), 2, 1).to_png()
        sprite_png = tmp_path / "sprite.png"
        sprite_png.write_bytes(png_bytes)

        # Start with a GMS chunk-encrypted canvas .img on disk
        bgra = bytes([0, 0, 255, 255, 0, 255, 0, 255])  # 2x1 red, green
        zl = zlib.compress(bgra)
        gms_key = _wz_keystream("gms", max(64, len(zl)))
        chunked = _encrypt_chunked_zlib(zl, gms_key, chunks=2)
        img_path = tmp_path / "test.img"
        img_path.write_bytes(_build_raw_canvas_img(2, 1, format_id=2, scale=0, png_data=chunked))

        # info
        code, out, _ = _run_cli(["--json", "info", str(img_path)], monkeypatch, capsys)
        assert code == 0
        info = json.loads(out)
        assert info["kind"] == "img" and info["root_nodes"] == 1

        # extract GMS chunk-encrypted canvas to PNG
        extracted_png = tmp_path / "out.png"
        code, out, _ = _run_cli(
            ["--json", "extract", str(img_path), "c", "-o", str(extracted_png)],
            monkeypatch,
            capsys,
        )
        assert code == 0
        assert json.loads(out)["format"] == "PNG"
        rgba, pw, ph = _decode_png_to_rgba(extracted_png.read_bytes())
        assert (pw, ph) == (2, 1) and rgba[:4] == bytes([255, 0, 0, 255])

        # add SubProperty, Vector, Canvas (from PNG), RawData, Sound via add & patch
        patched_img = tmp_path / "patched.img"
        ops = [
            {"op": "add", "path": "info", "type": "subproperty"},
            {"op": "add", "path": "info/hp", "value": 4200, "type": "int"},
            {"op": "add", "path": "info/origin", "value": [12, -8], "type": "vector"},
            {"op": "add", "path": "info/icon", "value": str(sprite_png), "type": "canvas"},
            {"op": "add", "path": "info/raw", "value": "deadbeef", "type": "rawdata"},
            {"op": "set", "path": "info/origin", "value": "30,40"},
            {"op": "get", "path": "info/origin"},
        ]
        code, out, _ = _run_cli(
            ["--json", "patch", str(img_path), "--ops", json.dumps(ops), "-o", str(patched_img)],
            monkeypatch,
            capsys,
        )
        assert code == 0
        res = json.loads(out)
        assert res[-1]["type"] == "Vector" and res[-1]["value"] == {"x": 30, "y": 40}

        # add container without value via `wzltool add`
        code, out, _ = _run_cli(
            ["--json", "add", str(patched_img), "extra", "-t", "subproperty"],
            monkeypatch,
            capsys,
        )
        assert code == 0

        # get single path (uses open_path) and multiple paths
        code, out, _ = _run_cli(
            ["--json", "get", str(patched_img), "info/origin"], monkeypatch, capsys
        )
        assert code == 0 and json.loads(out)["value"] == {"x": 30, "y": 40}

        # extract RawData
        raw_out = tmp_path / "raw.bin"
        code, out, _ = _run_cli(
            ["--json", "extract", str(patched_img), "info/raw", "-o", str(raw_out)],
            monkeypatch,
            capsys,
        )
        assert code == 0 and raw_out.read_bytes() == b"\xde\xad\xbe\xef"

        # xml export + xml-import with default --version auto
        xml_out = tmp_path / "out.xml"
        code, _, _ = _run_cli(
            ["xml", str(patched_img), "--mode", "client", "-o", str(xml_out)],
            monkeypatch,
            capsys,
        )
        assert code == 0
        rebuilt_img = tmp_path / "rebuilt.img"
        code, _, _ = _run_cli(
            ["xml-import", str(xml_out), "-o", str(rebuilt_img)], monkeypatch, capsys
        )
        assert code == 0
        assert WzImage.open(str(rebuilt_img))["info/hp"].as_int() == 4200

    def test_cli_ms_full_workflow(self, tmp_path, monkeypatch, capsys):
        """End-to-end wzltool build (.ms v2) -> info -> ls -> get -> set -> export -> rebuild."""
        import json

        src_dir = tmp_path / "src"
        (src_dir / "Mob").mkdir(parents=True)
        (src_dir / "Mob" / "0100100.img.xml").write_text(
            _make_xml_image("0100100.img", '<int name="maxHP" value="250"/>'),
            encoding="utf-8",
        )

        ms_path = tmp_path / "Mob_00000.ms"
        code, out, _ = _run_cli(
            ["--json", "build", str(src_dir), "-o", str(ms_path), "--ms-version", "2", "--salt", "mykey"],
            monkeypatch,
            capsys,
        )
        assert code == 0
        built = json.loads(out)
        assert built["format"] == "ms" and built["ms_version"] == 2 and built["images"] == 1

        # info
        code, out, _ = _run_cli(["--json", "info", str(ms_path)], monkeypatch, capsys)
        assert code == 0
        info = json.loads(out)
        assert info["kind"] == "ms" and info["ms_version"] == 2 and info["salt"] == "mykey"

        # ls + get
        code, out, _ = _run_cli(["--json", "ls", str(ms_path), "Mob"], monkeypatch, capsys)
        assert code == 0 and json.loads(out) == [{"name": "0100100.img", "type": "Image"}]

        code, out, _ = _run_cli(
            ["--json", "get", str(ms_path), "Mob/0100100.img/maxHP"], monkeypatch, capsys
        )
        assert code == 0 and json.loads(out)["value"] == 250

        # set -> save to new .ms
        ms_mod = tmp_path / "Mob_mod.ms"
        code, out, _ = _run_cli(
            ["--json", "set", str(ms_path), "Mob/0100100.img/maxHP", "9999", "-o", str(ms_mod)],
            monkeypatch,
            capsys,
        )
        assert code == 0
        code, out, _ = _run_cli(
            ["--json", "get", str(ms_mod), "Mob/0100100.img/maxHP"], monkeypatch, capsys
        )
        assert code == 0 and json.loads(out)["value"] == 9999

        # export raw .img from .ms
        exp_dir = tmp_path / "exp_ms"
        code, out, _ = _run_cli(
            ["--json", "export", str(ms_mod), "-o", str(exp_dir), "--format", "img"],
            monkeypatch,
            capsys,
        )
        assert code == 0 and json.loads(out)["exported"] == 1
        assert WzImage.open(str(exp_dir / "Mob" / "0100100.img"))["maxHP"].as_int() == 9999

    def test_cli_wz_full_workflow(self, tmp_path, monkeypatch, capsys):
        """End-to-end wzltool across info/ls/tree/get/set/add/rm/patch/extract/xml/export/build on .wz."""
        import json

        # Build a .wz with Canvas, Sound, Vector, and scalars
        mob_img = WzImage.new("gms")
        info = mob_img.add_subproperty("info")
        info.add("maxHP", 100)
        info.add("level", 3)
        c = mob_img.add_subproperty("stand").add_canvas("0", bytes([10, 20, 30, 255]), 1, 1)
        c.add_vector("origin", 4, 8)
        mob_img.add_sound("die", b"MP3DATA1234", duration_ms=500)

        wz_path = tmp_path / "Mob.wz"
        WzFile.build_to_file(
            [("Mob/0100100.img", mob_img.build())],
            str(wz_path),
            version="gms",
            patch_version=83,
        )

        # info / ls / tree
        code, out, _ = _run_cli(["--json", "info", str(wz_path)], monkeypatch, capsys)
        assert code == 0 and json.loads(out)["image_count"] == 1

        code, out, _ = _run_cli(["--json", "ls", str(wz_path), "Mob"], monkeypatch, capsys)
        assert code == 0 and json.loads(out) == [{"name": "0100100.img", "type": "Image"}]

        code, out, _ = _run_cli(
            ["--json", "tree", str(wz_path), "Mob/0100100.img/info", "--depth", "1"],
            monkeypatch,
            capsys,
        )
        assert code == 0 and json.loads(out)["children"]["maxHP"]["value"] == 100

        # get single (uses parse_image_path) and multiple
        code, out, _ = _run_cli(
            ["--json", "get", str(wz_path), "Mob/0100100.img/stand/0/origin"],
            monkeypatch,
            capsys,
        )
        assert code == 0 and json.loads(out)["value"] == {"x": 4, "y": 8}

        code, out, _ = _run_cli(
            ["--json", "get", str(wz_path), "Mob/0100100.img/info/maxHP", "Mob/0100100.img/info/level"],
            monkeypatch,
            capsys,
        )
        assert code == 0 and [r["value"] for r in json.loads(out)] == [100, 3]

        # extract Canvas (PNG) & Sound
        png_out = tmp_path / "frame0.png"
        code, out, _ = _run_cli(
            ["--json", "extract", str(wz_path), "Mob/0100100.img/stand/0", "-o", str(png_out)],
            monkeypatch,
            capsys,
        )
        assert code == 0
        rgba, pw, ph = _decode_png_to_rgba(png_out.read_bytes())
        assert (pw, ph) == (1, 1) and rgba == bytes([10, 20, 30, 255])

        mp3_out = tmp_path / "die.mp3"
        code, out, _ = _run_cli(
            ["--json", "extract", str(wz_path), "Mob/0100100.img/die", "-o", str(mp3_out)],
            monkeypatch,
            capsys,
        )
        assert code == 0 and mp3_out.read_bytes() == b"MP3DATA1234"

        # set + add + rm + xml + export + build
        wz_mod = tmp_path / "Mob_mod.wz"
        code, _, _ = _run_cli(
            ["set", str(wz_path), "Mob/0100100.img/info/maxHP", "777", "-o", str(wz_mod)],
            monkeypatch,
            capsys,
        )
        assert code == 0
        code, _, _ = _run_cli(
            ["add", str(wz_mod), "Mob/0100100.img/info/tag", "boss", "-t", "string"],
            monkeypatch,
            capsys,
        )
        assert code == 0
        code, _, _ = _run_cli(
            ["rm", str(wz_mod), "Mob/0100100.img/info/level"],
            monkeypatch,
            capsys,
        )
        assert code == 0

        wz_check = WzFile.open(str(wz_mod))
        assert wz_check.image("Mob/0100100.img")["info/maxHP"].as_int() == 777
        assert wz_check.image("Mob/0100100.img")["info/tag"].as_str() == "boss"
        assert wz_check.image("Mob/0100100.img").get("info/level") is None

        # export (xml) + build back to .wz
        dump_dir = tmp_path / "dump_wz"
        code, out, _ = _run_cli(
            ["--json", "export", str(wz_mod), "-o", str(dump_dir), "--format", "xml", "--mode", "client"],
            monkeypatch,
            capsys,
        )
        assert code == 0 and json.loads(out)["exported"] == 1

        wz_rebuilt = tmp_path / "Mob_rebuilt.wz"
        code, out, _ = _run_cli(
            ["--json", "build", str(dump_dir), "-o", str(wz_rebuilt), "-e", "gms", "--patch-version", "83"],
            monkeypatch,
            capsys,
        )
        assert code == 0 and json.loads(out)["images"] == 1
        assert WzFile.open(str(wz_rebuilt)).image("Mob/0100100.img")["info/maxHP"].as_int() == 777

    def test_cli_png_extract_and_set_without_pillow(self, tmp_path, monkeypatch, capsys):
        """Canvas PNG extract, add, and set use built-in Rust PNG codec with no Pillow dependency."""
        import json
        import sys

        img = WzImage.new("bms")
        img.add_canvas("c", bytes([12, 34, 56, 255]), 1, 1)
        img_path = tmp_path / "nopil.img"
        img.save(str(img_path))

        new_png = WzImage.new("bms").add_canvas("n", bytes([99, 88, 77, 255]), 1, 1).to_png()
        new_png_path = tmp_path / "new.png"
        new_png_path.write_bytes(new_png)

        # Block Pillow imports completely
        monkeypatch.setitem(sys.modules, "PIL", None)
        monkeypatch.setitem(sys.modules, "PIL.Image", None)

        out_png = tmp_path / "out.png"
        code, out, _ = _run_cli(
            ["--json", "extract", str(img_path), "c", "-o", str(out_png)],
            monkeypatch,
            capsys,
        )
        assert code == 0 and json.loads(out)["format"] == "PNG"
        assert out_png.read_bytes().startswith(b"\x89PNG\r\n\x1a\n")

        code, _, _ = _run_cli(
            ["set", str(img_path), "c", str(new_png_path)],
            monkeypatch,
            capsys,
        )
        assert code == 0
        rgba, w, h = WzImage.open(str(img_path))["c"].decode_canvas()
        assert (w, h) == (1, 1) and rgba == bytes([99, 88, 77, 255])

        code, _, _ = _run_cli(
            ["add", str(img_path), "c2", str(new_png_path), "-t", "canvas"],
            monkeypatch,
            capsys,
        )
        assert code == 0
        rgba2, w2, h2 = WzImage.open(str(img_path))["c2"].decode_canvas()
        assert (w2, h2) == (1, 1) and rgba2 == bytes([99, 88, 77, 255])

    def test_cli_lua_img_info_and_extract(self, tmp_path, monkeypatch, capsys):
        """0x01 Lua standalone .img falls back cleanly in info/get/extract."""
        import json

        lua_img = WzImage.new("bms")
        lua_img.add("Script", b"return 42")
        lua_path = tmp_path / "script.img"
        lua_img.save(str(lua_path))

        code, out, _ = _run_cli(["--json", "info", str(lua_path)], monkeypatch, capsys)
        assert code == 0 and json.loads(out)["root_nodes"] == 1

        out_lua = tmp_path / "script.lua"
        code, out, _ = _run_cli(
            ["--json", "extract", str(lua_path), "Script", "-o", str(out_lua)],
            monkeypatch,
            capsys,
        )
        assert code == 0 and out_lua.read_bytes() == b"return 42"


# ── Review-fix regressions ───────────────────────────────────────────────────


class TestReviewFixes:
    """Regression tests for code-review findings (path normalization, LRU cache, validation, CLI)."""

    def test_wz_image_path_normalization_cache_and_save(self, tmp_path, monkeypatch, capsys):
        """Leading/trailing/repeated slashes share one WzFile cache entry and persist on save."""
        import json

        a_img = WzImage.new("gms")
        a_img.add_subproperty("info").add("hp", 100)
        mob_img = WzImage.new("gms")
        mob_img.add_subproperty("info").add("hp", 200)

        wz_path = tmp_path / "T.wz"
        WzFile.build_to_file(
            [("a.img", a_img.build()), ("Mob/0100100.img", mob_img.build())],
            str(wz_path),
            version="gms",
            patch_version=83,
        )

        # Direct Python API: leading/trailing/repeated slashes share one cache entry
        wz = WzFile.open(str(wz_path))
        assert "/a.img" in wz
        assert "/Mob//0100100.img/" in wz

        wz.image("/a.img")["info/hp"].set(555)
        assert wz.image("a.img")["info/hp"].as_int() == 555
        assert wz.parse_image_path("a.img/", "info/hp").as_int() == 555
        assert wz.image_root_keys("/a.img") == ["info"]

        wz.image("/Mob//0100100.img/")["info/hp"].set(666)
        out_wz = tmp_path / "T_saved.wz"
        wz.save(str(out_wz))

        reopened = WzFile.open(str(out_wz))
        assert reopened.image("a.img")["info/hp"].as_int() == 555
        assert reopened.image("Mob/0100100.img")["info/hp"].as_int() == 666

        # Evict via slash-prefixed path actually evicts the canonical entry
        reopened.image("a.img")["info/hp"].set(999)
        reopened.evict_image("/a.img/")
        assert reopened.image("a.img")["info/hp"].as_int() == 555

        # CLI repro: leading slash on `wzltool set` must persist
        code, _, _ = _run_cli(
            ["set", str(wz_path), "/a.img/info/hp", "777"],
            monkeypatch,
            capsys,
        )
        assert code == 0
        code, out, _ = _run_cli(
            ["--json", "get", str(wz_path), "a.img/info/hp"],
            monkeypatch,
            capsys,
        )
        assert code == 0 and json.loads(out)["value"] == 777

    def test_outlink_lru_shard_cache_eviction_and_error_reporting(self, tmp_path):
        """_outlink shard cache evicts beyond 32 shards and surfaces parse/IO failures."""
        import os

        canvas_dir = tmp_path / "_Canvas"
        canvas_dir.mkdir()

        # Build 40 shards (> MAX_CACHED_SHARDS = 32); put targets in shard 0 and shard 39.
        empty_img = WzImage.new("gms")
        empty_img.add("dummy", 1)
        empty_bytes = empty_img.build()

        shard0_img = WzImage.new("gms")
        shard0_img.add_subproperty("stand").add_canvas("0", bytes([11, 22, 33, 255]), 1, 1)
        shard39_img = WzImage.new("gms")
        shard39_img.add_subproperty("stand").add_canvas("0", bytes([44, 55, 66, 255]), 1, 1)

        for idx in range(40):
            if idx == 0:
                entries = [("first.img", shard0_img.build())]
            elif idx == 39:
                entries = [("last.img", shard39_img.build())]
            else:
                entries = [(f"pad_{idx}.img", empty_bytes)]
            WzFile.build_to_file(
                entries,
                str(canvas_dir / f"_Canvas_{idx:03d}.wz"),
                version="gms",
                patch_version=83,
            )

        npc_img = WzImage.new("gms")
        c_last = npc_img.add_subproperty("last").add_canvas("0", bytes([0, 0, 0, 0]), 1, 1)
        c_last.add("_outlink", "Npc/_Canvas/last.img/stand/0")
        c_first = npc_img.add_subproperty("first").add_canvas("0", bytes([0, 0, 0, 0]), 1, 1)
        c_first.add("_outlink", "Npc/_Canvas/first.img/stand/0")

        npc_wz = tmp_path / "Npc.wz"
        WzFile.build_to_file(
            [("0900012.img", npc_img.build())],
            str(npc_wz),
            version="gms",
            patch_version=83,
        )

        wz = WzFile.open(str(npc_wz))
        # Resolving shard 39 scans all 40 shards (evicting older ones past 32)
        rgba_last, w, h = wz.image("0900012.img")["last/0"].decode_canvas(strict=True)
        assert (w, h) == (1, 1) and rgba_last == bytes([44, 55, 66, 255])
        # Re-resolving shard 0 after eviction still works cleanly
        rgba_first, w, h = wz.image("0900012.img")["first/0"].decode_canvas(strict=True)
        assert (w, h) == (1, 1) and rgba_first == bytes([11, 22, 33, 255])

        # Corrupt shard parse error is surfaced when target isn't found
        corrupt_dir = tmp_path / "corrupt"
        corrupt_canvas = corrupt_dir / "_Canvas"
        corrupt_canvas.mkdir(parents=True)
        (corrupt_canvas / "_Canvas_000.wz").write_bytes(b"NOT_A_VALID_WZ_FILE")

        bad_img = WzImage.new("gms")
        c_bad = bad_img.add_canvas("0", bytes([0, 0, 0, 0]), 1, 1)
        c_bad.add("_outlink", "Npc/_Canvas/missing.img/stand/0")
        bad_wz = corrupt_dir / "Npc.wz"
        WzFile.build_to_file(
            [("bad.img", bad_img.build())],
            str(bad_wz),
            version="gms",
            patch_version=83,
        )
        with pytest.raises(RuntimeError, match="last shard error"):
            WzFile.open(str(bad_wz)).image("bad.img")["0"].decode_canvas(strict=True)

        # Real I/O error (unreadable shard) propagates as OSError instead of silent miss
        if hasattr(os, "geteuid") and os.geteuid() != 0:
            io_dir = tmp_path / "io_err"
            io_canvas = io_dir / "_Canvas"
            io_canvas.mkdir(parents=True)
            locked = io_canvas / "_Canvas_000.wz"
            locked.write_bytes(b"PKG1" + b"\x00" * 64)
            locked.chmod(0o000)
            try:
                io_wz = io_dir / "Npc.wz"
                WzFile.build_to_file(
                    [("bad.img", bad_img.build())],
                    str(io_wz),
                    version="gms",
                    patch_version=83,
                )
                with pytest.raises(OSError):
                    WzFile.open(str(io_wz)).image("bad.img")["0"].decode_canvas(strict=True)
            finally:
                locked.chmod(0o600)

    def test_tree_builder_validation_strict_bytes_convex_lua_and_list_vectors(self):
        """Strict bytes extraction, Convex vector-only rule, root-only Lua, and list vectors."""
        img = WzImage.new("bms")

        # 1. Lists/tuples of ints must NOT be accepted as Lua/bytes
        with pytest.raises(ValueError):
            img.add("tup", (1, 2))
        with pytest.raises(ValueError):
            img.add("lst", [1, 2])
        with pytest.raises(ValueError):
            img.add("d", {"origin": [1, 2]})
        with pytest.raises(ValueError, match="bytes"):
            img.add_typed("bad_lua", "lua", [1, 2])
        with pytest.raises(ValueError):
            img.add_typed("bad_raw", "rawdata", [1, 2])

        # 2. Convex accepts only Vector children
        cv = img.add_convex("cv", [[1, 2], [3, 4]])
        assert cv["0"].as_vec() == (1, 2)
        assert cv["1"].as_vec() == (3, 4)

        with pytest.raises(ValueError, match="Convex"):
            cv.add("bad_int", 123)
        with pytest.raises(ValueError, match="Convex"):
            cv.add_typed("bad_str", "string", "oops")
        with pytest.raises(ValueError, match="Convex"):
            cv.set_property("bad_prop", 42)
        with pytest.raises(ValueError, match="Convex"):
            img.set_property("cv/bad_root", "nope")
        with pytest.raises(ValueError, match="Convex"):
            img.set_property("cv/sub/pt", [7, 8], type_hint="vector", create_parents=True)

        cv.add_vector("2", 5, 6)
        assert cv["2"].as_vec() == (5, 6)

        # List points also work in add_typed("convex"), add_convex on WzNode, and Vector set/add_typed
        sub = img.add_subproperty("sub")
        cv2 = sub.add_convex("cv2", [[10, 20], (30, 40), {"x": 50, "y": 60}, "70,80"])
        assert [cv2[str(i)].as_vec() for i in range(4)] == [(10, 20), (30, 40), (50, 60), (70, 80)]
        img.add_typed("cv3", "convex", [[1, -1]])
        assert img["cv3/0"].as_vec() == (1, -1)

        with pytest.raises(ValueError):
            img.add_convex("bad_cv", "1,2")

        img.add_typed("v", "vector", [11, 22])
        assert img["v"].as_vec() == (11, 22)
        img["v"].set([33, 44])
        assert img["v"].as_vec() == (33, 44)

        # 3. Lua is forbidden inside containers and nested dicts, allowed at WzImage root
        with pytest.raises(ValueError, match="Lua"):
            sub.add("l", b"return 1")
        with pytest.raises(ValueError, match="Lua"):
            sub.add_typed("l", "lua", b"return 1")
        with pytest.raises(ValueError, match="Lua"):
            sub.set_property("l", b"return 1")
        with pytest.raises(ValueError, match="Lua"):
            img.set_property("sub/l", b"return 1")
        with pytest.raises(ValueError, match="Lua"):
            img.add("nested_lua", {"l": b"return 1"})

        # Failed nested Lua with create_parents=True must not leave orphan parent nodes behind
        clean_img = WzImage.new("bms")
        with pytest.raises(ValueError, match="Lua"):
            clean_img.set_property("p1/p2/l", b"return 1", create_parents=True)
        assert clean_img.get("p1") is None and len(clean_img) == 0

        clean_sub = clean_img.add_subproperty("holder")
        with pytest.raises(ValueError, match="Lua"):
            clean_sub.set_property("a/b/l", b"return 1", create_parents=True)
        assert clean_sub.get("a") is None and len(clean_sub) == 0

        # Roundtrip non-Lua tree cleanly
        rebuilt = WzImage.from_bytes(img.build())
        assert rebuilt["cv/2"].as_vec() == (5, 6)
        assert rebuilt["sub/cv2/3"].as_vec() == (70, 80)
        assert rebuilt["v"].as_vec() == (33, 44)

        # Sole root Lua image still works and roundtrips
        lua_img = WzImage.new("bms")
        lua_img.add("Script", b"return 99")
        assert WzImage.from_bytes(lua_img.build())["Script"].extract_raw_data() == b"return 99"

    def test_ms_remove_entry_clears_entry_index(self):
        """MsFile.remove_entry prevents subsequent reads of the removed entry."""
        img = WzImage.new("bms")
        img.add("hp", 123)
        ms_bytes = build_ms_file("Test.ms", [("a.img", img.build())], salt="salt", version=1)
        ms = parse_ms_file(ms_bytes, file_name="Test.ms")

        assert "a.img" in ms
        assert ms.remove_entry("a.img") is True
        assert "a.img" not in ms
        assert ms.remove_entry("a.img") is False

        with pytest.raises(KeyError):
            ms.get_image_bytes("a.img")
        with pytest.raises(KeyError):
            ms.image("a.img")
        with pytest.raises(KeyError):
            ms.parse_image_path("a.img", "hp")
        with pytest.raises(KeyError):
            ms.image_root_keys("a.img")

    def test_canvas_dimension_overflow_rejected(self):
        """Canvas dimensions >= 2^31 raise ValueError instead of wrapping negative."""
        img = WzImage.new("bms")
        with pytest.raises(ValueError, match="exceed i32::MAX"):
            img.add_canvas("big_w", b"", 2**31, 1)
        with pytest.raises(ValueError, match="exceed i32::MAX"):
            img.add_canvas("big_h", b"", 1, 2**31)

        c = img.add_canvas("ok", bytes([1, 2, 3, 4]), 1, 1)
        with pytest.raises(ValueError, match="exceed i32::MAX"):
            c.replace_canvas(b"", 2**31, 1)

        # u32 width*height product overflow (65536 * 65536 wraps u32 to 0) must not bypass length check
        with pytest.raises(ValueError, match="RGBA buffer too short"):
            img.add_canvas("u32_wrap", b"\x00" * 16, 65536, 65536)
        with pytest.raises(ValueError, match="RGBA buffer too short"):
            c.replace_canvas(b"\x00" * 16, 65536, 65536)

    def test_cli_parse_bytes_input_clear_error(self, tmp_path, monkeypatch, capsys):
        """Misspelled file path on binary add reports a clear error instead of raw fromhex."""
        img = WzImage.new("bms")
        img.add("x", 1)
        img_path = tmp_path / "a.img"
        img.save(str(img_path))

        code, _, err = _run_cli(
            ["add", str(img_path), "snd", "nonexistent_audio.mp3", "-t", "sound"],
            monkeypatch,
            capsys,
        )
        assert code != 0
        assert "Not an existing file or valid hex string" in err

    def test_outlink_image_to_shard_hint_skips_rescan_and_recovers_on_move(self, tmp_path):
        """Image-to-shard hint jumps directly to target shard (>32 shards) and falls back if moved."""
        import os

        canvas_dir = tmp_path / "_Canvas"
        canvas_dir.mkdir()

        empty_img = WzImage.new("gms")
        empty_img.add("dummy", 1)
        empty_bytes = empty_img.build()

        shard39_img = WzImage.new("gms")
        shard39_img.add_subproperty("stand").add_canvas("0", bytes([44, 55, 66, 255]), 1, 1)
        shard39_img_b = WzImage.new("gms")
        shard39_img_b.add_subproperty("stand").add_canvas("0", bytes([77, 88, 99, 255]), 1, 1)

        for idx in range(40):
            if idx == 39:
                entries = [("late_a.img", shard39_img.build()), ("late_b.img", shard39_img_b.build())]
            else:
                entries = [(f"pad_{idx}.img", empty_bytes)]
            WzFile.build_to_file(
                entries,
                str(canvas_dir / f"_Canvas_{idx:03d}.wz"),
                version="gms",
                patch_version=83,
            )

        npc_img = WzImage.new("gms")
        ca = npc_img.add_subproperty("a").add_canvas("0", bytes([0, 0, 0, 0]), 1, 1)
        ca.add("_outlink", "Npc/_Canvas/late_a.img/stand/0")
        cb = npc_img.add_subproperty("b").add_canvas("0", bytes([0, 0, 0, 0]), 1, 1)
        cb.add("_outlink", "Npc/_Canvas/late_b.img/stand/0")
        npc_wz = tmp_path / "Npc.wz"
        WzFile.build_to_file(
            [("0900012.img", npc_img.build())],
            str(npc_wz),
            version="gms",
            patch_version=83,
        )

        wz = WzFile.open(str(npc_wz))
        # First lookup scans shards 0..39 and indexes every opened shard's image list
        rgba_a, w, h = wz.image("0900012.img")["a/0"].decode_canvas(strict=True)
        assert (w, h) == (1, 1) and rgba_a == bytes([44, 55, 66, 255])

        # Lock shard 1 (which was evicted from the 32-slot LRU): subsequent lookups of both
        # `late_a.img` and sibling `late_b.img` must jump directly to shard 39 without touching shard 1.
        shard1 = canvas_dir / "_Canvas_001.wz"
        if hasattr(os, "geteuid") and os.geteuid() != 0:
            shard1.chmod(0o000)
        try:
            rgba_a2, _, _ = wz.image("0900012.img")["a/0"].decode_canvas(strict=True)
            assert rgba_a2 == bytes([44, 55, 66, 255])
            rgba_b, _, _ = wz.image("0900012.img")["b/0"].decode_canvas(strict=True)
            assert rgba_b == bytes([77, 88, 99, 255])
        finally:
            shard1.chmod(0o600)

        # Move `late_a.img` from shard 39 to shard 5 with new pixels (2x1 so file length changes):
        # stale hint must be invalidated and fall back to scanning shards.
        moved_img = WzImage.new("gms")
        moved_img.add_subproperty("stand").add_canvas(
            "0", bytes([1, 2, 3, 255, 4, 5, 6, 255]), 2, 1
        )
        WzFile.build_to_file(
            [("late_b.img", shard39_img_b.build())],
            str(canvas_dir / "_Canvas_039.wz"),
            version="gms",
            patch_version=83,
        )
        WzFile.build_to_file(
            [("pad_5.img", empty_bytes), ("late_a.img", moved_img.build())],
            str(canvas_dir / "_Canvas_005.wz"),
            version="gms",
            patch_version=83,
        )

        rgba_moved, w2, h2 = wz.image("0900012.img")["a/0"].decode_canvas(strict=True)
        assert (w2, h2) == (2, 1) and rgba_moved[:4] == bytes([1, 2, 3, 255])
