"""`andy-spec check`: the spec gate.

  1. schema     every file validates against its schema (JSON Schema 2020-12
                subset implemented below: no external dependency);
  2. coverage   every inventory row is bound exactly once;
  3. references every operation, syscall, type and error a binding names exists;
  4. naming     no retired identifier from spec/naming.yaml occurs in the tree.
"""

from __future__ import annotations

import re
import subprocess
from collections import Counter, defaultdict
from pathlib import Path
from typing import Any

import yaml

from . import BINDINGS, REPO, SCHEMA, SPEC
from .inventory import read_tsv


# ----------------------------------------------------------------------------- validator
class Validator:
    def __init__(self) -> None:
        self.cache: dict[str, dict] = {}

    def _load(self, name: str) -> dict:
        if name not in self.cache:
            self.cache[name] = yaml.safe_load((SCHEMA / name).read_text())
        return self.cache[name]

    def _resolve(self, ref: str, base: str) -> tuple[dict, str]:
        file, _, frag = ref.partition("#")
        file = file or base
        node: Any = self._load(file)
        for part in [p for p in frag.split("/") if p]:
            node = node[part]
        return node, file

    def validate(self, inst: Any, schema_file: str) -> list[str]:
        errs: list[str] = []
        self._v(inst, self._load(schema_file), schema_file, "", errs)
        return errs

    def _type_ok(self, inst: Any, t: str) -> bool:
        return {
            "object": isinstance(inst, dict), "array": isinstance(inst, list), "string": isinstance(inst, str),
            "integer": isinstance(inst, int) and not isinstance(inst, bool), "boolean": isinstance(inst, bool),
            "number": isinstance(inst, (int, float)) and not isinstance(inst, bool), "null": inst is None,
        }[t]

    def _v(self, inst: Any, s: Any, base: str, path: str, errs: list[str]) -> set[str]:
        """Validate; returns the set of evaluated property names (for unevaluatedProperties)."""
        if s is True or s is None:
            return set(inst) if isinstance(inst, dict) else set()
        evaluated: set[str] = set()
        if "$ref" in s:
            node, nb = self._resolve(s["$ref"], base)
            evaluated |= self._v(inst, node, nb, path, errs)
        if "type" in s and not self._type_ok(inst, s["type"]):
            errs.append(f"{path or '/'}: expected {s['type']}, got {type(inst).__name__}")
            return evaluated
        if "const" in s and inst != s["const"]:
            errs.append(f"{path}: must be {s['const']!r}")
        if "enum" in s and inst not in s["enum"]:
            errs.append(f"{path}: {inst!r} not in {s['enum']}")
        if isinstance(inst, str):
            if "pattern" in s and not re.search(s["pattern"], inst):
                errs.append(f"{path}: {inst!r} does not match {s['pattern']}")
        if isinstance(inst, (int, float)) and not isinstance(inst, bool) and "minimum" in s and inst < s["minimum"]:
            errs.append(f"{path}: {inst} < {s['minimum']}")
        if isinstance(inst, list):
            if len(inst) < s.get("minItems", 0):
                errs.append(f"{path}: fewer than {s['minItems']} items")
            if "items" in s:
                for i, it in enumerate(inst):
                    self._v(it, s["items"], base, f"{path}[{i}]", errs)
        if isinstance(inst, dict):
            for r in s.get("required", []):
                if r not in inst:
                    errs.append(f"{path}: missing required '{r}'")
            if len(inst) < s.get("minProperties", 0):
                errs.append(f"{path}: fewer than {s['minProperties']} properties")
            props = s.get("properties", {})
            for k, sub in props.items():
                if k in inst:
                    self._v(inst[k], sub, base, f"{path}/{k}", errs)
                    evaluated.add(k)
            for pat, sub in s.get("patternProperties", {}).items():
                for k in inst:
                    if re.search(pat, k):
                        self._v(inst[k], sub, base, f"{path}/{k}", errs)
                        evaluated.add(k)
            for k in inst:
                if not isinstance(k, str):
                    errs.append(f"{path}: key {k!r} is not a string (YAML 1.1 boolean such as on/off/yes/no?)")
            if "propertyNames" in s:
                for k in [k for k in inst if isinstance(k, str)]:
                    self._v(k, s["propertyNames"], base, f"{path}/<{k}>", errs)
            ap = s.get("additionalProperties")
            if ap is not None:
                extra = [k for k in inst if k not in evaluated]
                if ap is False and extra:
                    errs.append(f"{path}: unexpected {extra}")
                elif isinstance(ap, dict):
                    for k in extra:
                        self._v(inst[k], ap, base, f"{path}/{k}", errs)
                evaluated |= set(inst)
        for sub in s.get("allOf", []):
            evaluated |= self._v(inst, sub, base, path, errs)
        if "oneOf" in s:
            ok = sum(1 for sub in s["oneOf"] if not self._probe(inst, sub, base))
            if ok != 1:
                errs.append(f"{path}: matches {ok} of oneOf")
        if "not" in s and not self._probe(inst, s["not"], base):
            errs.append(f"{path}: must not match {s['not']}")
        if "if" in s:
            branch = "then" if not self._probe(inst, s["if"], base) else "else"
            if branch in s:
                self._v(inst, s[branch], base, path, errs)
        if isinstance(inst, dict) and s.get("unevaluatedProperties") is False:
            extra = [k for k in inst if k not in evaluated]
            if extra:
                errs.append(f"{path or '/'}: unexpected {extra}")
        return evaluated

    def _probe(self, inst: Any, s: Any, base: str) -> list[str]:
        e: list[str] = []
        self._v(inst, s, base, "", e)
        return e


# ----------------------------------------------------------------------------- loading
def _files() -> dict[str, list[Path]]:
    return {
        "syscalls": sorted((BINDINGS / "syscalls").glob("*.yaml")),
        "posix": sorted((BINDINGS / "posix").glob("*.yaml")),
        "ioctl": sorted((BINDINGS / "ioctl").glob("*.yaml")),
        "interface": sorted((SPEC / "interfaces").glob("*.yaml")),
        "projection": sorted((SPEC / "projections").glob("*.yaml")),
        "naming": [SPEC / "naming.yaml"],
    }


VARLINK_PRIM = {"bool", "int", "float", "string", "object"}


def _type_refs(t: str) -> list[str]:
    t = t.lstrip("?")
    while t.startswith("[]") or t.startswith("[string]"):
        t = t[2:] if t.startswith("[]") else t[8:]
        t = t.lstrip("?")
    if t.startswith("("):
        return []
    return [] if t in VARLINK_PRIM else [t]


# ----------------------------------------------------------------------------- check
def run(verbose: bool = False) -> int:
    v = Validator()
    files = _files()
    docs: dict[str, dict[Path, dict]] = defaultdict(dict)
    problems: list[str] = []

    def bad(msg: str) -> None:
        problems.append(msg)

    # 1. schema
    for kind, paths in files.items():
        for p in paths:
            text = p.read_text()
            if not text.startswith("# SPDX-License-Identifier:"):
                bad(f"{p.relative_to(REPO)}: missing SPDX header")
            doc = yaml.safe_load(text)
            docs[kind][p] = doc
            for e in v.validate(doc, f"{kind}.schema.yaml"):
                bad(f"{p.relative_to(REPO)}: {e}")
            want = p.relative_to(SPEC).as_posix()
            if kind in ("syscalls", "posix", "ioctl", "interface", "projection") and not doc.get("$id", "").endswith(f"/{want}#"):
                bad(f"{p.relative_to(REPO)}: $id does not name the file")

    # 2. coverage
    sc_bound: Counter = Counter()
    syscalls: dict[str, dict] = {}
    for p, d in docs["syscalls"].items():
        for n, e in (d.get("syscalls") or {}).items():
            sc_bound[n] += 1
            syscalls[n] = e
    kernel = {r[1] for r in read_tsv("kernel-arm64.tsv")} | {r[1] for r in read_tsv("kernel-arm.tsv")}
    for n in sorted(kernel - set(sc_bound)):
        bad(f"syscall {n}: in the kernel tables but not bound")
    for n in sorted(set(sc_bound) - kernel):
        bad(f"syscall {n}: bound but absent from the kernel tables")
    for n, c in sc_bound.items():
        if c > 1:
            bad(f"syscall {n}: bound {c} times")
    a64 = {r[1]: int(r[0]) for r in read_tsv("kernel-arm64.tsv")}
    a32 = {r[1]: int(r[0]) for r in read_tsv("kernel-arm.tsv")}
    for n, e in syscalls.items():
        for abi, tbl in (("arm64", a64), ("arm", a32)):
            got = (e.get("nr") or {}).get(abi)
            if tbl.get(n) != got:
                bad(f"syscall {n}: nr[{abi}]={got} but kernel table says {tbl.get(n)}")
        for ref in ("superseded_by", "y2038"):
            if e.get(ref) and e[ref] not in kernel:
                bad(f"syscall {n}: {ref} {e[ref]} is not a syscall")

    px_bound: Counter = Counter()
    for p, d in docs["posix"].items():
        for f, e in (d.get("functions") or {}).items():
            px_bound[f] += 1
            for s in e.get("syscalls", []):
                if s not in syscalls:
                    bad(f"posix {f}: syscall {s} is not bound")
    posix = {r[0] for r in read_tsv("posix-functions.tsv")}
    for f in sorted(posix - set(px_bound)):
        bad(f"posix {f}: in POSIX.1-2017 but not bound")
    for f, c in px_bound.items():
        if c > 1:
            bad(f"posix {f}: bound {c} times")

    io_bound = {(d["family"], n) for d in docs["ioctl"].values() for n in d.get("commands", {})}
    for r in read_tsv("ioctl-android.tsv"):
        if (r[0], r[1]) not in io_bound:
            bad(f"ioctl {r[0]}/{r[1]}: not bound")

    pj_bound = {(d["interface"], n) for d in docs["projection"].values() for n in d.get("members", {})}
    for r in read_tsv("dbus-interfaces.tsv"):
        if (r[0], r[2]) not in pj_bound:
            bad(f"projection {r[0]}.{r[2]}: upstream member not bound")

    # 3. references
    ops: set[str] = set()
    for p, d in docs["interface"].items():
        iface = d["interface"]
        if p.stem != iface:
            bad(f"{p.name}: file name must be the interface name")
        types = set(d.get("types") or {})
        errors = set(d.get("errors") or {})
        for tn, td in (d.get("types") or {}).items():
            for fn, ft in (td.get("fields") or {}).items():
                for r in _type_refs(ft):
                    if r not in types:
                        bad(f"{iface}: type {tn}.{fn} uses undefined type {r}")
        for mn, md in (d.get("methods") or {}).items():
            ops.add(f"{iface}.{mn}")
            for sect in ("parameters", "returns"):
                for an, at in (md.get(sect) or {}).items():
                    for r in _type_refs(at):
                        if r not in types:
                            bad(f"{iface}.{mn}: {sect}.{an} uses undefined type {r}")
            for er in md.get("errors", []):
                if er not in errors:
                    bad(f"{iface}.{mn}: undefined error {er}")
            if md.get("status") == "deprecated" and md.get("replaced_by") and not md["replaced_by"].startswith("org.andy."):
                bad(f"{iface}.{mn}: replaced_by must name an operation")
    wanted: list[tuple[str, str]] = []
    for d in docs["syscalls"].values():
        for n, e in d["syscalls"].items():
            for pol in [e["andy"], *(e.get("abi_policies") or {}).values(), *[a["policy"] for a in e.get("arg_policies", [])]]:
                wanted += [(f"syscall {n}", a) for a in pol.get("api", [])]
    for d in docs["ioctl"].values():
        for n, e in d["commands"].items():
            wanted += [(f"ioctl {n}", a) for a in e["andy"].get("api", [])]
    for d in docs["projection"].values():
        for n, e in d["members"].items():
            wanted += [(f"projection {d['interface']}.{n}", a) for a in e.get("via", [])]
    for d in docs["interface"].values():
        for mn, md in d["methods"].items():
            if md.get("replaced_by"):
                wanted.append((f"{d['interface']}.{mn}", md["replaced_by"]))
    for who, op in wanted:
        if op not in ops:
            bad(f"{who}: references undefined operation {op}")

    # 4. naming
    problems += _retired_names(docs["naming"][SPEC / "naming.yaml"])

    # 5. generated artefacts are current
    from . import gen

    problems += [f"generated: {p} is stale (run tools/andy-spec gen)" for p in gen.stale()]

    for msg in problems:
        print(msg)
    total = {
        "syscalls": len(syscalls), "posix": len(px_bound), "ioctl": len(io_bound), "operations": len(ops),
        "projection_members": len(pj_bound),
    }
    status = Counter(md["status"] for d in docs["interface"].values() for md in d["methods"].values())
    pstatus = Counter(e["status"] for d in docs["projection"].values() for e in d["members"].values())
    review = Counter(e["review"] for e in syscalls.values())
    print(f"bound: {total}")
    print(f"operations: {dict(status)}  projection members: {dict(pstatus)}  syscall review: {dict(review)}")
    print("andy-spec check: " + ("FAIL" if problems else "ok") + f" ({len(problems)} problems)")
    return 1 if problems else 0


def _retired_names(naming: dict) -> list[str]:
    retired: set[str] = set()
    for c in naming["components"].values():
        retired.update(c.get("replaces", []))

    def walk(n: Any) -> None:
        if isinstance(n, dict):
            for k, v in n.items():
                if k == "replaces" and isinstance(v, list):
                    retired.update(v)
                else:
                    walk(v)

    walk(naming["identifiers"])
    tracked = subprocess.run(["git", "ls-files", "-co", "--exclude-standard"], cwd=REPO, capture_output=True, text=True).stdout.split()
    hits: dict[str, Counter] = defaultdict(Counter)
    for rel in tracked:
        if rel.startswith(("spec/", "tools/andyspec/", "tools/andy-spec", "docs/spec/")) or rel.endswith((".png", ".lock", ".jar", ".so")):
            continue
        p = REPO / rel
        try:
            text = p.read_text(errors="ignore")
        except (IsADirectoryError, FileNotFoundError):
            continue
        for name in retired:
            if name.endswith("/"):
                if rel.startswith(name) or re.search(r"(?<![A-Za-z0-9_.-])" + re.escape(name), text):
                    hits[name][rel] += 1
                continue
            if re.search(r"(?<![A-Za-z0-9_.-])" + re.escape(name) + r"(?![A-Za-z0-9_])", text):
                hits[name][rel] += 1
    out = []
    for name in sorted(hits):
        files = hits[name]
        out.append(f"naming: retired identifier '{name}' still used in {len(files)} file(s), e.g. {sorted(files)[0]}")
    return out
