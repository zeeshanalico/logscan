"""Build the logscan website into a folder of static files.

    pip install -r site/requirements.txt
    python site/build.py                     # writes site/dist
    python site/build.py --explicit-index    # links work when opened straight from disk

Guide pages come from docs/guide/**/*.md, so the guide has one source. README.md or index.md is the
guide's front page. Optional front matter keys: title, description, order.
"""

import argparse
import html
import json
import os
import re
import shutil
from dataclasses import dataclass
from pathlib import Path, PurePosixPath

from markdown_it import MarkdownIt

SITE = Path(__file__).resolve().parent
REPO = SITE.parent
GUIDE = "docs/guide"
BASE_URL = "https://zeeshanalico.github.io/logscan/"
REPO_URL = "https://github.com/zeeshanalico/logscan"
INDEX_NAMES = ("README.md", "index.md")


@dataclass
class Page:
    path: str  # "" for the home page, otherwise "setup/" or "guide/options/"
    title: str
    description: str
    body: str = ""
    kind: str = "doc"
    source: str = ""  # path in the repository, for Markdown pages
    order: float = float("inf")
    text: str = ""  # Markdown without front matter


def front_matter(text):
    match = re.match(r"---\n(.*?)\n---\n", text, re.S)
    if not match:
        return {}, text
    pairs = (line.split(":", 1) for line in match[1].splitlines() if ":" in line)
    return {k.strip(): v.strip().strip("\"'") for k, v in pairs}, text[match.end() :]


def inline_text(token):
    parts = (" " if t.type == "softbreak" else t.content for t in token.children or [])
    return "".join(parts).strip()


def shorten(text, limit=160):
    if len(text) <= limit:
        return text
    return text[: limit - 1].rsplit(" ", 1)[0].rstrip(",.;:") + "…"


def slugify(text, seen):
    """Heading ids the way GitHub makes them, so in-page links work in both places."""
    slug = re.sub(r"[^\w\- ]", "", text.lower()).replace(" ", "-")
    count = seen.get(slug, 0)
    seen[slug] = count + 1
    return f"{slug}-{count}" if count else slug


def page_path(source):
    rel = PurePosixPath(source).relative_to(GUIDE)
    folder = rel.parent if rel.name in INDEX_NAMES else rel.with_suffix("")
    return "guide/" if str(folder) == "." else f"guide/{folder}/"


def load_markdown(source, path):
    md = MarkdownIt("commonmark").enable(["table", "strikethrough"])
    meta, text = front_matter((REPO / source).read_text(encoding="utf-8"))
    tokens = md.parse(text)
    after = {t.type: tokens[i + 1] for i, t in reversed(list(enumerate(tokens))) if t.nesting == 1}
    if "heading_open" not in after or "paragraph_open" not in after:
        raise SystemExit(f"{source}: needs a heading and a first paragraph")
    return Page(
        path=path,
        title=meta.get("title") or inline_text(after["heading_open"]),
        description=shorten(meta.get("description") or inline_text(after["paragraph_open"])),
        source=source,
        order=float(meta.get("order", "inf")),
        text=text,
    )


def load_guide():
    sources = sorted(p.relative_to(REPO).as_posix() for p in (REPO / GUIDE).rglob("*.md"))
    pages = [load_markdown(s, page_path(s)) for s in sources]
    if not pages:
        return []
    if not any(p.path == "guide/" for p in pages):
        raise SystemExit(f"{GUIDE} needs a README.md or index.md for its front page")
    front = next(p for p in pages if p.path == "guide/")

    def position(page):
        name = PurePosixPath(page.source).relative_to(GUIDE).as_posix()
        found = front.text.find(f"({name}")
        found = found if found >= 0 else front.text.find(f"(./{name}")
        return found if found >= 0 else len(front.text)

    return sorted(pages, key=lambda p: (p is not front, p.order, position(p), p.path))


class Builder:
    def __init__(self, out, explicit_index):
        self.out = out
        self.index = "index.html" if explicit_index else ""
        self.guide = load_guide()
        self.sources = {p.source: p.path for p in self.guide}
        self.layout = (SITE / "layout.html").read_text(encoding="utf-8")

    def href(self, here, target):
        """Relative link between two site pages, so the site works under any prefix."""
        rel = os.path.relpath("/" + target, "/" + here)
        return ("./" if rel == "." else rel + "/") + self.index

    def rewrite(self, page, url):
        """Turn a link that works on GitHub into one that works on the site."""
        if re.match(r"[a-z][a-z0-9+.-]*:|//|#", url, re.I):
            return url
        target, _, fragment = url.partition("#")
        fragment = f"#{fragment}" if fragment else ""
        folder = PurePosixPath(page.source).parent.as_posix()
        repo_path = os.path.normpath(os.path.join(folder, target))
        if repo_path in (GUIDE, "."):
            repo_path = {p.path: p.source for p in self.guide}.get("guide/", repo_path)
        if repo_path in self.sources:
            return self.href(page.path, self.sources[repo_path]) + fragment
        file = REPO / repo_path
        if repo_path.startswith("..") or not file.exists():
            raise SystemExit(f"{page.source}: broken link {url}")
        if repo_path.startswith(GUIDE + "/") and file.is_file():
            copy = self.out / "guide" / file.relative_to(REPO / GUIDE)
            copy.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(file, copy)
            return os.path.relpath(copy, self.out / page.path)
        view = "tree" if file.is_dir() else "blob"
        return f"{REPO_URL}/{view}/main/{repo_path}{fragment}"

    def render_markdown(self, page):
        md = MarkdownIt("commonmark").enable(["table", "strikethrough"])
        tokens = md.parse(page.text)
        seen = {}
        for i, token in enumerate(tokens):
            if token.type == "heading_open":
                token.attrSet("id", slugify(inline_text(tokens[i + 1]), seen))
            for child in token.children or []:
                for attr in ("href", "src"):
                    if child.attrGet(attr):
                        child.attrSet(attr, self.rewrite(page, child.attrGet(attr)))
        body = md.renderer.render(tokens, md.options, {})
        body = body.replace("<table>", '<div class="scroll"><table>')
        body = body.replace("</table>", "</table></div>")
        # GitHub's "> [!NOTE]" callouts.
        return re.sub(
            r"<blockquote>\n<p>\[!(\w+)\]\s*",
            lambda m: f"<blockquote>\n<p><strong>{m[1].capitalize()}.</strong> ",
            body,
        )

    def doc_body(self, page):
        """Page body with the list of guide pages beside it and a link to the next one."""
        article = f"<article>{self.render_markdown(page)}"
        if page not in self.guide:
            return f'<main class="doc">{article}</article></main>'
        links = "".join(
            f'<li><a href="{self.href(page.path, p.path)}"'
            f'{" aria-current=page" if p is page else ""}>{html.escape(p.title)}</a></li>'
            for p in self.guide
        )
        following = self.guide[self.guide.index(page) + 1 :][:1]
        if re.search(r"^Next: .*\s*\Z", page.text, re.M):  # the page has its own link
            following = []
        for p in following:
            article += (
                f'<p class="next">Next: <a href="{self.href(page.path, p.path)}">'
                f"{html.escape(p.title)}</a></p>"
            )
        nav = f'<nav class="side" aria-label="Guide"><ul>{links}</ul></nav>'
        return f'<main class="doc with-side">{nav}{article}</article></main>'

    def write(self, page, filename="index.html", root=None):
        root = root or os.path.relpath("/", "/" + page.path) + "/"
        nav = [("setup/", "Setup")] + ([("guide/", "Guide")] if self.guide else [])
        title = page.title if "logscan" in page.title.lower() else f"{page.title} | logscan"
        values = {
            "nav": "".join(
                f'<a href="{root}{path}{self.index}"'
                f'{" aria-current=page" if page.path.startswith(path) else ""}>{name}</a>'
                for path, name in nav
            ),
            "title": html.escape(title),
            "description": html.escape(page.description),
            "canonical": BASE_URL + page.path,
            "robots": "noindex" if page.kind == "404" else "index,follow,max-image-preview:large",
            "structured": self.structured_data(page),
            "kind": page.kind,
            "home": root + self.index,
            "root": root,
            "index": self.index,
            "base_url": BASE_URL,
            "repo": REPO_URL,
        }

        def fill(text):
            return re.sub(r"\{\{(\w+)\}\}", lambda m: values.get(m[1], m[0]), text)

        # Only our own templates have placeholders. Markdown may show "{{...}}" as an example.
        body = fill(page.body) if page.body else self.doc_body(page)
        text = fill(self.layout).replace("{{body}}", body)
        file = self.out / page.path / filename
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(text, encoding="utf-8")

    def structured_data(self, page):
        if page.kind == "404":
            return ""
        if page.kind == "home":
            data = {
                "@type": "SoftwareApplication",
                "name": "logscan",
                "applicationCategory": "DeveloperApplication",
                "softwareVersion": version(),
                "license": "https://opensource.org/license/mit",
                "offers": {"@type": "Offer", "price": "0", "priceCurrency": "USD"},
                "sameAs": [REPO_URL, "https://crates.io/crates/logscan-cli"],
            }
        else:
            data = {
                "@type": "TechArticle",
                "headline": page.title,
                "isPartOf": {"@type": "WebSite", "name": "logscan", "url": BASE_URL},
            }
        data = {
            "@context": "https://schema.org",
            **data,
            "description": page.description,
            "url": BASE_URL + page.path,
        }
        text = json.dumps(data, ensure_ascii=False).replace("<", "\\u003c")
        return f'<script type="application/ld+json">{text}</script>'

    def build(self):
        shutil.rmtree(self.out, ignore_errors=True)
        shutil.copytree(SITE / "static", self.out)
        home = Page(
            path="",
            title="logscan: analyze large log files from the terminal or an AI agent",
            description="Free command line tool and MCP server that summarizes huge log files: rare "
            "errors, crashes, what changed since a deploy, and one request across files.",
            body=(SITE / "pages/index.html").read_text(encoding="utf-8"),
            kind="home",
        )
        pages = [home, load_markdown("site/pages/setup.md", "setup/"), *self.guide]
        for page in pages:
            self.write(page)
        missing = Page("", "Page not found", "This page does not exist.", kind="404")
        missing.body = (
            '<main class="doc"><article><h1>Page not found</h1>'
            '<p>Start again from the <a href="{{home}}">logscan home page</a>.</p></article></main>'
        )
        # GitHub Pages serves 404.html at any depth, so its links must be absolute.
        self.write(missing, "404.html", root=BASE_URL)

        urls = "".join(f"<url><loc>{BASE_URL}{p.path}</loc></url>\n" for p in pages)
        (self.out / "sitemap.xml").write_text(
            '<?xml version="1.0" encoding="UTF-8"?>\n'
            f'<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n{urls}</urlset>\n',
            encoding="utf-8",
        )
        links = "".join(f"- [{p.title}]({BASE_URL}{p.path}): {p.description}\n" for p in pages[1:])
        (self.out / "llms.txt").write_text(
            f"# logscan\n\n> {home.description}\n\n"
            "Install the command with `cargo install logscan-cli` and the MCP server with "
            f"`cargo install logscan-mcp`.\n\n## Docs\n\n{links}"
            f"- [Source code]({REPO_URL}): README, design notes and benchmarks\n",
            encoding="utf-8",
        )
        return len(pages)


def version():
    cargo = (REPO / "Cargo.toml").read_text(encoding="utf-8")
    return re.search(r'^version = "([^"]+)"', cargo, re.M)[1]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="Build the logscan website")
    parser.add_argument("--out", type=Path, default=SITE / "dist")
    parser.add_argument("--explicit-index", action="store_true", help="link to index.html files")
    args = parser.parse_args()
    out = args.out.resolve()
    print(f"built {Builder(out, args.explicit_index).build()} pages in {out}")
