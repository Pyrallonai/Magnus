#!/bin/sh
# Production-wiring ratchet: prevents new event variants, domain/command enums,
# wire/rule struct fields, and `pub Kernel` methods from passing CI with only
# unit-test callers or write-only serialization.
#
# Checks (strictly outside test files and #[cfg(test)] blocks):
#   1. Every variant of `Ev` (crates/magnus/src/events.rs) and every
#      `crate::<mod>::Change` sub-enum wrapped by `Ev` has at least one
#      non-test production construction site across crates/.
#   2. Every `pub fn` / `pub async fn` on `impl Kernel` in crates/magnus/src/
#      has at least one non-test call site across crates/.
#   3. Key non-`Ev` domain enums (`BranchStatus`, `PeerRuleVerdict`, `WorkOp`)
#      have >= 1 non-test production construction site per variant, and wire
#      command enums (`GraceOp`, `ConditionOp`) have >= 1 non-test Rust handler
#      branch AND >= 1 snake_case wire sender across Rust channels or desktop UI.
#   4. Key domain/wire structs (`PolicyTemplate`, `ChannelOrigin`, `Compiled`,
#      `ArtifactVerification`) have >= 1 non-definition read/access site per
#      field across non-test Rust or desktop/ui/*.js.
#
# Retired replay-only event kinds and known test-API helpers are listed in
# ci/wiring-allowlist.txt. Adding a new unwired symbol fails CI; wiring a
# previously allowlisted symbol requires removing it from the allowlist.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

python3 -I - "$root" <<'PY'
import pathlib, re, sys

root = pathlib.Path(sys.argv[1])
allowlist_path = root / "ci/wiring-allowlist.txt"
if not allowlist_path.is_file():
    print(f"missing {allowlist_path}", file=sys.stderr)
    sys.exit(1)


def is_test_file(rel: str) -> bool:
    parts = rel.split("/")
    name = parts[-1]
    return (
        "tests" in parts[:-1]
        or name in ("tests.rs", "test.rs")
        or name.endswith("_tests.rs")
        or name.endswith("_test.rs")
    )


def strip_comments_and_cfg_test(text: str) -> str:
    out, lines, i = [], text.splitlines(), 0
    while i < len(lines):
        if re.match(r"^\s*#\[cfg\(test\)\]", lines[i]):
            i += 1
            while i < len(lines) and (
                lines[i].strip().startswith("#[")
                or lines[i].strip() == ""
                or lines[i].strip().startswith("//")
            ):
                i += 1
            if i < len(lines):
                if "{" in lines[i]:
                    depth = lines[i].count("{") - lines[i].count("}")
                    i += 1
                    while i < len(lines) and depth > 0:
                        depth += lines[i].count("{") - lines[i].count("}")
                        i += 1
                else:
                    while i < len(lines) and ";" not in lines[i]:
                        i += 1
                    i += 1
            continue
        line = lines[i]
        idx = line.find("//")
        if idx != -1:
            line = line[:idx]
        out.append(line)
        i += 1
    return "\n".join(out)


def is_pattern_occurrence(text: str, start: int, end: int) -> bool:
    line_start = text.rfind("\n", 0, start) + 1
    prefix = text[line_start:start]
    for kw in ("if let ", "while let ", "matches!("):
        p = prefix.rfind(kw)
        if p != -1:
            tail = prefix[p + len(kw) :]
            if "=" not in tail and ";" not in tail:
                return True
    n = len(text)
    j = end
    while j < n and text[j].isspace():
        j += 1
    if j < n and text[j] in "({":
        open_ch = text[j]
        close_ch = ")" if open_ch == "(" else "}"
        depth = 1
        j += 1
        while j < n and depth > 0:
            if text[j] == open_ch:
                depth += 1
            elif text[j] == close_ch:
                depth -= 1
            j += 1
    while j < n and text[j].isspace():
        j += 1
    rest = text[j : j + 40]
    if rest.startswith("=>") or rest.startswith("|"):
        return True
    if rest.startswith("if ") or rest.startswith("if\t") or rest.startswith("if\n"):
        nl = text.find("=>", j, j + 200)
        semi = text.find(";", j, j + 200)
        if nl != -1 and (semi == -1 or nl < semi):
            return True
    return False


def parse_enum_variants(text: str, enum_name: str):
    m = re.search(rf"pub(?:\([^)]*\))?\s+enum\s+{enum_name}\s*\{{", text)
    if not m:
        return [], None
    i = m.end()
    depth = 1
    body = []
    while i < len(text) and depth > 0:
        ch = text[i]
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                break
        body.append(ch)
        i += 1
    items = []
    cur = []
    bd = pd = sd = 0
    for ch in body:
        if ch == "{":
            bd += 1
        elif ch == "}":
            bd -= 1
        elif ch == "(":
            pd += 1
        elif ch == ")":
            pd -= 1
        elif ch == "[":
            sd += 1
        elif ch == "]":
            sd -= 1
        elif ch == "," and bd == 0 and pd == 0 and sd == 0:
            items.append("".join(cur))
            cur = []
            continue
        cur.append(ch)
    if cur:
        items.append("".join(cur))
    variants = []
    for item in items:
        s = re.sub(r"/\*.*?\*/", "", item, flags=re.S)
        s = re.sub(r"#\[[^\]]*\]", "", s).strip()
        m2 = re.match(r"^([A-Z][A-Za-z0-9_]*)\b", s)
        if m2:
            variants.append(m2.group(1))
    return variants, (m.start(), i + 1)


def parse_struct_fields(text: str, struct_name: str):
    m = re.search(rf"pub(?:\([^)]*\))?\s+struct\s+{struct_name}\s*(?:<[^>]*>)?\s*\{{", text)
    if not m:
        return [], None
    i = m.end()
    depth = 1
    body = []
    while i < len(text) and depth > 0:
        ch = text[i]
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                break
        body.append(ch)
        i += 1
    raw_body = "".join(body)
    fields = []
    for line in raw_body.splitlines():
        s = re.sub(r"#\[[^\]]*\]", "", line).strip()
        fm = re.match(r"^(?:pub(?:\([^)]*\))?\s+)?([a-z][a-z0-9_]*)\s*:", s)
        if fm:
            fields.append(fm.group(1))
    return fields, (m.start(), i + 1)


def camel_to_snake(name: str) -> str:
    return re.sub(r"(?<!^)(?=[A-Z])", "_", name).lower()


allow_events = set()
allow_kernels = set()
for raw in allowlist_path.read_text().splitlines():
    line = raw.split("#", 1)[0].strip()
    if not line:
        continue
    parts = line.split()
    if len(parts) != 2 or parts[0] not in ("event", "kernel"):
        print(f"malformed line in {allowlist_path}: {raw}", file=sys.stderr)
        sys.exit(1)
    if parts[0] == "event":
        allow_events.add(parts[1])
    else:
        allow_kernels.add(parts[1])

# Domain enums, wire command enums and structs whose wiring is checked.
targets_path = root / "ci/wiring-targets.txt"
if not targets_path.is_file():
    print(f"missing {targets_path}", file=sys.stderr)
    sys.exit(1)
CONSTRUCTED_ENUMS, WIRE_COMMAND_ENUMS, CHECKED_STRUCTS = [], [], []
for raw in targets_path.read_text().splitlines():
    line = raw.split("#", 1)[0].strip()
    if not line:
        continue
    parts = line.split()
    kinds = {"constructed": CONSTRUCTED_ENUMS, "wire": WIRE_COMMAND_ENUMS, "struct": CHECKED_STRUCTS}
    if len(parts) != 3 or parts[0] not in kinds:
        print(f"malformed line in {targets_path}: {raw}", file=sys.stderr)
        sys.exit(1)
    kinds[parts[0]].append((parts[1], parts[2]))

crates_dir = root / "crates"
prod_sources = {}
for p in sorted(crates_dir.rglob("*.rs")):
    rel = str(p.relative_to(root))
    if not is_test_file(rel):
        prod_sources[rel] = strip_comments_and_cfg_test(p.read_text())

ui_sources = {}
ui_dir = root / "desktop/ui"
if ui_dir.is_dir():
    for p in sorted(ui_dir.rglob("*.js")):
        ui_sources[str(p.relative_to(root))] = p.read_text()

ev_rel = "crates/magnus/src/events.rs"
if ev_rel not in prod_sources:
    print(f"missing {ev_rel}", file=sys.stderr)
    sys.exit(1)


def resolve_mod_file(mod_path: str):
    parts = mod_path.split("::")
    base = root / "crates/magnus/src" / "/".join(parts)
    for cand in [base.with_suffix(".rs"), base / "mod.rs"]:
        if cand.is_file():
            return cand
    return None


targets = [(ev_rel, "Ev", "Ev", None)]
seen_mods = set()
for m in re.finditer(r"crate::([a-z0-9_:]+)::Change\b", prod_sources[ev_rel]):
    mod = m.group(1)
    if mod in seen_mods:
        continue
    seen_mods.add(mod)
    f = resolve_mod_file(mod)
    if f is None:
        continue
    mod_dir = str(f.parent.relative_to(root)) + "/" if f.name == "mod.rs" else None
    rel_f = str(f.relative_to(root))
    if rel_f in prod_sources and not parse_enum_variants(prod_sources[rel_f], "Change")[0] and f.name == "mod.rs":
        for cand in sorted(f.parent.glob("*.rs")):
            rel_c = str(cand.relative_to(root))
            if rel_c in prod_sources and parse_enum_variants(prod_sources[rel_c], "Change")[0]:
                rel_f = rel_c
                break
    if rel_f in prod_sources:
        targets.append((rel_f, f"{mod}::Change", "Change", mod_dir))

unwired_events = set()
total_variants = 0
for path_s, label, enum_name, mod_dir in targets:
    variants, span = parse_enum_variants(prod_sources[path_s], enum_name)
    vset = set(variants)
    total_variants += len(variants)
    emitted = set()
    mod_full = label.replace("::Change", "")
    mod_last = mod_full.split("::")[-1]
    if label == "Ev":
        pat_bare = re.compile(r"\bEv::([A-Z][A-Za-z0-9_]*)\b")
        pat_qual = pat_bare
    else:
        pat_bare = re.compile(
            rf"(?:\bChange::|\b{re.escape(mod_last)}::Change::|\b{re.escape(mod_full)}::Change::)([A-Z][A-Za-z0-9_]*)\b"
        )
        pat_qual = re.compile(
            rf"(?:\b{re.escape(mod_last)}::Change::|\b{re.escape(mod_full)}::Change::)([A-Z][A-Za-z0-9_]*)\b"
        )
    for rel, text in prod_sources.items():
        if rel == path_s and span:
            text = text[: span[0]] + (" " * (span[1] - span[0])) + text[span[1] :]
        if label == "Ev":
            pat = pat_bare
        elif rel == path_s or (mod_dir and rel.startswith(mod_dir)) or (mod_last in text):
            pat = pat_bare
        else:
            pat = pat_qual
        for m in pat.finditer(text):
            v = m.group(1)
            if v in vset and v not in emitted and not is_pattern_occurrence(text, m.start(), m.end()):
                emitted.add(v)
    for v in variants:
        if v not in emitted:
            unwired_events.add(f"{label}::{v}")

# Check pub fn / pub async fn on impl Kernel in crates/magnus/src/
all_prod = "\n".join(prod_sources.values())
all_ui = "\n".join(ui_sources.values())
kernel_pub_fns = set()
for rel, text in prod_sources.items():
    if not rel.startswith("crates/magnus/src/"):
        continue
    for m in re.finditer(r"impl\s+Kernel\s*\{", text):
        i = m.end()
        depth = 1
        start = i
        while i < len(text) and depth > 0:
            if text[i] == "{":
                depth += 1
            elif text[i] == "}":
                depth -= 1
            i += 1
        block = text[start:i]
        for fm in re.finditer(r"\bpub\s+(?:async\s+)?fn\s+([a-z0-9_]+)\s*(?:<[^>]*>)?\s*\(", block):
            kernel_pub_fns.add(fm.group(1))

unwired_kernels = set()
for name in sorted(kernel_pub_fns):
    if not re.search(rf"(?:\.|::){re.escape(name)}(?:::<[^>]*>)?\s*\(", all_prod):
        unwired_kernels.add(f"Kernel::{name}")

bad = False
for sym in sorted(unwired_events - allow_events):
    print(f"unwired event variant (zero non-test production emitters): {sym}", file=sys.stderr)
    bad = True
for sym in sorted(allow_events - unwired_events):
    print(f"stale allowlist entry (now wired or removed): event {sym} — remove from ci/wiring-allowlist.txt", file=sys.stderr)
    bad = True
for sym in sorted(unwired_kernels - allow_kernels):
    print(f"unwired pub Kernel method (zero non-test production callers): {sym}", file=sys.stderr)
    bad = True
for sym in sorted(allow_kernels - unwired_kernels):
    print(f"stale allowlist entry (now wired or removed): kernel {sym} — remove from ci/wiring-allowlist.txt", file=sys.stderr)
    bad = True

# 3. Non-Ev domain enums requiring non-test production construction per variant
domain_enum_count = 0
for rel_path, enum_name in CONSTRUCTED_ENUMS:
    src = prod_sources.get(rel_path)
    if src is None:
        print(f"missing domain enum file {rel_path}", file=sys.stderr)
        bad = True
        continue
    variants, span = parse_enum_variants(src, enum_name)
    if not variants:
        print(f"missing enum {enum_name} in {rel_path}", file=sys.stderr)
        bad = True
        continue
    domain_enum_count += len(variants)
    pat = re.compile(rf"\b{re.escape(enum_name)}::([A-Z][A-Za-z0-9_]*)\b")
    constructed = set()
    for r, t in prod_sources.items():
        if r == rel_path and span:
            t = t[: span[0]] + (" " * (span[1] - span[0])) + t[span[1] :]
        for m in pat.finditer(t):
            v = m.group(1)
            if v in variants and not is_pattern_occurrence(t, m.start(), m.end()):
                constructed.add(v)
    for v in variants:
        if v not in constructed:
            print(f"unwired domain enum variant (zero non-test constructors): {enum_name}::{v}", file=sys.stderr)
            bad = True

# Wire command enums: every variant must be handled in Rust AND emitted on wire (UI or channels)
for rel_path, enum_name in WIRE_COMMAND_ENUMS:
    src = prod_sources.get(rel_path)
    if src is None:
        print(f"missing wire enum file {rel_path}", file=sys.stderr)
        bad = True
        continue
    variants, _ = parse_enum_variants(src, enum_name)
    if not variants:
        print(f"missing enum {enum_name} in {rel_path}", file=sys.stderr)
        bad = True
        continue
    domain_enum_count += len(variants)
    for v in variants:
        if not re.search(rf"\b{re.escape(enum_name)}::{re.escape(v)}\b", all_prod):
            print(f"unhandled wire enum variant in Rust: {enum_name}::{v}", file=sys.stderr)
            bad = True
        snake = camel_to_snake(v)
        if not (re.search(rf'["\']{re.escape(snake)}["\']', all_ui) or re.search(rf'"{re.escape(snake)}"', all_prod)):
            print(f"unwired wire command variant (never sent by UI or channels): {enum_name}::{v} ({snake})", file=sys.stderr)
            bad = True

# 4. Key domain/wire structs: every field must be read/accessed outside its struct definition
checked_field_count = 0
for rel_path, struct_name in CHECKED_STRUCTS:
    src = prod_sources.get(rel_path)
    if src is None:
        print(f"missing struct file {rel_path}", file=sys.stderr)
        bad = True
        continue
    fields, span = parse_struct_fields(src, struct_name)
    if not fields:
        print(f"missing struct {struct_name} in {rel_path}", file=sys.stderr)
        bad = True
        continue
    checked_field_count += len(fields)
    # Build corpus excluding the struct definition itself
    other_rust = []
    for r, t in prod_sources.items():
        if r == rel_path and span:
            t = t[: span[0]] + (" " * (span[1] - span[0])) + t[span[1] :]
        other_rust.append(t)
    rust_corpus = "\n".join(other_rust)
    for f_name in fields:
        rust_read = bool(
            re.search(rf"\.{re.escape(f_name)}\b", rust_corpus)
            or re.search(rf"\b{re.escape(struct_name)}\s*\{{[^}}]*\b{re.escape(f_name)}\b[^}}]*\}}\s*(?:=>|=)", rust_corpus)
        )
        ui_read = bool(
            re.search(rf"(?:\.|\[['\"]){re.escape(f_name)}\b", all_ui)
        )
        if not (rust_read or ui_read):
            print(f"unwired struct field (zero non-test readers in Rust or desktop/ui): {struct_name}.{f_name}", file=sys.stderr)
            bad = True

if bad:
    sys.exit(1)

print(
    f"wiring: ok ({len(targets)} event enums / {total_variants} variants, {len(unwired_events)} allowlisted; "
    f"{len(kernel_pub_fns)} pub Kernel methods, {len(unwired_kernels)} allowlisted; "
    f"{domain_enum_count} domain/wire enum variants; {checked_field_count} struct fields)"
)
PY
