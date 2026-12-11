"""Loading and writing of spec/bindings/**.yaml, in dt-schema file style."""

from __future__ import annotations

from pathlib import Path
from typing import Any

import yaml

from . import BINDINGS, SCHEMA

SPDX = "# SPDX-License-Identifier: MIT"
MAINTAINERS = ["andy maintainers <andy@users.noreply.github.com>"]
SCHEMA_BASE = "https://github.com/fbalazsy/andy/spec"
BINDING_KINDS = ("syscalls", "posix", "ioctl")


class _Dumper(yaml.SafeDumper):
    """Flow style for leaf collections, block style otherwise (kernel binding look)."""

    def increase_indent(self, flow=False, indentless=False):  # noqa: D401
        return super().increase_indent(flow, False)

    def ignore_aliases(self, data):  # bindings never use anchors/aliases
        return True


def _str_repr(dumper: yaml.SafeDumper, data: str):
    if "\n" in data:
        return dumper.represent_scalar("tag:yaml.org,2002:str", data, style="|")
    return dumper.represent_scalar("tag:yaml.org,2002:str", data)


_Dumper.add_representer(str, _str_repr)


def dump_binding(kind: str, relpath: str, doc: dict[str, Any], base: str = "bindings") -> str:
    """Render a binding document with the dt-schema style preamble."""
    prefix = f"{SCHEMA_BASE}/bindings" if base == "bindings" else SCHEMA_BASE
    head = {
        "$id": f"{prefix}/{relpath}#",
        "$schema": f"{SCHEMA_BASE}/schema/{kind}.schema.yaml#",
    }
    body = {**head, **doc}
    text = yaml.dump(body, Dumper=_Dumper, sort_keys=False, default_flow_style=None, width=118, allow_unicode=True)
    return f"{SPDX}\n%YAML 1.2\n---\n{text}"


def schema_for(kind: str) -> dict[str, Any]:
    return yaml.safe_load((SCHEMA / f"{kind}.schema.yaml").read_text())


def binding_files(kind: str) -> list[Path]:
    return sorted((BINDINGS / kind).glob("*.yaml"))


def load_binding(path: Path) -> dict[str, Any]:
    return yaml.safe_load(path.read_text())


def load_all(kind: str) -> dict[str, dict[str, Any]]:
    return {p.stem: load_binding(p) for p in binding_files(kind)}
