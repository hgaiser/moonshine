#!/usr/bin/env python3
"""Build the website into a folder: the files of this folder, and the tips page from ../TIPS.md.

Usage: python3 site/build.py <output folder>        (needs markdown-it-py)
"""
import re
import shutil
import sys
from html import escape
from pathlib import Path

from markdown_it import MarkdownIt

SITE = Path(__file__).resolve().parent
REPO = SITE.parent
BLOB = "https://github.com/hgaiser/moonshine/blob/main/"
SOURCES = {"build.py", "tips.template.html"}

md = MarkdownIt("commonmark", {"html": False}).enable("table")


def slug(title):
    """The anchor that GitHub gives a heading, so that links work in both places."""
    return re.sub(r"[^\w\- ]", "", title.replace("`", "").lower()).replace(" ", "-")


def render(text):
    html = md.render(text)
    html = re.sub(r'href="(?!https?:|#)([^"]+)"', lambda m: f'href="{BLOB}{m[1]}"', html)
    return html.replace("<table>", '<div class="scroll"><table>').replace("</table>", "</table></div>")


def split(text, level):
    """The parts of a text under each heading of a level, without looking in code blocks."""
    parts, fence = [("", [])], False
    for line in text.splitlines():
        if line.lstrip().startswith("```"):
            fence = not fence
        if not fence and line.startswith("#" * level + " "):
            parts.append((line[level + 1:].strip(), []))
        else:
            parts[-1][1].append(line)
    return [(title, "\n".join(lines)) for title, lines in parts]


def tip(title, text):
    parts = split(text, 4)
    body = render(parts[0][1])
    for name, part in parts[1:]:
        if name == "Details":
            body += f"<details><summary>Details</summary>{render(part)}</details>"
        else:
            body += ("" if name == "How to" else f"<h4>{escape(name)}</h4>") + render(part)
    anchor = slug(title)
    return f'<article id="{anchor}"><h3><a href="#{anchor}">{md.renderInline(title)}</a></h3>{body}</article>'


def main(out):
    out.mkdir(parents=True, exist_ok=True)
    for file in SITE.iterdir():
        if file.is_file() and file.name not in SOURCES:
            shutil.copy(file, out)

    index, tips, anchors = "", "", set()
    for group, text in split((REPO / "TIPS.md").read_text(), 2)[1:]:
        if group == "Table of Contents":
            continue
        items = split(text, 3)[1:]
        links = "".join(f'<li><a href="#{slug(t)}">{md.renderInline(t)}</a></li>' for t, _ in items)
        index += f"<h2>{escape(group)}</h2><ul>{links}</ul>"
        tips += f'<section id="{slug(group)}"><h2>{escape(group)}</h2>{"".join(tip(*i) for i in items)}</section>'
        anchors |= {slug(group)} | {slug(t) for t, _ in items}

    pages = {file: (out / file).read_text() for file in ("index.html",)}
    page = (SITE / "tips.template.html").read_text().replace("{{index}}", index).replace("{{tips}}", tips)
    (out / "tips.html").write_text(page)

    linked = set(re.findall(r'href="#([^"]+)"', tips)) | set(re.findall(r'href="tips\.html#([^"]+)"', pages["index.html"]))
    if missing := linked - anchors:
        sys.exit(f"links to tips that do not exist: {sorted(missing)}")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
