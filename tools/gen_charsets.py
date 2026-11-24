"""Generate core/src/extract/charsets_table.rs: how CPython 3.13 resolves a charset label.

Usage: C:/Python313/python.exe -I tools/gen_charsets.py [out.rs]

bytes.decode(label, errors="replace") normalizes the label (Python/C _Py_normalize_encoding: keep ASCII
letters, digits and '.', lowercased; every other run becomes '_'; no leading or trailing '_'), then
encodings.search_function looks it up: first in encodings.aliases (as is, then with '.' replaced by '_'),
then as a module name of the encodings package. The tables below reproduce that lookup for every
codec module, as it behaves on Linux (the VPS): `mbcs` and `oem` exist only on Windows.

Each codec gets a decoding strategy:
- utf_8 / utf_8_sig / utf_16* / utf_32*: implemented in charset.rs with Python's error rules;
- single-byte codecs (every byte decodes on its own): a 256-entry table taken from Python itself;
- CJK codecs: the closest WHATWG encoding (encoding_rs); only undefined bytes can differ;
- non-text codecs and codecs that cannot decode with errors="replace": lossy UTF-8, exactly what
  scraping._decode falls back to;
- a few rare codecs without a counterpart (listed in DIVERGENT): lossy UTF-8 as well, a documented
  divergence.
"""
import codecs
import encodings
import encodings.aliases
import importlib
import pkgutil
import random
import sys
import warnings

warnings.simplefilter("ignore")  # unicode_escape warns about invalid escapes in the probes

EXPECTED = (3, 13, 2)
if sys.version_info[:3] != EXPECTED:
    sys.exit(f"needs CPython {'.'.join(map(str, EXPECTED))}, got {sys.version.split()[0]}")

WINDOWS_ONLY = {"mbcs", "oem"}
MANUAL = {
    "utf_8": "Utf8",
    "utf_8_sig": "Utf8Sig",
    "utf_16": "Utf16",
    "utf_16_le": "Utf16Le",
    "utf_16_be": "Utf16Be",
    "utf_32": "Utf32",
    "utf_32_le": "Utf32Le",
    "utf_32_be": "Utf32Be",
}
WHATWG = {
    "shift_jis": "shift_jis",
    "shift_jis_2004": "shift_jis",
    "shift_jisx0213": "shift_jis",
    "cp932": "shift_jis",
    "euc_jp": "euc-jp",
    "euc_jis_2004": "euc-jp",
    "euc_jisx0213": "euc-jp",
    "iso2022_jp": "iso-2022-jp",
    "iso2022_jp_1": "iso-2022-jp",
    "iso2022_jp_2": "iso-2022-jp",
    "iso2022_jp_2004": "iso-2022-jp",
    "iso2022_jp_3": "iso-2022-jp",
    "iso2022_jp_ext": "iso-2022-jp",
    "gb2312": "gbk",
    "gbk": "gbk",
    "gb18030": "gb18030",
    "big5": "big5",
    "big5hkscs": "big5",
    "cp950": "big5",
    "euc_kr": "euc-kr",
    "cp949": "euc-kr",
}
# Text codecs that decode with errors="replace" but have no implementation here.
DIVERGENT = {"hz", "iso2022_kr", "johab", "utf_7", "punycode", "unicode_escape", "raw_unicode_escape"}

modules = sorted(m.name for m in pkgutil.iter_modules(encodings.__path__))


def load(name):
    if not name or "." in name or name in WINDOWS_ONLY:
        return None
    try:
        mod = importlib.import_module("encodings." + name)
    except ImportError:
        return None
    getregentry = getattr(mod, "getregentry", None)
    if getregentry is None:
        return None
    return getregentry()


usable = {}
for name in modules:
    info = load(name)
    if info is not None:
        usable[name] = info


def single_byte_table(name):
    try:
        full = bytes(range(256)).decode(name, "replace")
    except Exception:  # noqa: BLE001
        return None
    if len(full) != 256:
        return None
    table = []
    for b in range(256):
        try:
            one = bytes([b]).decode(name, "replace")
        except Exception:  # noqa: BLE001
            return None
        if len(one) != 1 or one != full[b]:
            return None
        table.append(one)
    # Every ordered pair of bytes, plus random strings: a stateful or multi-byte codec (hz, escapes)
    # decodes some pair differently from its two bytes alone.
    pairs = bytes(b for a in range(256) for c in range(256) for b in (a, c))
    rng = random.Random(1)
    samples = [pairs] + [bytes(rng.randrange(256) for _ in range(rng.randrange(1, 40))) for _ in range(200)]
    for data in samples:
        try:
            decoded = data.decode(name, "replace")
        except Exception:  # noqa: BLE001
            return None
        if decoded != "".join(table[b] for b in data):
            return None
    if any(ord(c) > 0xFFFF for c in table):
        return None
    return table


def decodes_with_replace(name):
    sample = "<p>Caf\u00e9 &amp; co</p>".encode("utf-8") + bytes(range(256))
    try:
        out = sample.decode(name, "replace")
    except (LookupError, UnicodeError):
        return False
    return isinstance(out, str)


codec_order = []
kinds = {}
tables = []
table_index = {}
for name in sorted(usable):
    info = usable[name]
    if not getattr(info, "_is_text_encoding", True):
        kinds[name] = "Fallback"
    elif name in MANUAL:
        kinds[name] = MANUAL[name]
    else:
        table = single_byte_table(name)
        if table is not None:
            key = tuple(table)
            if key not in table_index:
                table_index[key] = len(tables)
                tables.append(table)
            ascii_ok = all(table[b] == chr(b) for b in range(128)) and all(ord(table[b]) >= 0x80 for b in range(128, 256))
            kinds[name] = f"SingleByte {{ table: {table_index[key]}, ascii: {'true' if ascii_ok else 'false'} }}"
        elif name in WHATWG:
            kinds[name] = f'Whatwg("{WHATWG[name]}")'
        elif not decodes_with_replace(name):
            kinds[name] = "Fallback"
        elif name in DIVERGENT:
            kinds[name] = "Fallback"
        else:
            sys.exit(f"no strategy for codec {name}")
    codec_order.append(name)
index = {name: i for i, name in enumerate(codec_order)}

for name in WHATWG:
    assert name in usable, name
for name in DIVERGENT:
    assert name in usable and decodes_with_replace(name), name


def c_normalize(name):
    """_Py_normalize_encoding: ASCII letters, digits and '.' kept (lowercased); other runs become '_'."""
    out = []
    punct = False
    for ch in name.encode("utf-8"):
        c = chr(ch)
        if (c.isascii() and c.isalnum()) or c == ".":
            if punct and out:
                out.append("_")
            out.append(c.lower())
            punct = False
        else:
            punct = True
    return "".join(out)


def resolve(norm):
    """encodings.search_function for an already normalized name: the codec module name, or None."""
    aliases = encodings.aliases.aliases
    aliased = aliases.get(norm) or aliases.get(norm.replace(".", "_"))
    candidates = [aliased, norm] if aliased is not None else [norm]
    for name in candidates:
        if name in usable:
            return name
    return None


alias_rows = []
for alias in sorted(encodings.aliases.aliases):
    if c_normalize(alias) != alias:
        continue  # a lookup key is always normalized, so this alias can never match
    target = resolve(alias)
    if target is not None:
        alias_rows.append((alias, index[target]))
module_rows = sorted((name, index[name]) for name in codec_order)

# Cross-check the emulation against the real lookup on every alias and module name.
for name in list(encodings.aliases.aliases) + modules:
    target = resolve(c_normalize(name))
    try:
        real = codecs.lookup(name).name
    except LookupError:
        real = None
    if name in WINDOWS_ONLY or encodings.aliases.aliases.get(name) in WINDOWS_ONLY:
        continue
    if target is None:
        assert real is None, (name, real)
    else:
        assert real is not None, name
        assert codecs.lookup(target).name == real, (name, target, real)

lines = []
w = lines.append
w("// @generated by tools/gen_charsets.py; do not edit.")
w(f"// Source: CPython {sys.version.split()[0]} encodings package (Linux codec set: no mbcs, no oem).")
w("")
w("use super::charset::{Codec, Kind};")
w("")
w("/// Every usable codec module, in name order.")
w(f"pub static CODECS: [Codec; {len(codec_order)}] = [")
for name in codec_order:
    w(f'    Codec {{ name: "{name}", kind: Kind::{kinds[name]} }},')
w("];")
w("")
w("/// Codec module names (sorted) and their index in `CODECS`.")
w(f"pub static MODULES: [(&str, u16); {len(module_rows)}] = [")
for name, i in module_rows:
    w(f'    ("{name}", {i}),')
w("];")
w("")
w("/// `encodings.aliases` keys (sorted) whose target resolves, and the codec index.")
w(f"pub static ALIASES: [(&str, u16); {len(alias_rows)}] = [")
for name, i in alias_rows:
    w(f'    ("{name}", {i}),')
w("];")
w("")
w("/// Decoding tables of the single-byte codecs (Python's `errors=\"replace\"` output per byte).")
w(f"pub static SINGLE_BYTE: [[u16; 256]; {len(tables)}] = [")
for table in tables:
    w("    [")
    for i in range(0, 256, 16):
        w("        " + ", ".join(f"0x{ord(c):04X}" for c in table[i:i + 16]) + ",")
    w("    ],")
w("];")
w("")

out = sys.argv[1] if len(sys.argv) > 1 else "core/src/extract/charsets_table.rs"
with open(out, "w", encoding="utf-8", newline="\n") as fh:
    fh.write("\n".join(lines))
counts = {}
for name in codec_order:
    k = kinds[name].split(" ")[0].split("(")[0]
    counts[k] = counts.get(k, 0) + 1
print(f"wrote {out}: {len(codec_order)} codecs {counts}, {len(alias_rows)} aliases, {len(tables)} tables")
print("lossy UTF-8 divergences:", ", ".join(sorted(DIVERGENT)))
