#!/usr/bin/env python3
"""macOS: run fixed retrieval tasks on local technical manuals converted with textutil.

Only repository documentation at the given Git revision and the local Rust book
are read. Do not add the converted books or their indexes to the repository.
"""
import argparse
from html.parser import HTMLParser
import json
from pathlib import Path
import subprocess
import sys
import tempfile

# Freeze the queries and targets before building or searching the index.
PROJECT = {
    "ARCHITECTURE": "模块映射",
    "COMMERCIALIZATION": "订阅 收款",
    "CROSS-PLATFORM": "内存 枚举",
    "DESKTOP-CI": "便携包 自动检查",
    "HARDLINKS": "硬链接 ATTRIBUTE_LIST",
    "MEMORY": "快照兼容 内存优化",
    "MMAP-DEFAULT": "mmap 可观测性 回退",
    "MMAP-RELIABILITY": "mmap 可靠性 复核",
    "PHASE1": "索引 不能每次重建",
    "PHASE2": "停机追赶 子树",
    "PHASE3": "纯过滤器 倒排索引",
    "PHASE4": "宽查询 位图 字节",
    "PHASE5": "第二个引擎 正文",
    "PHASE6": "常驻索引 协议",
    "PHASE7": "桌面窗口 GPUI 五个坑",
    "PHASE8": "全局热键 编译器",
    "PHASE9": "工具链 gpui-kit",
    "PHASE10": "单实例 交接 flock",
    "PHASE11": "右键菜单 每卷",
    "RELEASE-PACKAGING": "预发布包 卸载",
}
BOOK = {
    "ch01-03": "cargo build release",
    "ch02-00": "guess secret number",
    "ch03-01": "shadowing mutable",
    "ch03-05": "loop labels",
    "ch04-02": "dangling references",
    "ch05-02": "rectangle area",
    "ch06-02": "match coin quarter",
    "ch07-04": "use glob operator",
    "ch08-03": "hash maps scores",
    "ch09-01": "panic backtrace",
    "ch10-03": "lifetime annotations longest",
    "ch11-02": "running tests parallel",
    "ch12-05": "environment variables case",
    "ch13-02": "iterator adaptors",
    "ch14-03": "cargo workspaces",
    "ch15-06": "reference cycles weak",
    "ch16-02": "message passing channels",
    "ch18-02": "trait objects draw",
    "ch20-01": "unsafe raw pointers",
    "ch21-03": "graceful shutdown workers",
}


class Chapter(HTMLParser):
    def __init__(self):
        super().__init__()
        self.inside = False
        self.parts = []

    def handle_starttag(self, tag, attrs):
        if tag == "main":
            self.inside = True

    def handle_endtag(self, tag):
        if tag == "main":
            self.inside = False
        elif self.inside and tag in {"p", "li", "pre", "h1", "h2", "h3"}:
            self.parts.append("\n")

    def handle_data(self, text):
        if self.inside:
            self.parts.append(text)


def prepare(root, revision):
    book = Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip())
    book = book / "share/doc/rust/html/book"
    if not book.is_dir():
        raise RuntimeError("the pinned toolchain needs the local rust-docs component")
    docs = root / "corpus"
    docs.mkdir()
    files = subprocess.check_output(["git", "ls-tree", "-r", "--name-only", revision, "docs/"],
                                     text=True).splitlines()
    for path in files:
        if path.endswith(".md"):
            (docs / Path(path).with_suffix(".txt").name).write_bytes(
                subprocess.check_output(["git", "show", f"{revision}:{path}"]))
    for path in sorted(book.glob("ch*.html")):
        chapter = Chapter()
        chapter.feed(path.read_text(encoding="utf-8"))
        text = "".join(chapter.parts).strip()
        if text:  # Skip compatibility redirects.
            (docs / (path.stem[:7] + ".txt")).write_text(text, encoding="utf-8")
    sources = sorted(docs.glob("*.txt"))
    subprocess.run(["textutil", "-convert", "docx", "-format", "txt", "-inputencoding", "UTF-8",
                    *map(str, sources)], check=True)
    tasks = [{"query": query, "path": name + ".docx"} for name, query in [*PROJECT.items(), *BOOK.items()]]
    labels = root / "tasks.json"
    labels.write_text(json.dumps(tasks), encoding="utf-8")
    return docs, labels


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--revision", default="298d89209d9e4686a6838d538d5a895fbbb6da3a")
    parser.add_argument("--cli", type=Path, default=Path("target/release/fastfind"))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="ff-manuals-") as directory:
        corpus, labels = prepare(Path(directory), args.revision)
        print(f"{len(list(corpus.glob('*.docx')))} converted manuals, "
              f"{len(PROJECT)} Chinese and {len(BOOK)} English queries", flush=True)
        script = Path(__file__).with_name("verify-documents.py")
        return subprocess.call([sys.executable, str(script), "--cli", str(args.cli),
                                "--corpus", str(corpus), "--labels", str(labels)])


if __name__ == "__main__":
    sys.exit(main())
