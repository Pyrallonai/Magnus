"""A file from outside, rebuilt clean for the run's workspace.

Runs in the attachment's own sandbox (no network, nothing of the person's),
started by `import_attachment` in attachment.rs. The original is at
/workspace/inputs/attachment and its name at /workspace/inputs/name. Clean
copies are written under /workspace/clean, and a manifest goes to stdout:
{"files": [{"path", "kind", "from"}], "skipped": [{"name", "why"}]}.

Each kind is rebuilt from its content alone, so nothing else of the original
(macros, scripts, metadata, embedded files, a second file hidden after the
first, bytes shaped to break a reader) comes with it:
- a picture from its pixels (PNG where it may be transparent, else JPEG);
- a PDF re-rendered from its pages (no JavaScript, forms or attachments);
- an Office or OpenDocument file re-saved by LibreOffice in a macro-free
  format of the same family;
- text, data and code as clean UTF-8, with `.txt` after anything a system
  would run by its name;
- audio re-encoded to MP3 and video to MP4 (H.264 and AAC) by ffmpeg, the
  media streams alone (no metadata, chapters, subtitles or attached data);
- an archive unpacked here (no links, no paths out, limits on count, size
  and depth), each member rebuilt by these same rules. A 7z or RAR archive
  is read one entry at a time to memory (`7z e -so`), so it writes nothing.
Nothing else comes in: not a program, and not a kind with no rebuild here
(fonts, databases, formats this image does not know), which the agent could
not read anyway. `rebuild.py --kind` says which kind the attachment is, or
null, so that `open_attachment` opens only what can be read.
"""

import base64
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import xml.etree.ElementTree as ET
import zipfile

SOURCE = "/workspace/inputs/attachment"
NAME_FILE = "/workspace/inputs/name"
OUT = "/workspace/clean"
WORK = "/workspace/unpacked"

MAX_FILES = 500
MAX_TOTAL_BYTES = 512 * 1024 * 1024
MAX_DEPTH = 3
MAX_SIDE_PX = 4096
JPEG_QUALITY_PERCENT = 92
MAX_NAME_CHARS = 80
TOOL_TIMEOUT_SECONDS = 120
# Re-encoding a video takes longer than any other rebuild.
MEDIA_TIMEOUT_SECONDS = 480
MAX_MEDIA_SECONDS = 3 * 60 * 60
VIEW_SIDES_PX = (1024, 768, 512)
VIEW_JPEG_QUALITY_PERCENT = 75
MAX_VIEW_B64_BYTES = 190_000
VIEW_MARK = "magnus-picture"
MAX_EXTRACT_BYTES = 150_000
MAX_ARCHIVE_LIST_ENTRIES = 200
W_NS = "http://schemas.openxmlformats.org/wordprocessingml/2006/main"
A_NS = "http://schemas.openxmlformats.org/drawingml/2006/main"
SEVEN_MIME = {"application/x-7z-compressed", "application/vnd.rar", "application/x-rar", "application/x-rar-compressed"}

TRANSPARENT = {"image/png", "image/gif", "image/webp", "image/bmp", "image/tiff", "image/svg+xml", "image/x-icon", "image/vnd.microsoft.icon"}
# The format each is saved in: the same family, with no macros.
OFFICE = {
    "docx": "docx:MS Word 2007 XML", "docm": "docx:MS Word 2007 XML", "dotx": "docx:MS Word 2007 XML", "dotm": "docx:MS Word 2007 XML",
    "doc": "docx:MS Word 2007 XML", "dot": "docx:MS Word 2007 XML", "rtf": "docx:MS Word 2007 XML", "wpd": "docx:MS Word 2007 XML",
    "xlsx": "xlsx:Calc MS Excel 2007 XML", "xlsm": "xlsx:Calc MS Excel 2007 XML", "xltx": "xlsx:Calc MS Excel 2007 XML", "xls": "xlsx:Calc MS Excel 2007 XML",
    "pptx": "pptx:Impress MS PowerPoint 2007 XML", "pptm": "pptx:Impress MS PowerPoint 2007 XML", "ppsx": "pptx:Impress MS PowerPoint 2007 XML", "ppt": "pptx:Impress MS PowerPoint 2007 XML", "pps": "pptx:Impress MS PowerPoint 2007 XML",
    "odt": "odt", "ott": "odt", "ods": "ods", "ots": "ods", "odp": "odp", "otp": "odp",
}
OFFICE_MIME = ("application/msword", "application/vnd.ms-", "application/vnd.openxmlformats-officedocument", "application/vnd.oasis.opendocument", "text/rtf", "application/rtf")
EXECUTABLE_MIME = (
    "application/x-executable", "application/x-pie-executable", "application/x-sharedlib", "application/x-dosexec",
    "application/x-mach-binary", "application/vnd.microsoft.portable-executable", "application/x-msi", "application/x-ms-installer",
    "application/x-msdownload", "application/java-archive", "application/vnd.android.package-archive", "application/x-elf",
    "application/x-object", "application/x-coff", "application/x-ms-shortcut", "application/x-apple-diskimage",
)
EXECUTABLE_EXT = {"exe", "dll", "com", "scr", "msi", "msp", "sys", "cpl", "jar", "apk", "app", "dmg", "deb", "rpm", "so", "dylib", "lnk", "elf", "bin"}
# Run by name somewhere, so they come in as text with `.txt` after.
RUNNABLE_EXT = {"sh", "bash", "zsh", "csh", "ksh", "fish", "command", "bat", "cmd", "ps1", "psm1", "vbs", "vbe", "js", "jse", "mjs", "wsf", "wsh", "hta", "py", "pyw", "pl", "rb", "php", "lua", "applescript", "scpt", "reg", "inf", "desktop", "url", "service"}
ARCHIVE_MIME = {"application/zip", "application/x-tar", "application/gzip", "application/x-gzip", "application/x-bzip2", "application/x-xz", "application/x-compressed-tar"}
TEXT_MIME = ("text/", "application/json", "application/xml", "application/x-ndjson", "application/javascript", "application/x-sh", "application/x-shellscript", "application/x-yaml", "application/sql", "application/x-subrip", "application/ld+json", "message/rfc822", "inode/x-empty")
CONTROL = re.compile("[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]")

files, skipped, total = [], [], [0]


def mime(path):
    try:
        return subprocess.run(["file", "-b", "--mime-type", path], capture_output=True, text=True, timeout=TOOL_TIMEOUT_SECONDS).stdout.strip()
    except Exception:
        return "application/octet-stream"


def safe(part):
    """One path part from outside as a safe name: letters, digits, . - _"""
    s = re.sub(r"[^A-Za-z0-9._-]", "_", part)[:MAX_NAME_CHARS].lstrip(".")
    return s or "file"


def split_ext(name):
    stem, dot, ext = name.rpartition(".")
    return (stem, ext.lower()) if dot and stem else (name, "")


def place(rel_dir, name):
    """A path under OUT that nothing else has taken."""
    stem, ext = split_ext(name)
    n = 1
    while True:
        cand = f"{stem}{'' if n == 1 else f'-{n}'}{'.' + ext if ext else ''}"
        rel = os.path.join(rel_dir, cand) if rel_dir else cand
        if not os.path.exists(os.path.join(OUT, rel)):
            os.makedirs(os.path.join(OUT, rel_dir), exist_ok=True)
            return rel
        n += 1


def room(size):
    if len(files) >= MAX_FILES or total[0] + size > MAX_TOTAL_BYTES:
        return False
    return True


def kept(rel, kind, origin):
    p = os.path.join(OUT, rel)
    size = os.path.getsize(p)
    if not room(size):
        os.remove(p)
        skipped.append({"name": origin, "why": "over the limit of what one import brings in"})
        return
    os.chmod(p, stat.S_IRUSR | stat.S_IWUSR | stat.S_IRGRP | stat.S_IROTH)
    total[0] += size
    files.append({"path": rel, "kind": kind, "from": origin})


def run(cmd, timeout=TOOL_TIMEOUT_SECONDS):
    try:
        return subprocess.run(cmd, capture_output=True, timeout=timeout).returncode == 0
    except subprocess.TimeoutExpired:
        return False


def media(path, rel_dir, stem, origin, m):
    video = m.startswith("video/")
    ext = "mp4" if video else "mp3"
    rel = place(rel_dir, f"{stem}.{ext}")
    out = os.path.join(OUT, rel)
    cmd = ["ffmpeg", "-nostdin", "-v", "error", "-i", path, "-map_metadata", "-1", "-map_chapters", "-1", "-sn", "-dn", "-t", str(MAX_MEDIA_SECONDS)]
    if video:
        scale = f"scale='trunc(min({MAX_SIDE_PX},iw)/2)*2':-2"
        cmd += ["-map", "0:v:0", "-map", "0:a:0?", "-vf", scale, "-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p", "-c:a", "aac", "-movflags", "+faststart"]
    else:
        cmd += ["-vn", "-map", "0:a:0", "-c:a", "libmp3lame", "-q:a", "2"]
    if run(cmd + ["-y", out], MEDIA_TIMEOUT_SECONDS) and os.path.getsize(out) > 0:
        kept(rel, "video" if video else "audio", origin)
    else:
        if os.path.exists(out):
            os.remove(out)
        skipped.append({"name": origin, "why": f"{'a video' if video else 'audio'} that could not be re-encoded"})


def seven_entries(path):
    """A 7z or RAR archive's files, read to memory one entry at a time:
    `7z e -so` writes nothing, so no entry can land anywhere or be a link."""
    listing = subprocess.run(["7z", "l", "-slt", "-p-", path], capture_output=True, text=True, timeout=TOOL_TIMEOUT_SECONDS)
    if listing.returncode != 0:
        raise ValueError("unreadable")
    body = listing.stdout.split("----------", 1)[-1]
    entries = []
    for block in body.split("\n\n"):
        f = dict(line.split(" = ", 1) for line in block.strip().splitlines() if " = " in line)
        # A folder: `Folder = +`, or a `D` first in its attributes (7z).
        if "Path" not in f or f.get("Folder") == "+" or f.get("Attributes", "").startswith("D"):
            continue
        if " l" in f" {f.get('Attributes', '')}" or "lrwx" in f.get("Attributes", ""):
            skipped.append({"name": f["Path"], "why": "a link"})
            continue
        entries.append((f["Path"], int(f.get("Size") or 0)))
    if len(entries) > MAX_FILES or sum(s for _, s in entries) > MAX_TOTAL_BYTES:
        raise ValueError("too big unpacked")
    out = []
    for name, _ in entries:
        r = subprocess.run(["7z", "e", "-so", "-p-", "-spd", path, "--", name], capture_output=True, timeout=TOOL_TIMEOUT_SECONDS)
        if r.returncode != 0 or len(r.stdout) > MAX_TOTAL_BYTES:
            raise ValueError("an entry could not be read")
        out.append((name, r.stdout))
    return out


def picture(path, rel_dir, stem, origin, m):
    ext = "png" if m in TRANSPARENT else "jpg"
    rel = place(rel_dir, f"{stem}.{ext}")
    out = os.path.join(OUT, rel)
    cmd = ["convert", f"{path}[0]", "-auto-orient", "-strip", "-resize", f"{MAX_SIDE_PX}x{MAX_SIDE_PX}>"]
    cmd += [f"png:{out}"] if ext == "png" else ["-quality", str(JPEG_QUALITY_PERCENT), f"jpg:{out}"]
    if run(cmd) and os.path.getsize(out) > 0:
        kept(rel, "picture", origin)
    else:
        if os.path.exists(out):
            os.remove(out)
        skipped.append({"name": origin, "why": "a picture that could not be rebuilt from its pixels"})


def pdf(path, rel_dir, stem, origin):
    rel = place(rel_dir, f"{stem}.pdf")
    out = os.path.join(OUT, rel)
    if run(["pdftocairo", "-pdf", path, out]) and os.path.getsize(out) > 0:
        kept(rel, "pdf", origin)
    else:
        if os.path.exists(out):
            os.remove(out)
        skipped.append({"name": origin, "why": "a PDF that could not be re-rendered from its pages"})


def office_target(ext, m):
    """What to save as: by the name's extension, else by what `file` saw."""
    if ext in OFFICE:
        return OFFICE[ext]
    for word, ext_ in (("spreadsheet", "ods" if "opendocument" in m else "xlsx"), ("ms-excel", "xlsx"), ("presentation", "odp" if "opendocument" in m else "pptx"), ("powerpoint", "pptx"), ("opendocument.text", "odt")):
        if word in m:
            return OFFICE[ext_]
    return OFFICE["docx"]


def office(path, rel_dir, stem, ext, origin, m):
    target = office_target(ext, m)
    new_ext = target.split(":")[0]
    tmp = os.path.join(WORK, "office-out")
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp)
    src = os.path.join(WORK, f"in.{ext or 'doc'}")
    shutil.copyfile(path, src)
    ok = run(["soffice", "-env:UserInstallation=file:///tmp/lo-profile", "--headless", "--norestore", "--convert-to", target, "--outdir", tmp, src])
    made = os.path.join(tmp, f"in.{new_ext}")
    os.remove(src)
    if ok and os.path.exists(made) and os.path.getsize(made) > 0:
        rel = place(rel_dir, f"{stem}.{new_ext}")
        shutil.move(made, os.path.join(OUT, rel))
        kept(rel, "document", origin)
    else:
        skipped.append({"name": origin, "why": "a document that LibreOffice could not re-save"})


def text(path, rel_dir, name, ext, origin):
    raw = open(path, "rb").read()
    if raw.startswith(b"\xff\xfe") or raw.startswith(b"\xfe\xff"):
        s = raw.decode("utf-16", errors="replace")
    else:
        s = raw.decode("utf-8-sig", errors="replace")
    s = CONTROL.sub("", s)
    runnable = ext in RUNNABLE_EXT or s.startswith("#!")
    rel = place(rel_dir, f"{name}.txt" if runnable else name)
    with open(os.path.join(OUT, rel), "w", encoding="utf-8") as f:
        f.write(s)
    kept(rel, "text", origin)


def unpack(path, rel_dir, stem, m, origin, depth):
    if depth >= MAX_DEPTH:
        skipped.append({"name": origin, "why": "an archive nested too deep"})
        return
    dest = os.path.join(WORK, f"d{depth}-{len(files)}-{len(skipped)}")
    os.makedirs(dest)
    members = []
    try:
        if m in SEVEN_MIME:
            members = seven_entries(path)
        elif m == "application/zip":
            with zipfile.ZipFile(path) as z:
                infos = [i for i in z.infolist() if not i.is_dir()]
                if len(infos) > MAX_FILES or sum(i.file_size for i in infos) > MAX_TOTAL_BYTES:
                    raise ValueError("too big unpacked")
                for i in infos:
                    if stat.S_ISLNK(i.external_attr >> 16):
                        skipped.append({"name": f"{origin}/{i.filename}", "why": "a link"})
                        continue
                    members.append((i.filename, z.read(i)))
        elif m in ("application/gzip", "application/x-gzip", "application/x-bzip2", "application/x-xz") and not tarfile.is_tarfile(path):
            import bz2, gzip, lzma
            opener = {"application/x-bzip2": bz2.open, "application/x-xz": lzma.open}.get(m, gzip.open)
            with opener(path, "rb") as f:
                body = f.read(MAX_TOTAL_BYTES + 1)
            if len(body) > MAX_TOTAL_BYTES:
                raise ValueError("too big unpacked")
            members.append((split_ext(stem)[0] if stem.endswith(".tar") else stem, body))
        else:
            with tarfile.open(path) as t:
                infos = [i for i in t.getmembers() if i.isfile()]
                for i in t.getmembers():
                    if not i.isfile() and not i.isdir():
                        skipped.append({"name": f"{origin}/{i.name}", "why": "a link or device"})
                if len(infos) > MAX_FILES or sum(i.size for i in infos) > MAX_TOTAL_BYTES:
                    raise ValueError("too big unpacked")
                for i in infos:
                    members.append((i.name, t.extractfile(i).read()))
    except Exception as e:
        skipped.append({"name": origin, "why": f"an archive that could not be unpacked safely ({type(e).__name__})"})
        return
    for n, (inner, body) in enumerate(members):
        parts = [safe(p) for p in inner.replace("\\", "/").split("/") if p not in ("", ".", "..")]
        if not parts:
            continue
        member = os.path.join(dest, str(n))
        with open(member, "wb") as f:
            f.write(body)
        sub = os.path.join(rel_dir, stem, *parts[:-1])
        rebuild(member, sub, parts[-1], f"{origin}/{inner}", depth + 1)
        if os.path.exists(member):
            os.remove(member)


def kind_of(m, ext):
    """What a file is, by its content's type and its name's extension: a
    kind rebuilt here, "program", or None for a kind with no rebuild."""
    if m.startswith(EXECUTABLE_MIME) or ext in EXECUTABLE_EXT:
        return "program"
    if m.startswith("image/"):
        return "picture"
    if m == "application/pdf":
        return "pdf"
    if m.startswith(OFFICE_MIME) or (ext in OFFICE and m in ("application/zip", "application/octet-stream", "application/x-ole-storage", "application/CDFV2")):
        return "document"
    if m in ARCHIVE_MIME or m in SEVEN_MIME:
        return "archive"
    if m.startswith(("audio/", "video/")) or m == "application/ogg":
        return "media"
    if m.startswith(TEXT_MIME):
        return "text"
    return None


def rebuild(path, rel_dir, name, origin, depth):
    name = safe(name)
    stem, ext = split_ext(name)
    m = mime(path)
    kind = kind_of(m, ext)
    if kind == "program":
        skipped.append({"name": origin, "why": "a program, which never comes into the workspace"})
    elif kind == "picture":
        picture(path, rel_dir, stem, origin, m)
    elif kind == "pdf":
        pdf(path, rel_dir, stem, origin)
    elif kind == "document":
        office(path, rel_dir, stem, ext, origin, m)
    elif kind == "archive":
        unpack(path, rel_dir, stem, m, origin, depth)
    elif kind == "media":
        media(path, rel_dir, stem, origin, m)
    elif kind == "text":
        text(path, rel_dir, name, ext, origin)
    else:
        skipped.append({"name": origin, "why": f"a kind of file Magnus cannot read ({m}), so it is not brought in"})


def file_desc(path):
    try:
        out = subprocess.run(["file", "-b", path], capture_output=True, text=True, timeout=TOOL_TIMEOUT_SECONDS).stdout.strip()
        return out or "unknown file type"
    except Exception:
        return "unknown file type"


def clip_extract(text, total_bytes=None):
    encoded = text.encode("utf-8", errors="replace")
    actual_total = total_bytes if total_bytes is not None else len(encoded)
    if len(encoded) <= MAX_EXTRACT_BYTES and actual_total <= MAX_EXTRACT_BYTES:
        return text
    if len(encoded) > MAX_EXTRACT_BYTES:
        cut = encoded[:MAX_EXTRACT_BYTES].decode("utf-8", errors="ignore")
    else:
        cut = text
    return f"{cut}\n[Truncated at {MAX_EXTRACT_BYTES} of {actual_total} bytes. Use import_attachment to place a clean copy under /workspace/from_outside.]"


def extract_picture(path):
    for side in VIEW_SIDES_PX:
        try:
            r = subprocess.run(
                ["convert", f"{path}[0]", "-auto-orient", "-strip", "-resize", f"{side}x{side}>", "-quality", str(VIEW_JPEG_QUALITY_PERCENT), "jpg:-"],
                capture_output=True,
                timeout=TOOL_TIMEOUT_SECONDS,
            )
            if r.returncode != 0 or not r.stdout:
                continue
            b64 = base64.b64encode(r.stdout).decode("ascii")
            if 0 < len(b64) < MAX_VIEW_B64_BYTES:
                dims = "unknown"
                try:
                    ident = subprocess.run(["identify", "-format", "%wx%h\n", f"{path}[0]"], capture_output=True, text=True, timeout=TOOL_TIMEOUT_SECONDS)
                    first = ident.stdout.splitlines()[0].strip() if ident.stdout.splitlines() else ""
                    if first:
                        dims = first
                except Exception:
                    pass
                return f"{VIEW_MARK}\n{dims}\n{b64}\n"
        except Exception:
            continue
    return file_desc(path)


def _docx_inline(node):
    skip = {f"{{{W_NS}}}del", f"{{{W_NS}}}moveFrom", f"{{{W_NS}}}rPr", f"{{{W_NS}}}pPr"}
    parts = []
    for child in node:
        tag = child.tag
        if tag in skip:
            continue
        if tag == f"{{{W_NS}}}t" and child.text:
            parts.append(child.text)
        elif tag == f"{{{W_NS}}}tab":
            parts.append("\t")
        elif tag in (f"{{{W_NS}}}br", f"{{{W_NS}}}cr"):
            parts.append("\n")
        else:
            parts.append(_docx_inline(child))
    return "".join(parts)


def _docx_blocks(parent):
    lines = []
    for child in parent:
        if child.tag == f"{{{W_NS}}}p":
            txt = _docx_inline(child).strip()
            if txt:
                lines.append(txt)
        elif child.tag == f"{{{W_NS}}}tbl":
            for tr in child.findall(f"{{{W_NS}}}tr"):
                cells = []
                for tc in tr.findall(f"{{{W_NS}}}tc"):
                    cell_text = " ".join(_docx_blocks(tc)).strip()
                    cells.append(cell_text)
                if any(cells):
                    lines.append(" | ".join(cells))
        elif child.tag == f"{{{W_NS}}}sdt":
            content = child.find(f"{{{W_NS}}}sdtContent")
            if content is not None:
                lines.extend(_docx_blocks(content))
    return lines


def extract_docx(path):
    try:
        sections = []
        with zipfile.ZipFile(path) as z:
            names = set(z.namelist())
            headers = sorted(n for n in names if re.fullmatch(r"word/header\d*\.xml", n))
            footers = sorted(n for n in names if re.fullmatch(r"word/footer\d*\.xml", n))
            for h in headers:
                root = ET.fromstring(z.read(h))
                lines = _docx_blocks(root)
                if lines:
                    sections.append("\n".join(lines))
            if "word/document.xml" in names:
                root = ET.fromstring(z.read("word/document.xml"))
                body = root.find(f"{{{W_NS}}}body")
                lines = _docx_blocks(body if body is not None else root)
                if lines:
                    sections.append("\n".join(lines))
            for label, member, item_tag in (("Footnotes", "word/footnotes.xml", "footnote"), ("Endnotes", "word/endnotes.xml", "endnote")):
                if member not in names:
                    continue
                root = ET.fromstring(z.read(member))
                note_lines = []
                for item in root.findall(f"{{{W_NS}}}{item_tag}"):
                    if item.get(f"{{{W_NS}}}type") in ("separator", "continuationSeparator"):
                        continue
                    txt = "\n".join(_docx_blocks(item)).strip()
                    if txt:
                        note_lines.append(txt)
                if note_lines:
                    sections.append(f"[{label}]\n" + "\n".join(note_lines))
            if "word/comments.xml" in names:
                root = ET.fromstring(z.read("word/comments.xml"))
                comment_lines = []
                for c in root.findall(f"{{{W_NS}}}comment"):
                    author = c.get(f"{{{W_NS}}}author") or "unknown"
                    txt = " ".join(_docx_blocks(c)).strip()
                    if txt:
                        comment_lines.append(f"[Comment by {author}]: {txt}")
                if comment_lines:
                    sections.append("\n".join(comment_lines))
            for f in footers:
                root = ET.fromstring(z.read(f))
                lines = _docx_blocks(root)
                if lines:
                    sections.append("\n".join(lines))
        return "\n\n".join(sections).strip()
    except Exception:
        return None


def extract_xlsx(path):
    wb = None
    try:
        import openpyxl
        wb = openpyxl.load_workbook(path, read_only=True, data_only=True)
        out = []
        size = 0
        limit = MAX_EXTRACT_BYTES + 4096
        for title in wb.sheetnames:
            header = f"=== Sheet: {title} ==="
            out.append(header)
            size += len(header.encode("utf-8")) + 1
            ws = wb[title]
            for row in ws.iter_rows(values_only=True):
                vals = ["" if v is None else str(v) for v in row]
                while vals and vals[-1] == "":
                    vals.pop()
                if not vals:
                    continue
                line = "\t".join(vals)
                out.append(line)
                size += len(line.encode("utf-8")) + 1
                if size > limit:
                    return "\n".join(out)
        return "\n".join(out).strip()
    except Exception:
        return None
    finally:
        if wb is not None:
            try:
                wb.close()
            except Exception:
                pass


def _drawing_text(root):
    lines = []
    for p in root.iter(f"{{{A_NS}}}p"):
        parts = []
        for elem in p.iter():
            if elem.tag == f"{{{A_NS}}}t" and elem.text:
                parts.append(elem.text)
            elif elem.tag == f"{{{A_NS}}}br":
                parts.append("\n")
            elif elem.tag == f"{{{A_NS}}}tab":
                parts.append("\t")
        txt = "".join(parts).strip()
        if txt:
            lines.append(txt)
    return lines


def extract_pptx(path):
    try:
        sections = []
        with zipfile.ZipFile(path) as z:
            names = set(z.namelist())
            slides = []
            for n in names:
                m = re.fullmatch(r"ppt/slides/slide(\d+)\.xml", n)
                if m:
                    slides.append((int(m.group(1)), n))
            slides.sort()
            for num, slide_name in slides:
                block = [f"=== Slide {num} ==="]
                block.extend(_drawing_text(ET.fromstring(z.read(slide_name))))
                notes_name = f"ppt/notesSlides/notesSlide{num}.xml"
                if notes_name in names:
                    notes = _drawing_text(ET.fromstring(z.read(notes_name)))
                    if notes:
                        block.append("[Notes] " + "\n".join(notes))
                sections.append("\n".join(block))
        return "\n\n".join(sections).strip()
    except Exception:
        return None


def extract_office_via_soffice(path, ext, m):
    work_dir = "/tmp/extract-work"
    out_dir = "/tmp/extract-out"
    try:
        shutil.rmtree(work_dir, ignore_errors=True)
        shutil.rmtree(out_dir, ignore_errors=True)
        os.makedirs(work_dir, exist_ok=True)
        os.makedirs(out_dir, exist_ok=True)
        src = os.path.join(work_dir, f"in.{ext or 'doc'}")
        shutil.copyfile(path, src)
        is_sheet = ext in ("xls", "ods", "ots") or "spreadsheet" in m or "ms-excel" in m
        target = "xlsx" if is_sheet else "txt:Text"
        ok = run(["soffice", "-env:UserInstallation=file:///tmp/lo-profile", "--headless", "--norestore", "--convert-to", target, "--outdir", out_dir, src])
        if not ok:
            return None
        if is_sheet:
            made = os.path.join(out_dir, "in.xlsx")
            return extract_xlsx(made) if os.path.exists(made) else None
        made = os.path.join(out_dir, "in.txt")
        if not os.path.exists(made):
            return None
        return open(made, "r", encoding="utf-8", errors="replace").read().strip()
    except Exception:
        return None
    finally:
        shutil.rmtree(work_dir, ignore_errors=True)
        shutil.rmtree(out_dir, ignore_errors=True)


def extract_pdf(path):
    try:
        r = subprocess.run(["pdftotext", path, "-"], capture_output=True, text=True, errors="replace", timeout=TOOL_TIMEOUT_SECONDS)
        if r.returncode == 0 and r.stdout.strip():
            return clip_extract(r.stdout)
    except Exception:
        pass
    try:
        import pypdf
        reader = pypdf.PdfReader(path)
        pages = [(p.extract_text() or "").strip() for p in reader.pages]
        joined = "\n\n".join(p for p in pages if p)
        if joined:
            return clip_extract(joined)
    except Exception:
        pass
    pages_note = ""
    try:
        info = subprocess.run(["pdfinfo", path], capture_output=True, text=True, errors="replace", timeout=TOOL_TIMEOUT_SECONDS)
        for line in info.stdout.splitlines():
            if line.startswith("Pages:"):
                pages_note = f" ({line.strip()})"
                break
    except Exception:
        pass
    return f"{file_desc(path)}{pages_note}\n(No extractable text layer found; this PDF may be scanned or image-only.)"


def extract_text_file(path):
    cap = MAX_EXTRACT_BYTES * 4 + 4
    total_size = os.path.getsize(path)
    with open(path, "rb") as f:
        raw = f.read(cap)
    if raw.startswith(b"\xff\xfe") or raw.startswith(b"\xfe\xff"):
        s = raw.decode("utf-16", errors="replace")
    else:
        s = raw.decode("utf-8-sig", errors="replace")
    s = CONTROL.sub("", s)
    return clip_extract(s, total_size if total_size > len(raw) else None)


def extract_archive(path, m):
    entries = []
    more = 0
    try:
        if m in SEVEN_MIME:
            listing = subprocess.run(["7z", "l", "-slt", "-p-", path], capture_output=True, text=True, errors="replace", timeout=TOOL_TIMEOUT_SECONDS)
            if listing.returncode != 0:
                return f"{file_desc(path)}\n(Could not list archive contents.)"
            body = listing.stdout.split("----------", 1)[-1]
            for block in body.split("\n\n"):
                f = dict(line.split(" = ", 1) for line in block.strip().splitlines() if " = " in line)
                if "Path" not in f or f.get("Folder") == "+" or f.get("Attributes", "").startswith("D"):
                    continue
                if len(entries) < MAX_ARCHIVE_LIST_ENTRIES:
                    entries.append(f"- {f['Path']} ({f.get('Size') or '?'} bytes)")
                else:
                    more += 1
        elif m == "application/zip":
            with zipfile.ZipFile(path) as z:
                for i in z.infolist():
                    if i.is_dir():
                        continue
                    if len(entries) < MAX_ARCHIVE_LIST_ENTRIES:
                        entries.append(f"- {i.filename} ({i.file_size} bytes)")
                    else:
                        more += 1
        else:
            with tarfile.open(path) as t:
                for i in t.getmembers():
                    if i.isdir():
                        continue
                    if len(entries) < MAX_ARCHIVE_LIST_ENTRIES:
                        entries.append(f"- {i.name} ({i.size} bytes)")
                    else:
                        more += 1
    except Exception:
        return f"{file_desc(path)}\n(Could not list archive contents.)"
    lines = [f"Archive ({file_desc(path)}), {len(entries) + more} entries:"]
    lines.extend(entries)
    if more:
        lines.append(f"... and {more} more entries.")
    lines.append("Use import_attachment to unpack clean copies of readable members under /workspace/from_outside.")
    return clip_extract("\n".join(lines))


def extract_media(path):
    lines = [file_desc(path)]
    try:
        r = subprocess.run(
            ["ffprobe", "-v", "error", "-show_entries", "format=format_name,duration,size:stream=codec_type,codec_name,width,height", "-of", "default=nw=1", path],
            capture_output=True,
            text=True,
            errors="replace",
            timeout=TOOL_TIMEOUT_SECONDS,
        )
        if r.returncode == 0 and r.stdout.strip():
            lines.append(r.stdout.strip())
    except Exception:
        pass
    return clip_extract("\n".join(lines))


def extract_file(path, name):
    clean_name = safe(name.replace("\\", "/").split("/")[-1])
    _, ext = split_ext(clean_name)
    m = mime(path)
    kind = kind_of(m, ext)
    try:
        if kind == "picture":
            return extract_picture(path)
        if kind == "pdf":
            return extract_pdf(path)
        if kind == "document":
            extracted = None
            if ext in ("docx", "docm", "dotx", "dotm") or "wordprocessingml" in m:
                extracted = extract_docx(path)
            elif ext in ("xlsx", "xlsm", "xltx") or "spreadsheetml" in m:
                extracted = extract_xlsx(path)
            elif ext in ("pptx", "pptm", "ppsx") or "presentationml" in m:
                extracted = extract_pptx(path)
            if not extracted:
                extracted = extract_office_via_soffice(path, ext, m)
            if extracted is None:
                return f"{file_desc(path)}\n(Could not extract text from this Office document.)"
            if not extracted:
                return f"{file_desc(path)}\n(No text content found in this document.)"
            return clip_extract(extracted)
        if kind == "text":
            return extract_text_file(path)
        if kind == "archive":
            return extract_archive(path, m)
        if kind == "media":
            return extract_media(path)
    except Exception:
        pass
    return file_desc(path)


def main():
    name = open(NAME_FILE, encoding="utf-8", errors="replace").read().strip() or "attachment"
    if sys.argv[1:] == ["--kind"]:
        m = mime(SOURCE)
        json.dump({"kind": kind_of(m, split_ext(safe(name.replace("\\", "/").split("/")[-1]))[1]), "type": m}, sys.stdout)
        return
    if sys.argv[1:] == ["--extract"]:
        sys.stdout.write(extract_file(SOURCE, name))
        return
    os.makedirs(OUT, exist_ok=True)
    os.makedirs(WORK, exist_ok=True)
    rebuild(SOURCE, "", name.replace("\\", "/").split("/")[-1], name, 0)
    json.dump({"files": files, "skipped": skipped}, sys.stdout)


if __name__ == "__main__":
    main()
