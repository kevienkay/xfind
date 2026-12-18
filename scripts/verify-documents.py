#!/usr/bin/env python3
"""Exercise the local document-search lifecycle with synthetic PDF/DOCX fixtures."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from xml.sax.saxutils import escape
from zipfile import ZIP_DEFLATED, ZipFile

WORD_NS = "http://schemas.openxmlformats.org/wordprocessingml/2006/main"


def write_docx(path, paragraphs):
    body = "".join(f"<w:p><w:r><w:t>{escape(text)}</w:t></w:r></w:p>" for text in paragraphs)
    xml = f'<w:document xmlns:w="{WORD_NS}"><w:body>{body}</w:body></w:document>'
    with ZipFile(path, "w", ZIP_DEFLATED) as archive:
        archive.writestr("word/document.xml", xml)


def write_pdf(path, pages):
    """Build a PDF with one Helvetica text operation per page."""
    children = " ".join(f"{4 + i * 2} 0 R" for i in range(len(pages)))
    objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        f"<< /Type /Pages /Kids [{children}] /Count {len(pages)} >>".encode(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    ]
    for i, message in enumerate(pages):
        objects.append(
            f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] "
            f"/Resources << /Font << /F1 3 0 R >> >> /Contents {5 + i * 2} 0 R >>".encode()
        )
        data = f"BT /F1 12 Tf 30 730 Td ({message}) Tj ET\n".encode("ascii")
        objects.append(f"<< /Length {len(data)} >>\nstream\n".encode() + data + b"endstream")
    pdf = bytearray(b"%PDF-1.4\n")
    offsets = []
    for i, obj in enumerate(objects, 1):
        offsets.append(len(pdf))
        pdf.extend(f"{i} 0 obj\n".encode() + obj + b"\nendobj\n")
    start = len(pdf)
    pdf.extend(f"xref\n0 {len(objects) + 1}\n0000000000 65535 f \n".encode())
    for offset in offsets:
        pdf.extend(f"{offset:010} 00000 n \n".encode())
    pdf.extend(f"trailer\n<< /Root 1 0 R /Size {len(objects) + 1} >>\nstartxref\n{start}\n%%EOF\n".encode())
    path.write_bytes(pdf)


def verify(cli, root, quality=False):
    db = root / "private index"
    docs = root / "Project 文档"
    docs.mkdir()
    outside = root / "outside"
    outside.mkdir()
    (docs / "broken.docx").write_bytes(b"invalid zip")
    (docs / "oversize.docx").touch()
    with (docs / "oversize.docx").open("r+b") as file:
        file.truncate(21 << 20)
    write_docx(outside / "private.docx", ["Outside confidential income"])
    if sys.platform != "win32":
        (docs / "shortcut.docx").symlink_to(outside / "private.docx")
        (docs / "linked folder").symlink_to(outside, target_is_directory=True)
    contract = docs / "工程合同.docx"
    write_docx(contract, ["第 1 段", "验收后 30 天付款。 & income"])
    write_pdf(docs / "agreement.pdf", ["Unrelated cover", "Settlement invoice income"])
    write_pdf(docs / "blank.pdf", [""])
    empty = docs / "empty.docx"
    write_docx(empty, [""])
    if os.name != "nt":
        os.utime(empty, (-1, -1))
    filtered = docs / "Excluded"
    filtered.mkdir()
    write_docx(filtered / "excluded.docx", ["Confidential income"])

    def invoke(*args):
        env = os.environ.copy()
        env.pop("FASTFIND_CONFIG", None)
        proc = subprocess.run(
            [str(cli), *args, "--db", str(db)],
            capture_output=True,
            timeout=60,
            env=env,
        )
        if proc.returncode:
            raise RuntimeError(f"{args}: {proc.stderr.decode('utf-8', 'replace')}")
        return json.loads(proc.stdout) if args[0] in ("documents", "search") and proc.stdout else None

    def run(*args):
        return invoke("documents", *args)

    assert run("search", "income")["hits"] == []
    assert not (db / "documents-v1").exists()
    invoke("config", "exclude", str(filtered))
    run("add", str(docs))
    run("refresh")
    summary = run("status")["outcomes"]
    assert summary["Invalid document"] == 1 and summary["Size limit"] == 1, summary
    assert summary["No text layer"] >= 1, summary
    assert run("search", "confidential")["hits"] == []
    result = run("search", "验收", "--format", "docx", "--preview")
    assert len(result["page"]["hits"]) == 1, result
    assert Path(result["page"]["hits"][0]["path"]).resolve() == contract.resolve()
    assert result["preview"]["position"] == 2 and "& income" in result["preview"]["excerpt"], result
    result = run("search", "settlement invoice", "--format", "pdf", "--preview")
    if sys.platform == "darwin":
        assert len(result["page"]["hits"]) == 1 and result["preview"]["position"] == 2, result
    else:
        assert not result["page"]["hits"] and summary["Unsupported on this platform"] == 2, summary
    # The production search API must return both indexes in the same page.
    for i in range(35):
        (docs / f"note-{i}.txt").write_text("ordinary income report", encoding="utf-8")
    invoke("index", str(docs))
    invoke("content", str(docs), "--yes")

    def query(*filters, offset=0, limit=50, cold=False, snippets=False):
        return invoke(
            "search", "income", "--mode", "fulltext", "--json",
            "--limit", str(limit), "--offset", str(offset),
            *(["--no-daemon"] if cold else []),
            *(["--snippets"] if snippets else []),
            *(part for value in filters for part in ("--filter", value)),
        )

    expected = {f"note-{i}.txt" for i in range(35)} | {contract.name}
    if sys.platform == "darwin":
        expected.add("agreement.pdf")

    def check_unified(cold):
        all_rows = query(cold=cold)["results"]
        assert {row["name"] for row in all_rows} == expected, all_rows
        assert len({row["path"] for row in all_rows}) == len(expected)
        pages = [row for offset in range(0, len(expected), 2)
                 for row in query(cold=cold, offset=offset, limit=2)["results"]]
        assert [row["path"] for row in pages] == [row["path"] for row in all_rows]
        assert {row["name"] for row in query("ext:docx", cold=cold)["results"]} == {contract.name}
        assert not query("type:image", cold=cold)["results"]
        assert not query("size:>1GB", cold=cold)["results"]
        assert not query("is:dir", cold=cold)["results"]
        assert not query("path:unrelated-folder", cold=cold)["results"]
        assert {row["name"] for row in query("modified:<7d", cold=cold)["results"]} == expected
        assert {row["name"] for row in query("type:document", cold=cold)["results"]} == expected
        row = query("ext:docx", cold=cold, snippets=True)["results"][0]
        assert "Paragraph 2" in row["snippet"], row
        if not cold:
            assert query()["load_us"] is None

    check_unified(True)
    log = (root / "private-daemon.log").open("wb")
    daemon = subprocess.Popen(
        [str(cli), "serve", str(docs), "--db", str(db), "--content-interval", "0", "--idle-exit", "60"],
        stdout=log, stderr=subprocess.STDOUT,
    )
    try:
        deadline = time.monotonic() + 20
        while query()["load_us"] is not None:
            if daemon.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError("Private daemon did not become ready")
            time.sleep(.05)
        check_unified(False)
    finally:
        daemon.terminate()
        try:
            daemon.wait(timeout=10)
        except subprocess.TimeoutExpired:
            daemon.kill()
            daemon.wait()
        log.close()
    print("ok unified text/PDF/DOCX search, filters, previews and pagination through offline and daemon entry points")

    print("ok document search, PDF position, DOCX paragraphs, coverage and exclusion")

    run("save", "income", "--format", "docx", "--folder", str(docs))
    rule = run("rules")[0]
    rule_id = str(rule["id"])
    assert run("changes", rule_id)["hits"] == []
    new = docs / "new.docx"
    write_docx(new, ["new income"])
    write_docx(contract, ["modified contract income"])
    # A rewritten source must not keep serving the old body before the scan.
    assert run("search", "验收")["hits"] == []
    run("refresh")
    result = run("changes", rule_id)
    assert {Path(hit["path"]).name for hit in result["hits"]} == {contract.name, new.name}, result
    run("refresh")
    assert {hit["path"] for hit in run("changes", rule_id)["hits"]} == {
        hit["path"] for hit in result["hits"]
    }, "An unchanged refresh changed the pending results"
    run("review", rule_id, str(result["generation"]))
    assert run("changes", rule_id)["hits"] == []
    new.unlink()
    assert {Path(hit["path"]).name for hit in run("search", "income", "--format", "docx")["hits"]} == {contract.name}
    run("refresh")
    assert run("changes", rule_id)["hits"] == []
    print("ok persisted rules, changed files, generations and deletion")

    run("clear-cache")
    assert run("rules")[0]["criteria"] == rule["criteria"]
    assert not (db / "documents-v1" / "index").exists()
    assert run("folders")
    assert run("search", "income")["hits"] == []
    run("refresh")
    assert run("search", "income")["hits"]
    run("remove", str(docs))
    assert run("search", "income")["hits"] == []
    assert run("status")["outcomes"] == {}
    assert contract.is_file() and (docs / "agreement.pdf").is_file()
    print("ok folder removal, clearing the cache and preserving files and rules")

    if quality:
        fixtures = root / "retrieval corpus"
        fixtures.mkdir()
        expected = {}
        for i in range(120):
            group, within_group = divmod(i, 10)
            pdf = sys.platform == "darwin" and group % 2 == 0
            path = fixtures / f"document-{i:03}.{'pdf' if pdf else 'docx'}"
            query = f"review marker{group}" if pdf else f"竣工验收 条款{group}"
            description = f"review dossier{group}" if pdf else f"竣工验收 档案{group}"
            paragraphs = [description, query if within_group == 4 else "general project information"]
            if pdf:
                write_pdf(path, paragraphs)
            else:
                write_docx(path, paragraphs)
            if within_group == 4:
                expected[query] = path
        run("add", str(fixtures))
        run("refresh")
        for query, path in expected.items():
            result = run("search", query, "--limit", "5", "--preview")
            assert Path(result["page"]["hits"][0]["path"]).resolve() == path.resolve(), query
            assert result["preview"]["position"] == 2, query
        print(f"ok {len(expected)}/{len(expected)} marked queries ranked first with correct location in 120 synthetic documents")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", type=Path, default=Path("target/release/fastfind.exe" if os.name == "nt" else "target/release/fastfind"))
    parser.add_argument("--quality", action="store_true", help="also verify ranking and position for 120 synthetic documents")
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="fastfind-documents-") as tmp:
        verify(options.cli.resolve(strict=True), Path(tmp), quality=options.quality)


if __name__ == "__main__":
    main()
