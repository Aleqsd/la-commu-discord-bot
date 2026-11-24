#!/usr/bin/env python3
"""Gate 5.7.3: real-page parity between the Python bot and the Rust extractor.

Two steps, both run with the reference interpreter (CPython 3.13.2, bs4 4.13.5, httpx) and the
Python bot exported from the `python-final` tag:

    download  Fetches each URL once with httpx and the bot's User-Agent, with the redirect,
              content-type and size rules of `bot.scraping._download_page`, and saves the body and
              its metadata (final URL, status, Content-Type, charset) in the pages directory.
              `--user-agent` replaces the bot's User-Agent for a host that refuses it (the
              comparison still runs both extractors on the same bytes); the metadata and the
              report then name the User-Agent used.
    compare   Runs Python's `_extract_page` and the native `extract-cli batch` on the same bytes and
              compares the text (Python's text cut at 30,000 code points, as the prompt does), the
              links, the labels and the links section. It also reports every extractor cap hit,
              and the links that change when the base is the WHATWG serialization of the final URL
              (what a Worker's `Response.url` gives).

usage:
    python tools/compare_extract.py download --python-final DIR [--pages DIR] [--user-agent UA]
                                             URLS.txt
    python tools/compare_extract.py compare --python-final DIR [--pages DIR] [--cli PATH]
                                            [--report FILE]

The pages directory defaults to `migration/pages` (gitignored); pages are never committed.
`compare` exits with 1 when a page differs or hits a cap.
"""

from __future__ import annotations

import argparse
import asyncio
import contextlib
import json
import subprocess
import sys
import types
from pathlib import Path
from urllib.parse import urlsplit

ROOT = Path(__file__).resolve().parent.parent
TEXT_CAP = 30_000
MAX_SCRAPE_BYTES = 3_000_000
TIMEOUT = 30.0


def load_bot(python_final: Path) -> types.SimpleNamespace:
    """Imports the Python bot's extraction code without its runtime dependencies."""
    # bot.config reads .env through python-dotenv; openai_client imports the OpenAI SDK. Neither is
    # used by the functions compared here.
    sys.modules["dotenv"] = types.SimpleNamespace(load_dotenv=lambda *a, **k: False)
    openai_stub = types.ModuleType("openai")
    openai_stub.__getattr__ = lambda name: type(name, (Exception,), {})
    sys.modules["openai"] = openai_stub
    sys.path.insert(0, str(python_final))
    from bot import scraping  # noqa: PLC0415
    from bot.openai_client import build_links_section  # noqa: PLC0415

    return types.SimpleNamespace(scraping=scraping, build_links_section=build_links_section)


# ---- download ---------------------------------------------------------------------------------


async def download_one(
    bot: types.SimpleNamespace, url: str, user_agent: str
) -> tuple[bytes, dict]:
    """`_download_page`, also keeping the status and the raw Content-Type header."""
    import httpx  # noqa: PLC0415

    s = bot.scraping
    meta: dict = {"url": url}
    current = httpx.URL(url)
    headers = {"User-Agent": user_agent}
    async with httpx.AsyncClient(follow_redirects=False, timeout=TIMEOUT, headers=headers) as client:
        for _ in range(s.MAX_REDIRECTS + 1):
            await s.ensure_public_url(current)
            async with client.stream("GET", current) as response:
                s.ensure_public_peer(response)
                if response.is_redirect:
                    current = current.join(response.headers["location"])
                    continue
                meta["status"] = response.status_code
                response.raise_for_status()
                content_type = response.headers.get("content-type")
                media_type = s._media_type(content_type)
                meta["content_type"] = content_type
                if media_type not in s.ALLOWED_PAGE_CONTENT_TYPES:
                    raise s.FetchError(f"unsupported content type '{media_type or 'missing'}'")
                body = bytearray()
                async with contextlib.aclosing(response.aiter_bytes()) as chunks:
                    async for chunk in chunks:
                        body.extend(chunk)
                        if len(body) >= MAX_SCRAPE_BYTES:
                            del body[MAX_SCRAPE_BYTES:]
                            meta["truncated"] = True
                            break
                meta.update(
                    media_type=media_type,
                    encoding=response.charset_encoding or "utf-8",
                    final_url=str(current),
                    bytes=len(body),
                )
                return bytes(body), meta
    raise s.FetchError(f"more than {s.MAX_REDIRECTS} redirects")


def cmd_download(args: argparse.Namespace) -> int:
    bot = load_bot(args.python_final)
    pages: Path = args.pages
    pages.mkdir(parents=True, exist_ok=True)
    urls = [u.strip() for u in args.urls.read_text(encoding="utf-8").splitlines() if u.strip()]
    user_agent = args.user_agent or bot.scraping.USER_AGENT
    # Only a User-Agent other than the bot's is recorded (the report flags those pages).
    other_ua = {"user_agent": user_agent} if user_agent != bot.scraping.USER_AGENT else {}
    # Pages already in the directory are kept: new ones are numbered after them.
    first = 1 + max((int(p.stem) for p in pages.glob("*.json") if p.stem.isdigit()), default=0)
    for n, url in enumerate(urls, first):
        stem = pages / f"{n:02d}"
        try:
            body, meta = asyncio.run(
                asyncio.wait_for(download_one(bot, url, user_agent), TIMEOUT)
            )
            meta.update(other_ua)
            stem.with_suffix(".body").write_bytes(body)
            print(f"{n:02d} {meta['bytes']:>8} bytes  {url}")
        except Exception as exc:  # noqa: BLE001 - every failure is recorded, then the next URL
            first_line = (str(exc).splitlines() or [""])[0]
            meta = {"url": url, "error": f"{type(exc).__name__}: {first_line}", **other_ua}
            print(f"{n:02d} failed: {meta['error']}  {url}")
        stem.with_suffix(".json").write_text(json.dumps(meta, indent=2), encoding="utf-8")
    return 0


# ---- compare ----------------------------------------------------------------------------------


def run_cli(cli: Path, items: list[dict]) -> list[dict]:
    manifest = ROOT / "target" / "compare-extract-manifest.json"
    manifest.parent.mkdir(parents=True, exist_ok=True)
    manifest.write_text(json.dumps(items), encoding="utf-8")
    out = subprocess.run([str(cli), "batch", str(manifest)], capture_output=True, check=True)
    return json.loads(out.stdout.decode("utf-8"))


def first_text_difference(a: str, b: str) -> str:
    al, bl = a.split("\n"), b.split("\n")
    for i, (x, y) in enumerate(zip(al, bl)):
        if x != y:
            return f"line {i + 1}: python {x[:120]!r} / rust {y[:120]!r}"
    return f"python has {len(al)} lines, rust {len(bl)}"


def first_list_difference(a: list, b: list) -> str:
    for i, (x, y) in enumerate(zip(a, b)):
        if x != y:
            return f"#{i}: python {x!r} / rust {y!r}"
    return f"python has {len(a)}, rust {len(b)}"


def site_of(url: str) -> str:
    parts = urlsplit(url)
    host = parts.netloc.removeprefix("www.")
    path = parts.path if len(parts.path) <= 28 else parts.path[:25] + "..."
    return host + path


def cmd_compare(args: argparse.Namespace) -> int:
    bot = load_bot(args.python_final)
    pages: Path = args.pages
    metas = []
    for meta_path in sorted(pages.glob("*.json")):
        meta = json.loads(meta_path.read_text(encoding="utf-8"))
        meta["stem"] = meta_path.with_suffix("")
        metas.append(meta)
    ok_pages = [m for m in metas if "error" not in m]
    items = []
    for m in ok_pages:
        item = {
            "body": str(m["stem"].with_suffix(".body")),
            "final_url": m["final_url"],
            "media_type": m["media_type"],
            "charset": m["encoding"],
            "source_url": m["url"],
        }
        items.append(item)
        items.append({**item, "whatwg_base": True})
    results = run_cli(args.cli, items) if items else []

    rows, details, failed = [], [], False
    for i, m in enumerate(ok_pages):
        rs, rs_whatwg = results[2 * i], results[2 * i + 1]
        body = m["stem"].with_suffix(".body").read_bytes()
        py = bot.scraping._extract_page(body, m["media_type"], m["encoding"], m["final_url"])
        py_text = py.text[:TEXT_CAP]
        py_links = list(py.links)
        py_section = bot.build_links_section(py.links, m["url"], py.link_labels)
        text_ok = rs["text"] == py_text
        links_ok = rs["links"] == py_links
        labels_ok = rs["labels"] == py.link_labels
        section_ok = rs["links_section"] == py_section
        caps = [
            name
            for name, hit in [
                (f"stop:{rs['stop']}", rs["stop"] is not None),
                ("links", rs["links_capped"]),
                ("preferred", rs["preferred_skipped"]),
                ("hrefs", rs["hrefs_capped"]),
            ]
            if hit
        ]
        whatwg_diff = sum(1 for a, b in zip(rs_whatwg["links"], rs["links"]) if a != b) + abs(
            len(rs_whatwg["links"]) - len(rs["links"])
        )
        page_ok = text_ok and links_ok and labels_ok and section_ok and not caps
        failed |= not page_ok
        mark = lambda ok: "ok" if ok else "DIFF"  # noqa: E731
        name = m["stem"].name + ("*" if "user_agent" in m else "")
        rows.append(
            f"| {name} | {site_of(m['url'])} | {m['bytes']} | {rs['codec']} "
            f"| {mark(text_ok)} ({len(py_text)}{', cut' if len(py.text) > TEXT_CAP else ''}) "
            f"| {mark(links_ok)} ({len(py_links)}/{len(rs['links'])}) "
            f"| {mark(labels_ok)} ({len(py.link_labels)}) | {mark(section_ok)} "
            f"| {', '.join(caps) or 'none'} | {whatwg_diff or '='} |"
        )
        if not text_ok:
            details.append(f"{name} text: {first_text_difference(py_text, rs['text'])}")
        if not links_ok:
            details.append(f"{name} links: {first_list_difference(py_links, rs['links'])}")
        if not labels_ok:
            keys = sorted(set(py.link_labels) | set(rs["labels"]))
            diff = [k for k in keys if py.link_labels.get(k) != rs["labels"].get(k)]
            details.append(
                f"{name} labels: {len(diff)} differ, first {diff[0]!r}: python "
                f"{py.link_labels.get(diff[0])!r} / rust {rs['labels'].get(diff[0])!r}"
            )
        if not section_ok:
            details.append(
                f"{name} links section: "
                f"{first_text_difference(py_section, rs['links_section'])}"
            )
        if whatwg_diff:
            pairs = [(a, b) for a, b in zip(rs["links"], rs_whatwg["links"]) if a != b][:2]
            details.append(f"{name} WHATWG final URL changes {whatwg_diff} link(s), e.g. {pairs}")

    lines = [
        "| page | site | bytes | codec | text (chars) | links (py/rs) | labels | section "
        "| cap hits | WHATWG base |",
        "|---|---|---|---|---|---|---|---|---|---|",
        *rows,
    ]
    other_ua = [m for m in ok_pages if "user_agent" in m]
    if other_ua:
        lines.append("")
        lines.append(
            "\\* Downloaded with another User-Agent because the host refuses the bot's "
            "(both extractors still read the same bytes):"
        )
        lines += [f"- {m['stem'].name} {m['url']}: {m['user_agent']}" for m in other_ua]
    skipped = [m for m in metas if "error" in m]
    if skipped:
        lines.append("")
        lines.append("Not compared (download failed; with the bot's User-Agent unless named):")
        lines += [
            f"- {m['stem'].name} {m['url']}: {m['error']}"
            + (f" (User-Agent {m['user_agent']})" if "user_agent" in m else "")
            for m in skipped
        ]
    if details:
        lines.append("")
        lines.append("Differences:")
        lines += [f"- {d}" for d in details]
    lines.append("")
    lines.append(
        f"{len(ok_pages)} pages compared, "
        f"{sum(1 for r in rows if 'DIFF' not in r and '| none |' in r)} identical with no cap hit."
    )
    report = "\n".join(lines)
    print(report)
    if args.report:
        args.report.write_text(report + "\n", encoding="utf-8")
    return 1 if failed else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    sub = parser.add_subparsers(dest="cmd", required=True)
    for name in ("download", "compare"):
        p = sub.add_parser(name)
        p.add_argument("--python-final", type=Path, required=True, help="export of python-final")
        p.add_argument("--pages", type=Path, default=ROOT / "migration" / "pages")
    sub.choices["download"].add_argument("urls", type=Path, help="one URL per line")
    sub.choices["download"].add_argument(
        "--user-agent", help="instead of the bot's User-Agent, for hosts that refuse it"
    )
    exe = "extract-cli.exe" if sys.platform == "win32" else "extract-cli"
    sub.choices["compare"].add_argument("--cli", type=Path, default=ROOT / "target" / "release" / exe)
    sub.choices["compare"].add_argument("--report", type=Path)
    args = parser.parse_args()
    return cmd_download(args) if args.cmd == "download" else cmd_compare(args)


if __name__ == "__main__":
    sys.exit(main())
