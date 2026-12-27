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


def check_file(actual, expected):
    # Rust canonicalize() can return an extended-length Windows path while
    # pathlib retains the drive-letter spelling for the same file.
    actual = Path(actual)
    try:
        if actual.samefile(expected):
            return
    except OSError as error:
        raise AssertionError(f"cannot compare {actual!r} with {expected!r}: {error}") from error
    raise AssertionError(
        f"wrong file: {actual!r} ({actual.resolve()!r}) != {expected!r} ({expected.resolve()!r})"
    )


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
    check_file(result["page"]["hits"][0]["path"], contract)
    if sys.platform == "win32":
        check_file("\\\\?\\" + str(contract.absolute()), contract)
    try:
        check_file(outside / "private.docx", contract)
    except AssertionError as error:
        assert "wrong file" in str(error), error
    else:
        raise AssertionError("different files must not compare equal")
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

    def reject_review(token):
        try:
            run("review", rule_id, str(token))
        except RuntimeError as error:
            assert "review_token" in str(error), error
        else:
            raise AssertionError(f"accepted stale or ambiguous review: {token}")

    # Each call is a new CLI process. The page and the individual versions
    # already acknowledged must both survive process exit.
    for i in range(20):
        write_docx(docs / f"batch-{i}.docx", ["income"])
    run("refresh")
    exact = run("changes", rule_id)
    assert not exact["more"] and len(exact["hits"]) == 20, exact
    write_docx(docs / "batch-20.docx", ["income"])
    run("refresh")
    small = run("changes", rule_id, "--limit", "1")
    first = run("changes", rule_id, "--preview")["page"]
    assert first["more"] and len(first["hits"]) == 20, first
    reject_review(exact["review_token"])
    reject_review(small["review_token"])
    reject_review(first["generation"])
    assert run("changes", rule_id)["review_token"] == first["review_token"]
    run("review", rule_id, first["review_token"])
    last = run("changes", rule_id)
    assert not last["more"] and len(last["hits"]) == 1, last
    assert {Path(hit["path"]).name for hit in first["hits"] + last["hits"]} == {
        f"batch-{i}.docx" for i in range(21)
    }
    reject_review(first["review_token"])
    reject_review(first["generation"])
    # Do not let a late acknowledgement hide a replacement or a new file.
    replaced = Path(last["hits"][0]["path"])
    write_docx(replaced, ["replacement income"])
    write_docx(new, ["later income"])
    run("refresh")
    run("review", rule_id, last["review_token"])
    pending = run("changes", rule_id)
    assert {Path(hit["path"]).name for hit in pending["hits"]} == {replaced.name, new.name}, pending
    print("ok partial reviews, stale tokens, restarts, replacements and concurrent additions")

    run("clear-cache")
    reject_review(pending["review_token"])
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
            check_file(result["page"]["hits"][0]["path"], path)
            assert result["preview"]["position"] == 2, query
        print(f"ok {len(expected)}/{len(expected)} marked queries ranked first with correct location in 120 synthetic documents")

        run("save", "backlog")
        backlog = str(next(r["id"] for r in run("rules") if r["criteria"]["query"] == "backlog"))
        for i in range(1001):
            write_docx(fixtures / f"item-{i}.docx", ["backlog"])
        run("refresh")
        large = run("changes", backlog, "--limit", "2000")
        assert large["more"] and len(large["hits"]) == 1000
        run("review", backlog, large["review_token"])
        tail = run("changes", backlog)
        assert not tail["more"] and len(tail["hits"]) == 1
        assert {Path(row["path"]).name for row in large["hits"] + tail["hits"]} == {
            f"item-{i}.docx" for i in range(1001)
        }
        run("review", backlog, tail["review_token"])
        assert not run("changes", backlog)["hits"]
        print("ok all 1,001 matching documents reviewed exactly once across the page limit")


def evaluate(cli, db, corpus, labels):
    """Measure Hit@5 on a user-approved folder. Reports contain no text or paths."""
    corpus = corpus.resolve(strict=True)
    tasks = json.loads(labels.read_text(encoding="utf-8"))
    if not isinstance(tasks, list) or not tasks:
        raise ValueError("expected a nonempty JSON array of {query, path} tasks")
    expected = []
    for number, task in enumerate(tasks, 1):
        query = task["query"].strip()
        path = (corpus / task["path"]).resolve(strict=True)
        if not query or not path.is_file() or corpus not in path.parents or path.suffix.lower() not in (".docx", ".pdf"):
            raise ValueError(f"invalid task {number}")
        expected.append((query, path))

    def run(*args):
        env = os.environ.copy()
        env.pop("FASTFIND_CONFIG", None)
        result = subprocess.run([str(cli), "documents", "--db", str(db), *args],
                                capture_output=True, timeout=3600, env=env)
        if result.returncode:
            raise RuntimeError(f"document {args[0]} failed")
        return json.loads(result.stdout) if result.stdout else None

    run("add", str(corpus))
    run("refresh")
    coverage = run("status")["outcomes"]
    misses = []
    first = 0
    for number, (query, path) in enumerate(expected, 1):
        hits = run("search", "--limit", "5", "--", query)["hits"]
        rank = next((i for i, hit in enumerate(hits, 1) if Path(hit["path"]).samefile(path)), None)
        first += rank == 1
        if rank is None:
            misses.append(number)
    score = (len(tasks) - len(misses)) / len(tasks)
    print(json.dumps({"coverage": coverage, "tasks": len(tasks), "first": first,
                      "hit_at_5": score, "missed_tasks": misses}))
    if sum(coverage.values()) < 100 or score < .95:
        raise SystemExit("quality target requires at least 100 documents and Hit@5 >= 95%")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", type=Path, default=Path("target/release/fastfind.exe" if os.name == "nt" else "target/release/fastfind"))
    parser.add_argument("--quality", action="store_true", help="also verify ranking and position for 120 synthetic documents")
    parser.add_argument("--corpus", type=Path, help="approved PDF/DOCX folder for an isolated Hit@5 evaluation")
    parser.add_argument("--labels", type=Path, help="JSON array of query and relative path pairs")
    options = parser.parse_args()
    if bool(options.corpus) != bool(options.labels) or (options.corpus and options.quality):
        parser.error("use --corpus and --labels together, separately from --quality")
    with tempfile.TemporaryDirectory(prefix="fastfind-documents-") as tmp:
        cli = options.cli.resolve(strict=True)
        if options.corpus:
            evaluate(cli, Path(tmp), options.corpus, options.labels)
        else:
            verify(cli, Path(tmp), quality=options.quality)


if __name__ == "__main__":
    main()
