"""Generate the Python-derived test fixtures of core/tests/fixtures/ (design 5.7.2).

Usage (CPython 3.13.2 with beautifulsoup4 4.13.5 and httpx 0.28.1, from a checkout of the
`python-final` tag, e.g. `git archive python-final | tar -x -C <dir>`):

    <python> -I tools/gen_golden.py <python-final checkout> [out_dir]

Writes:
- extract-golden.json: `_extract_page` on the inputs of design 5.3.1, the quirks it depends on, the
  charset cases (P7) and a seeded random corpus of HTML fragments;
- pyurl-golden.json: urllib.parse results (urlsplit, hostname, port, urljoin, `_absolute_link`,
  parse_qsl, quote_plus, unquote, urlencode);
- charset-golden.json: label resolution and `_decode` output for every WHATWG label, every Python
  alias and spelling variants; httpx's charset parameter and the media type of Content-Type values;
- unicode-golden.json: isspace, casefold, NFKC netloc set, strip/split/splitlines and float repr;
- ssrf-golden.json: `ipaddress.ip_address(...).is_global` (IPv4-mapped first) for many addresses.

No network, no secrets: python-dotenv is stubbed so no .env file is read.
"""
import base64
import codecs
import encodings
import encodings.aliases
import ipaddress
import json
import logging
import math
import os
import pkgutil
import random
import struct
import sys
import types
import unicodedata
import urllib.parse as up
import warnings

warnings.simplefilter("ignore")
EXPECTED = (3, 13, 2)
if sys.version_info[:3] != EXPECTED:
    sys.exit(f"needs CPython {'.'.join(map(str, EXPECTED))}, got {sys.version.split()[0]}")
if len(sys.argv) < 2:
    sys.exit(__doc__)

sys.modules["dotenv"] = types.SimpleNamespace(load_dotenv=lambda *a, **k: False)
# build_links_section lives in openai_client.py; the SDK itself is never called here.
_openai_stub = types.ModuleType("openai")
_openai_stub.__getattr__ = lambda name: type(name, (Exception,), {})
sys.modules["openai"] = _openai_stub
sys.path.insert(0, sys.argv[1])
logging.disable(logging.CRITICAL)

import bs4  # noqa: E402
import httpx  # noqa: E402
from bot.openai_client import build_links_section  # noqa: E402
from bot.scraping import _absolute_link, _decode, _extract_page, _media_type  # noqa: E402

if bs4.__version__ != "4.13.5":
    sys.exit(f"needs beautifulsoup4 4.13.5, got {bs4.__version__}")

OUT = sys.argv[2] if len(sys.argv) > 2 else os.path.join(os.path.dirname(__file__), "..", "core", "tests", "fixtures")
SURROGATES = range(0xD800, 0xE000)


def scrub(s):
    """Lone surrogates (Python keeps chr(0xD800)) become U+FFFD, as in Rust strings."""
    return "".join("\ufffd" if ord(c) in SURROGATES else c for c in s)


def dump(name, data):
    path = os.path.join(OUT, name)
    with open(path, "w", encoding="utf-8", newline="\n") as fh:
        json.dump(data, fh, ensure_ascii=False, indent=0, sort_keys=False)
        fh.write("\n")
    print(f"wrote {path}")


# --------------------------------------------------------------------------------------------
# extract-golden.json
# --------------------------------------------------------------------------------------------

BASE = "https://www.studio.example.com/careers/"
LINKEDIN = "https://fr.linkedin.com/posts/studio_level-designer-activity-1"


def page_case(body, base=BASE, media_type="text/html", charset="utf-8", note=""):
    raw = body if isinstance(body, bytes) else body.encode("utf-8")
    case = {"note": note, "media_type": media_type, "charset": charset, "final_url": base}
    try:
        raw.decode("utf-8")
        case["body"] = raw.decode("utf-8")
    except UnicodeDecodeError:
        case["body_b64"] = base64.b64encode(raw).decode("ascii")
    try:
        p = _extract_page(raw, media_type, charset, base)
    except Exception as exc:  # noqa: BLE001
        case["python_error"] = type(exc).__name__
        return case
    text = scrub(p.text)
    links = [scrub(x) for x in p.links]
    labels = {scrub(k): scrub(v) for k, v in p.link_labels.items()}
    if text != p.text or links != list(p.links) or labels != dict(p.link_labels):
        case["surrogates_replaced"] = True
    case.update({"text": text, "links": links, "labels": labels})
    return case


HANDCRAFTED = [
    # design 5.3.1 table and the parity probes (P6, P14)
    ("<div><header>H</ header><p>kept?</p></div>", "end tag with a space closes header"),
    ("<script>x</ script>y</script><p>t</p>", "raw text closes only at </\\s*script\\s*>"),
    ("<p>Job text</p><div class=\"x", "unterminated start tag at EOF"),
    ("<script>var a='</script x>';</script><p>t</p>", "</script x> does not close"),
    ("<p>a</p><!-- c -- > visible --><p>b</p>", "comment closes at -- >"),
    ("<p>Job text</p><!-- unterminated > more", "unterminated comment"),
    ("<p>Job</p></ p><p>x</p>", "</ p>"),
    ("<header><div>H</ div></header><p>after</p>", "</ div> inside header"),
    ("<p>a</p><![foo[x]]><p>b</p>", "Q27 unknown marked section"),
    ("<p>a</p><![ x<p>b</p>", "Q27 marked section without a name"),
    ("<p>a</p><![if !IE]><p>b</p><![endif]>", "conditional comment"),
    ("<p>a<![CDATA[x <b>y</b> &amp;]]>b</p>", "CDATA is text, raw"),
    ("<template><![CDATA[cd]]><p>tpl</p></template><rt>r</rt><rp>(</rp><p>t</p>", "CDATA inside template is text"),
    ("<style>p{}</style><script>a<b</script><noscript>n</noscript><svg><text>s</text></svg><nav>v</nav><p>t</p>", "dropped tags"),
    ("<script>never closed <p>lost", "unterminated script drops the rest"),
    ("<style>x</style ><p>t</p><style>y</STYLE><p>u</p>", "style close variants"),
    ("<script\u00a0x>y</script><p>t</p>", "nbsp in a tag name"),
    ("<script>a</script\u00a0><p>t</p>", "nbsp before > closes raw text"),
    ("<script>a</script\u3000><p>t</p>", "ideographic space closes raw text"),
    ("<script>a</\u017fcript><p>hidden</p></script><p>t</p>", "long s does not close"),
    ("<p>a</p><!DOCTYPE html><?pi x?><!x><p>b</p>", "markup declarations split text"),
    ("<p>a<!---->b<!-->c-->d<!--->e--->f</p>", "comment edge forms"),
    ("<p>a</p><!DOCTYP", "bogus declaration at EOF"),
    ("<p>a</p><!--", "comment opener at EOF"),
    ("<p>a</p><a href=\"/x", "attribute at EOF"),
    ("<p>a</p></div", "end tag at EOF"),
    ("<p>a</p><?php echo", "pi at EOF"),
    ("<p>a</p><", "lt at EOF"),
    ("<p>a &amp b</p>", "amp without semicolon"),
    ("<p>a &ampx; b &notit; c &copy d</p>", "legacy names in text"),
    ("<p>caf&eacute; &#233; &#x41;&#X42; &#147; &#129; &#0; &#xD800; &#9999999999;</p>", "char refs"),
    ("<p>&foo; &foo-bar; &foo.bar baz</p>", "unknown names lose the ;"),
    ("<p>a&#65a b</p><p>c</p>", "&# without a valid reference, ; later"),
    ("<p>a&#zz</p><p>c</p><p>d</p>", "&# bail without any ; after"),
    ("<p>x;</p><p>a&#65a b</p><p>c&#99g</p><p>tail</p>", "&# bails with the only ; before them"),
    ("<p>a&#65a b</p><p>c;</p><p>d&#zz</p><p>e;</p><p>f</p>", "two &# bails, ; after each: feed then close"),
    ("<p>a&#zz;</p><p>b</p>", "&# bail with ; right after"),
    ("<p>a&#x;</p><p>b &#xyz</p>", "&#x without digits"),
    ("<div class=\"x\">a&#65a;</div><p>b</p><p>c&#;</p>", "first bail consumes &#, second flushes the rest"),
    ("<p>end &am", "entity at EOF"),
    ("<p>end &a", "two-char entity at EOF"),
    ("<p>end &a-b", "entity at EOF with dash"),
    ("<p>end &", "amp at EOF"),
    ("<p>end &#", "&# at EOF"),
    ("<p>a < b and c<d e</p>", "stray lt"),
    ("<P>Hello <B>world</B>!</P><DIV>x</div>", "upper case tags"),
    ("<div><p>a<p>b</div>c", "no implicit end tags"),
    ("<a href=/1>one<a href=/2>two</a>three</a>", "nested anchors"),
    ("<br><br/>t</br>u", "void quirk: <br/> after <br> stays open"),
    ("<img src=a><p>x</p><img src=\"b\"/><p>Job text lost</p><p>more</p>", "img quirk swallows content"),
    ("<div><img src=a><img src=\"b\"/>inside</div><p>after</p>", "img quirk ends at the parent's end tag"),
    ("<p>a</br>b</p><p>c</br></br>d</p>", "stray void end tags"),
    ("<section><header>Kept header</header></section><header>Dropped</header><footer>F</footer>", "chrome rule"),
    ("<main><div><footer>kept footer</footer></div></main><article><nav>n</nav><header>h</header></article>", "containers"),
    ("<header><section><header>inner</header></section></header><p>t</p>", "header outside wins"),
    ("<div class=\"related-posts\">rel <a href=\"https://lnkd.in/x\">x</a></div><p>post</p>", "related-posts kept off LinkedIn"),
    ("<p>x</p><textarea>ta</textarea><select><option>opt</option></select><title>tt</title><button>btn</button>", "form text"),
    ("<p>Line\u00a0two   spaced</p><p>\u2028a\u2029b\x0bc\x0cd\x1ce\x1df\x1eg\x85h</p>", "line breaks and nbsp"),
    ("<p>  \t \r\n  </p><p>\u3000x\u3000</p>", "whitespace-only nodes"),
    ("<a href=\"https://jobs.example.com/1#frag\" title=\"T1\"></a><a href=\"  /rel/path?x=1  \">  Rel   link  </a>", "labels and stripping"),
    ("<a href=\"#top\">Top</a><a href=\"?page=2\">Next</a><a href=\"HTTPS://Upper.example.com/A\">Upper</a>", "fragment, query, scheme case"),
    ("<a href=\"mailto:x@y.z\">m</a><a href=\"javascript:void(0)\">j</a><a href=\"ftp://x/y\">f</a><a>no href</a><a href>empty</a><a href=\"   \">blank</a>", "non-http links"),
    ("<a href=\"/a\" href=\"/b\" title=\"t1\" title=\"t2\">x</a>", "duplicate attributes"),
    ("<a href=\"/jobs/1\"></a><a href=\"/jobs/1\">  </a><a href=\"/jobs/1\">Second</a>", "first non-empty label wins"),
    ("<a href=\"/j\" title=\"  \" aria-label=\"Aria\"></a><a href=\"/k\" aria-label=\"  \"></a>", "aria-label fallback"),
    ("<a href=\"/long\">" + "word " * 40 + "</a>", "label cut at 80"),
    ("<a href=\"/x\"><img alt=a><span>in</span><nav>dropped</nav> after</a>", "label skips dropped text"),
    ("<template><a href=\"/t\">tpl text</a></template><rt><a href=\"/r\" title=\"RT\">rt text</a></rt>", "anchors in string containers"),
    ("<nav><a href=\"/n\">nav</a></nav><header><a href=\"/h\">h</a></header><a href=\"/ok\">ok</a>", "anchors in dropped subtrees"),
    ("<a href=\"//cdn.example.org/a?b#c\">cdn</a><a href=\"../up/./x\">up</a><a href=\"a//b\">ab</a>", "relative forms"),
    ("<a href=\"https://[::1]/x\">v6</a><a href=\"https://[bad/x\">bad</a><a href=\"https://a\uff0fb.com/\">nfkc</a>", "invalid hosts"),
    ("<a href=\"/a&amp;b?c=1&amp;d=2\">amp</a><a href=\"/x&nbsp;y\">nbsp</a><a href=\"/q&quot\">q</a>", "entities in href"),
    ("<a href=x/>bare slash</a><a href='/s' title=it's>q</a>", "bare values"),
    ("<a b= 'c>x</a><p>t</p>", "attribute value backtracking (space)"),
    ("<a b=='c>x</a><p>t</p>", "attribute value backtracking (equals)"),
    ("<a b=\"c>x</a><p>t</p>", "unclosed quote spans markup"),
    ("<a\x00b>x</a><p>t</p>", "NUL after a tag name"),
    ("<a/b>x</a><div/>y<p//>z</p>", "slashes in tags"),
    ("<a href=\"/q\"title=\"no space\">x</a>", "attribute after a quote"),
    ("<p title=\"a>b\">x</p>", "quoted >"),
    ("<x-job data-a=1>custom</x-job><caf\u00e9>t</caf\u00e9><DIV\u212a>k</div\u212a>", "custom and non-ASCII names"),
    ("<lin\u212a>x</lin\u212a><p>t</p>", "kelvin sign makes a void name"),
    ("\ufeff<p>bom</p>", "UTF-8 BOM is text"),
    ("<p>\x00nul\x01</p>", "control characters"),
    ("<p>a</p>\n<p>b</p>\r\n<p>c</p>", "newlines between tags"),
]

LINKEDIN_CASES = [
    ("<p>x</p><div class='related-posts'>Other post <a href='https://ats.example.com/1'>Apply</a></div>", "related-posts"),
    ("<div class=\"feed related-posts other\">r</div><p>kept</p>", "class token"),
    ("<div class=\"Related-Posts\">case</div><div class=\"related-posts-x\">suffix</div><p>kept</p>", "case-sensitive token"),
    ("<div class=\"x\u00a0related-posts\">nbsp separated</div><p>kept</p>", "nbsp separates tokens"),
    ("<div class=\"related&#45;posts\">entity</div><p>kept</p>", "entity in class"),
    ("<div class=\"x\" class=\"related-posts\">last class wins</div><p>kept</p>", "duplicate class"),
    ("<section class=\"related-posts\"><header>h</header><a href=\"https://lnkd.in/a\">a</a></section><a href=\"https://lnkd.in/level-designer\">post link</a>", "links inside dropped blocks"),
    ("<img class=\"related-posts\" src=a><p>after void</p>", "void element with the class"),
]

BYTE_CASES = [
    (b"<p>Lead\x85Artist</p>", "iso8859-1", "latin-1 NEL"),
    (b"<p>Lead\x85Artist</p>", "iso-8859-1", "latin-1"),
    (b"<p>Lead\x92s</p>", "latin", "latin alias"),
    (b"<p>Lead\x92s \x81\x8d\x8f\x90\x9d</p>", "windows-1252", "cp1252 undefined bytes"),
    (b"<p>Concepteur de niveaux, Montr\xe9al</p>", "iso-8859-1", "TEST-SCR-12"),
    ("<p>Développeur gameplay</p>".encode("utf-8"), "idna", "TEST-SCR-14"),
    ("<p>Développeur</p>".encode("utf-8"), "no-such-codec", "unknown label"),
    ("<p>Développeur</p>".encode("utf-8"), "", "empty charset"),
    (b"<p>caf\xe9 \xa4</p>", "iso-8859-15", "latin-9"),
    (b"<p>\xc1\xc2 \xa0x</p><a href=\"/\xe9\">l\xe9</a>", "koi8-r", "koi8-r"),
    (b"<p>a\xa0b</p><a\xa0href=x>t</a>", "latin1", "latin-1 nbsp in a tag"),
    (b"<script>a</script\xa0><p>t</p>", "latin1", "latin-1 nbsp closes raw text"),
    ("<p>caf\u00e9 \u2603</p>".encode("utf-16"), "utf-16", "utf-16 with BOM"),
    ("<p>caf\u00e9</p>".encode("utf-16-le"), "utf-16le", "utf-16le"),
    ("<p>caf\u00e9</p>".encode("utf-16-be"), "UTF-16BE", "utf-16be"),
    ("<p>caf\u00e9</p>".encode("utf-32"), "utf-32", "utf-32"),
    ("\ufeff<p>sig</p>".encode("utf-8"), "utf-8-sig", "utf-8-sig"),
    (b"<p>bad \xe2\x82 utf8 \xf0\x9f\x98 \xed\xa0\x80 \xc0\xaf end</p><a href=\"/\xff\">\xfe</a>", "utf-8", "invalid utf-8"),
    (b"<p>\x82\xa0\x82\xa2 ok</p>", "shift_jis", "shift_jis"),
    (b"<p>\xa4\xa2\xa4\xa4</p>", "euc-jp", "euc-jp"),
    (b"<p>\xc4\xe3\xba\xc3</p>", "gbk", "gbk"),
    (b"<p>\x80\xff caf\xe9</p>", "ascii", "ascii"),
    (b"<p>\xe9</p>", "cp437", "cp437"),
    (b"\x4c\x6f\x8a", "cp037", "EBCDIC (not ASCII-compatible)"),
]


def fragments():
    tags = [
        "<div>", "</div>", "<p class=\"x\">", "</p>", "<a href=\"/j/{n}\">", "</a>",
        "<a href='https://x.com/{n}' title=\"T {n}\">", "<a href=\"#f{n}\">", "<a href=\"//h{n}.com/p\">",
        "<header>", "</header>", "<footer>", "</footer>", "<section>", "</section>", "<article>", "</article>",
        "<main>", "</main>", "<nav>", "</nav>", "<script>", "</script>", "</script >", "</ script>", "<style>",
        "</style>", "<svg>", "</svg>", "<noscript>", "</noscript>", "<img src=x>", "<img src=\"y\"/>", "<br>",
        "<br/>", "</br>", "<template>", "</template>", "<rt>", "</rt>", "<textarea>", "</textarea>", "<title>",
        "</title>", "<b>", "</b>", "<span>", "</span>", "<li>", "<x-custom>", "</x-custom>", "<DIV>", "</Div>",
        "<div class=\"related-posts\">", "<a href=\"/k\" aria-label=\"L{n}\">",
    ]
    weird = [
        "<", ">", "</>", "<!--", "-->", "-- >", "<!-- c -->", "<![CDATA[", "]]>", "<![if x]>", "<![endif]>",
        "<!DOCTYPE html>", "<?php x ?>", "<!x>", "</ x>", "</1>", "<a b='c>", "<a b==\"c>", "\"", "'", "=", "/",
        "<a/b>", "<p/>", "<a href=", "</a\u00a0>", "<a\u00a0b>",
    ]
    entities = [
        "&amp;", "&amp", "&lt;", "&nbsp;", "&#233;", "&#x41;", "&#65a", "&#", "&#;", "&foo;", "&foo", "&",
        "&notit;", "&#128;", "&#129;", "&#0;", "&eacute", "&a-b", ";",
    ]
    text = [
        "job", "Senior Artist", " ", "  ", "\n", "\r\n", "\t", "\u00a0", "\u2028", "\x0b", "\u00e9t\u00e9",
        "\u65e5\u672c", "x", "Level Designer", "\u3000",
    ]
    return tags, weird, entities, text


def fuzz_cases(count, seed):
    tags, weird, entities, text = fragments()
    rng = random.Random(seed)
    pools = [(tags, 5), (weird, 2), (entities, 2), (text, 4)]
    weighted = [pool for pool, w in pools for _ in range(w)]
    bases = [BASE, LINKEDIN, "http://x.com", "https://a.com/d/p;q?r#s"]
    out = []
    for i in range(count):
        parts = []
        for _ in range(rng.randrange(3, 26)):
            pool = rng.choice(weighted)
            parts.append(rng.choice(pool).replace("{n}", str(rng.randrange(6))))
        case = page_case("".join(parts), base=rng.choice(bases), note=f"fuzz {seed}/{i}")
        out.append(case)
    return out


extract_cases = []
for body, note in HANDCRAFTED:
    extract_cases.append(page_case(body, note=note))
for body, note in LINKEDIN_CASES:
    extract_cases.append(page_case(body, base=LINKEDIN, note="linkedin: " + note))
    extract_cases.append(page_case(body, base="https://notlinkedin.com/p", note="not linkedin: " + note))
for body, cs, note in BYTE_CASES:
    extract_cases.append(page_case(body, charset=cs, note="charset: " + note))
extract_cases.append(page_case("  Gameplay Programmer \n\n Lyon ", media_type="text/plain", note="text/plain"))
extract_cases.append(page_case(b"Lead\x85Artist\r\nx", media_type="text/plain", charset="latin-1", note="text/plain latin-1"))
extract_cases.append(page_case("<p>Tech Artist</p>", media_type="application/xhtml+xml", note="xhtml"))
extract_cases += fuzz_cases(1200, 20261124)
dump("extract-golden.json", {"generator": "tools/gen_golden.py", "cases": extract_cases})

# --------------------------------------------------------------------------------------------
# pyurl-golden.json
# --------------------------------------------------------------------------------------------

URLS = [
    "HTTP://user:pw@WWW.Example.COM:8080/a/b;p?x=1#frag", "https://example.com", "https://example.com:/x",
    "https://example.com:99999/x", "https://example.com:abc/", "https://example.com:0/x", "https://[::1]:8080/a",
    "https://[::1/x", "https://::1]/x", "https://[zz]/x", "https://[1.2.3.4]/x", "https://[v1.x]/x", "https://[v.x]/x",
    "https://[fe80::1%eth0]/x", "https://[FE80::1%ETH0]:1/x", "https://x[::1]/", "https://[::1]x/", "https://[x]@example.com/",
    "https://a\uff0fb.com/x", "https://ex\u00e4mple.com/\u00c4", "https://\u2100.com/", "mailto:x@y.com", "//example.com/a",
    "  \thttps://a.com/x\ny", "\x01https://a.com/", "a b:c", "2fa:x", "a/b:c", "https:x", "https:/x", "https:///x",
    "javascript:alert(1)", "data:text/html,<p>x</p>", "https://a.com/x?#", "https://a.com/x#y?z", "?q", "#f", "",
    "HTTPS://EXAMPLE.com/X", "file:///etc/passwd", "ftp://www.Example.com/X/", "http://a.com/b?c=%zz&d=%E9",
    "tel:+33 1", "https://user@[::ffff:1.2.3.4]:80/", "https://1.2.3.4.5/", "https://\u0130stanbul.com/",
]
BASES = [
    "https://www.studio.example.com/careers/", "https://en.wikipedia.org/wiki/Page",
    "https://studio.example.com/a//b/c;p?q=1#f", "http://x.com", "https://x.com/dir/", "https://x.com/a/b;p?q",
    "https://www.linkedin.com/posts/x", "https://a.com/%7Euser/file.html",
]
HREFS = [
    "#top", "#", "/", "/a/b?x=1#f", "/a/./b", "/a/../b", "/a?", "/a?#f", "jobs/1", "jobs/", "jobs?x", "jobs?",
    "./x", "../x", "../../../../x", "a//b", "?page=2", "?", "?#x", "//cdn.x.com/a", "//cdn.x.com", "//cdn.x.com?",
    "///x", "//[::1]/a", "HTTPS://Upper.example.com/A", "https://a.com", "https://a.com?x=1", "https://a.com/p?",
    "https://a.com/p?#f", "http://a.com/x#y", "http://a.com/x", "http://a.com/x?", "mailto:x@y.z",
    "javascript:void(0)", "ftp://x/y", "tel:+33", "2fa:x", "a b:c", "a/b:c", "c:\\x", "https:x", "https:/x",
    "https://[::1]/x", "https://a.com/x;p", "x;y", "..;y", "wiki/A_(b)", "/wiki/Caf%C3%A9", "/wiki/Caf\u00e9",
    "https://ex.com/\u00fc?k=v w", "data:text/html,x", "https://a.com/x?#", "/a b", "a\tb", "/x\ny", "\u00e9/x",
    "https://a\uff0fb.com/", "//a\uff0fb.com/", "https://ex\u00e4mple.com/", "HTTP://X.COM/Y", "Http://x.com/#",
    "https:///x", "http:///x", ".hidden", "...", "a/.", "a/..", "/.", "/..", "//", "x?y?z#w#v", "/a%2Fb",
    "https://a.com:99999/", "https://a.com:x/", "\u00a0/x", "/x\u00a0", "#\u00e9", "https://[v1.a]/", "https://[bad/",
]
pyurl = {"split": [], "join": [], "absolute_link": [], "qsl": [], "quote_plus": [], "unquote": [], "urlencode": []}
for u in URLS:
    row = {"url": u}
    try:
        s = up.urlsplit(u)
        row.update({"scheme": s.scheme, "netloc": s.netloc, "path": s.path, "query": s.query, "fragment": s.fragment,
                    "hostname": s.hostname})
        try:
            row["port"] = s.port
        except ValueError:
            row["port_error"] = True
        p = up.urlparse(u)
        row["params"] = p.params
        row["unparse"] = up.urlunparse(p)
        row["defrag"] = up.urldefrag(u).url
    except ValueError:
        row["error"] = True
    pyurl["split"].append(row)
for b in BASES:
    for h in HREFS:
        try:
            joined = up.urljoin(b, h)
        except ValueError:
            joined = None
        pyurl["join"].append({"base": b, "href": h, "out": joined})
        pyurl["absolute_link"].append({"base": b, "href": h, "out": _absolute_link(h, b)})
for qs in ["a=1&&b=&;c=%e2%9c%93&d=a+b&e=%zz&f=%E9", "a&b=", "=x&y=", "%C3%A9t%C3", "k=%2B+%20", "a=b=c", "\u00e9=%E9"]:
    pyurl["qsl"].append({"in": qs, "blank": up.parse_qsl(qs, keep_blank_values=True), "noblank": up.parse_qsl(qs)})
    pyurl["unquote"].append({"in": qs, "out": up.unquote(qs), "plus": up.unquote_plus(qs)})
for s in ["a b/~*\u00e9", "~._-", "x=1&y", "\u2603 \u00a0", "", "+%"]:
    pyurl["quote_plus"].append({"in": s, "out": up.quote_plus(s)})
pyurl["urlencode"].append({"in": [["q", "a b"], ["z", "~._-*"], ["\u00e9", "&="]],
                           "out": up.urlencode([("q", "a b"), ("z", "~._-*"), ("\u00e9", "&=")])})
dump("pyurl-golden.json", pyurl)

# --------------------------------------------------------------------------------------------
# charset-golden.json
# --------------------------------------------------------------------------------------------

WHATWG_LABELS = [
    'l1', 'l2', 'l3', 'l4', 'l5', 'l6', 'l9', '866', 'mac', 'koi', 'gbk', 'big5', 'utf8', 'koi8', 'sjis', 'ucs-2',
    'ms932', 'cp866', 'utf-8', 'cp819', 'ascii', 'x-gbk', 'greek', 'cp1250', 'cp1251', 'latin1', 'gb2312', 'cp1252',
    'latin2', 'cp1253', 'latin3', 'cp1254', 'latin4', 'cp1255', 'csbig5', 'latin5', 'utf-16', 'cp1256', 'ibm866',
    'latin6', 'cp1257', 'cp1258', 'greek8', 'ibm819', 'arabic', 'visual', 'korean', 'euc-jp', 'koi8-r', 'koi8_r',
    'euc-kr', 'x-sjis', 'koi8-u', 'hebrew', 'tis-620', 'gb18030', 'ksc5601', 'gb_2312', 'dos-874', 'cn-big5',
    'unicode', 'chinese', 'logical', 'cskoi8r', 'cseuckr', 'koi8-ru', 'x-cp1250', 'ksc_5601', 'x-cp1251', 'iso88591',
    'csgb2312', 'x-cp1252', 'iso88592', 'x-cp1253', 'iso88593', 'ecma-114', 'x-cp1254', 'iso88594', 'x-cp1255',
    'iso88595', 'x-x-big5', 'x-cp1256', 'csibm866', 'iso88596', 'x-cp1257', 'iso88597', 'asmo-708', 'ecma-118',
    'elot_928', 'x-cp1258', 'iso88598', 'iso88599', 'cyrillic', 'utf-16be', 'utf-16le', 'us-ascii', 'ms_kanji',
    'x-euc-jp', 'iso885910', 'iso8859-1', 'iso885911', 'iso8859-2', 'iso8859-3', 'iso885913', 'iso8859-4',
    'iso885914', 'iso8859-5', 'iso885915', 'iso8859-6', 'iso8859-7', 'iso8859-8', 'iso-ir-58', 'iso8859-9',
    'csunicode', 'macintosh', 'shift-jis', 'shift_jis', 'iso-ir-100', 'iso8859-10', 'iso-ir-110', 'gb_2312-80',
    'iso-8859-1', 'iso_8859-1', 'iso-ir-101', 'iso8859-11', 'iso-8859-2', 'iso_8859-2', 'hz-gb-2312', 'iso-8859-3',
    'iso_8859-3', 'iso8859-13', 'iso-8859-4', 'iso_8859-4', 'iso8859-14', 'iso-ir-144', 'iso-8859-5', 'iso_8859-5',
    'iso8859-15', 'iso-8859-6', 'iso_8859-6', 'iso-ir-126', 'iso-8859-7', 'iso_8859-7', 'iso-ir-127', 'iso-ir-157',
    'iso-8859-8', 'iso_8859-8', 'iso-ir-138', 'iso-ir-148', 'iso-8859-9', 'iso_8859-9', 'iso-ir-109', 'iso-ir-149',
    'big5-hkscs', 'csshiftjis', 'iso-8859-10', 'iso-8859-11', 'csisolatin1', 'csisolatin2', 'iso-8859-13',
    'csisolatin3', 'iso-8859-14', 'windows-874', 'csisolatin4', 'iso-8859-15', 'iso_8859-15', 'csisolatin5',
    'iso-8859-16', 'csisolatin6', 'windows-949', 'csisolatin9', 'csiso88596e', 'csiso88598e', 'unicodefffe',
    'unicodefeff', 'csmacintosh', 'csiso88596i', 'csiso88598i', 'windows-31j', 'x-mac-roman', 'iso-2022-cn',
    'iso-2022-jp', 'csiso2022jp', 'iso-2022-kr', 'csiso2022kr', 'replacement', 'windows-1250', 'windows-1251',
    'windows-1252', 'windows-1253', 'windows-1254', 'windows-1255', 'windows-1256', 'windows-1257', 'windows-1258',
    'iso-8859-6-e', 'iso-8859-8-e', 'iso-8859-6-i', 'iso-8859-8-i', 'sun_eu_greek', 'csksc56011987', 'unicode20utf8',
    'unicode11utf8', 'ks_c_5601-1987', 'ansi_x3.4-1968', 'ks_c_5601-1989', 'x-mac-cyrillic', 'x-user-defined',
    'csiso58gb231280', 'iso-10646-ucs-2', 'iso_8859-1:1987', 'iso_8859-2:1987', 'iso_8859-6:1987', 'iso_8859-7:1987',
    'iso_8859-3:1988', 'iso_8859-4:1988', 'iso_8859-5:1988', 'iso_8859-8:1988', 'x-unicode20utf8', 'iso_8859-9:1989',
    'csisolatingreek', 'x-mac-ukrainian', 'iso-2022-cn-ext', 'csisolatinarabic', 'csisolatinhebrew',
    'unicode-1-1-utf-8', 'csisolatincyrillic', 'cseucpkdfmtjapanese',
]
WINDOWS_ONLY = {"mbcs", "oem"}
modules = sorted(m.name for m in pkgutil.iter_modules(encodings.__path__))
usable = set()
for m in modules:
    if m in WINDOWS_ONLY:
        continue
    try:
        mod = __import__("encodings." + m, fromlist=["*"])
    except ImportError:
        continue
    if hasattr(mod, "getregentry"):
        usable.add(m)


def c_normalize(name):
    """_Py_normalize_encoding (what codecs.lookup passes to the search function)."""
    out, punct = [], False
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


def module_of(label):
    """The module encodings.search_function imports for `label` (Linux codec set), checked
    against the real codecs.lookup."""
    norm = c_normalize(label)
    aliases = encodings.aliases.aliases
    aliased = aliases.get(norm) or aliases.get(norm.replace(".", "_"))
    found = None
    for name in ([aliased, norm] if aliased is not None else [norm]):
        if name and "." not in name and name in usable:
            found = name
            break
    try:
        real = codecs.lookup(label).name
    except LookupError:
        real = None
    if found is None:
        assert real is None or real in ("mbcs", "oem"), (label, real)
    else:
        assert codecs.lookup(found).name == real, (label, found, real)
    return found


labels = list(WHATWG_LABELS) + sorted(encodings.aliases.aliases) + modules
labels += ["UTF-8", "Utf8", " utf-8 ", "utf--8", "ISO8859-1", "iso8859.1", "iso.8859.1", "latin-1", "LATIN_1",
           "x-unknown", "", "_", "utf_8;", "us", "cp367", "ibm-819", "ANSI_X3.4-1968", "ANSI_X3_4_1968",
           "windows_1252", "cp-1252", "\u00e9utf8", "utf8\u00e9", "dbcs", "mbcs", "oem", "cp65001", "utf-8-sig"]
samples = [
    b"<p>Caf\xc3\xa9 &amp; \xe2\x82\xac</p>",
    bytes(range(256)),
    bytes(b for i in range(64) for b in (i * 4 % 256, 0x41)),
    "<p>\u65e5\u672c \u00e9t\u00e9</p>".encode("utf-16"),
]
charset_rows = []
decoded_by_module = {}
seen = set()
for label in labels:
    if label in seen:
        continue
    seen.add(label)
    mod = module_of(label)
    if label in WINDOWS_ONLY or encodings.aliases.aliases.get(label) in WINDOWS_ONLY:
        mod = None
    charset_rows.append({"label": label, "module": mod})
    key = mod or ""
    if key not in decoded_by_module:
        decoded_by_module[key] = [scrub(_decode(s, label) if mod else s.decode("utf-8", errors="replace")) for s in samples]
content_types = [
    "text/html; charset=UTF-8", "text/html; charset=\"ISO-8859-1\"", "text/html;charset=", "text/html",
    "text/html; foo=\"a;b\"; Charset=latin1", "text/html; charset=utf-8; charset=latin1", "charset=koi8-r",
    "text/html; charset='utf-8'", "text/html; CHARSET = Windows-1252 ;", "text/html; charset=\"a\\\"b\"",
    "text/html; charset=caf\u00e9", "text/html; charset*=utf-8''latin1", " Text/HTML ; charset=UTF-8",
    "text/html;;charset=utf-8", "text/plain; format=flowed; charset=us-ascii", "application/xhtml+xml; charset=<utf-8>",
]
ct_rows = []
for ct in content_types:
    resp = httpx.Response(200, headers=[(b"content-type", ct.encode("utf-8"))])
    ct_rows.append({"content_type": ct, "charset": resp.charset_encoding, "media_type": _media_type(ct)})
ct_rows.append({"content_type": None, "charset": None, "media_type": _media_type(None)})
dump("charset-golden.json", {"labels": charset_rows, "decoded": decoded_by_module,
                             "samples_b64": [base64.b64encode(s).decode("ascii") for s in samples],
                             "content_types": ct_rows})

# --------------------------------------------------------------------------------------------
# unicode-golden.json
# --------------------------------------------------------------------------------------------

rng = random.Random(7)
pool = " \t\n\r\x0b\x0c\x1c\x1d\x1e\x1f\x85\xa0\u1680\u2000\u2028\u2029\u202f\u205f\u3000abc\u00e9\u00df\ufb01\u03a3\u0130K\u212a\u1e9e"
strings = ["", " ", "  a b  ", "\u00a0a\u00a0", "a\r\nb\rc\nd", "\u03a3\u0391\u03a3", "Stra\u00dfe GmbH", "\ufb01nal \u216b \u03a3\u0391\u03a3"]
strings += ["".join(rng.choice(pool) for _ in range(rng.randrange(1, 12))) for _ in range(300)]
string_rows = [{"in": s, "strip": s.strip(), "split": s.split(), "splitlines": s.splitlines(), "casefold": s.casefold(),
                "lower": s.lower(), "len": len(s)} for s in strings]
floats = [0.0, -0.0, 1.0, 45000.0, 1e16, 1e15, 1e-4, 1e-5, 123.456, 1.5e-7, 1e22, 1.2345e100, 5e-324, 0.1, 1 / 3,
          9007199254740993.0, 123456789012345680.0, 2e16 + 8, 1.7976931348623157e308, 2.2250738585072014e-308]
frng = random.Random(11)
for _ in range(300):
    floats.append(struct.unpack("<d", struct.pack("<Q", frng.getrandbits(64)))[0])
    floats.append(frng.uniform(-1e6, 1e6))
    floats.append(round(frng.uniform(0, 1e5), frng.randrange(0, 4)))
float_rows = [{"bits": struct.unpack("<Q", struct.pack("<d", f))[0], "repr": repr(f)} for f in floats if not math.isnan(f)]
unicode_data = {
    "unidata_version": unicodedata.unidata_version,
    "whitespace": [cp for cp in range(0x110000) if not 0xD800 <= cp < 0xE000 and chr(cp).isspace()],
    "casefold": {str(cp): chr(cp).casefold() for cp in range(0x110000) if not 0xD800 <= cp < 0xE000 and chr(cp).casefold() != chr(cp)},
    "nfkc_netloc": [cp for cp in range(0x80, 0x110000) if not 0xD800 <= cp < 0xE000
                    and any(t in unicodedata.normalize("NFKC", chr(cp)) for t in "/?#@:")],
    "strings": string_rows,
    "floats": float_rows,
}
dump("unicode-golden.json", unicode_data)

# --------------------------------------------------------------------------------------------
# ssrf-golden.json
# --------------------------------------------------------------------------------------------

addrs = ["0.0.0.0", "10.1.2.3", "100.64.0.1", "100.127.255.255", "100.128.0.0", "127.0.0.1", "169.254.169.254",
         "172.16.0.1", "172.31.255.255", "172.32.0.1", "192.0.0.1", "192.0.0.8", "192.0.0.9", "192.0.0.10",
         "192.0.0.11", "192.0.0.170", "192.0.0.171", "192.0.0.172", "192.0.2.1", "198.51.100.1", "203.0.113.1",
         "192.88.99.1", "192.168.1.1", "198.18.0.1", "198.19.255.255", "198.20.0.0", "224.0.0.1",
         "239.255.255.250", "240.0.0.1", "255.255.255.254", "255.255.255.255", "8.8.8.8", "::", "::1", "::2",
         "::ffff:127.0.0.1", "::ffff:8.8.8.8", "::ffff:100.64.0.1", "64:ff9b::1", "64:ff9b:1::1", "100::1",
         "100:0:0:1::1", "2001::1", "2001:1::1", "2001:1::2", "2001:1::3", "2001:2::1", "2001:3::1", "2001:4:112::1",
         "2001:4:113::1", "2001:10::1", "2001:20::1", "2001:2f::1", "2001:30::1", "2001:3f::1", "2001:40::1",
         "2001:db8::1", "2002::1", "3fff::1", "3fff:fff::1", "3fff:1000::1", "fc00::1", "fd00::1", "fe80::1",
         "febf::1", "fec0::1", "ff02::1", "2606:4700::1111", "2a00:1450::1", "::127.0.0.1", "::8.8.8.8"]
arng = random.Random(3)
for _ in range(1500):
    addrs.append(str(ipaddress.IPv4Address(arng.getrandbits(32))))
for _ in range(500):
    prefix = arng.choice([0x2001_0000, 0x2002_0000, 0x0064_FF9B, 0xFC00_0000, 0xFE80_0000, 0x3FFF_0000, 0x0000_0000, 0x2606_4700])
    addrs.append(str(ipaddress.IPv6Address((prefix << 96) | arng.getrandbits(96 + arng.choice([0, 0, 16])) % (1 << 96))))
ssrf_rows = []
for a in addrs:
    ip = ipaddress.ip_address(a)
    if ip.version == 6 and ip.ipv4_mapped is not None:
        ip = ip.ipv4_mapped
    ssrf_rows.append({"addr": a, "global": ip.is_global})
dump("ssrf-golden.json", ssrf_rows)

# build_links_section on extracted pages (preferred-first order with labels)
links_rows = []
for body, base, source in [
    ("<a href='https://jobs.lever.co/s/1'>Lever one</a><a href='/about'>About</a><a href='/careers/2'>Career two</a>"
     "<a href='https://www.studio.example.com/x?job=1'>q</a>", BASE, "https://studio.example.com/careers"),
    ("<a href='/a'>A</a><a href='https://other.com/'>O</a>", "https://www.x.com/", "https://x.com/"),
]:
    p = _extract_page(body.encode(), "text/html", "utf-8", base)
    links_rows.append({"body": body, "final_url": base, "source_url": source,
                       "section": build_links_section(p.links, source, p.link_labels)})
dump("links-golden.json", links_rows)
