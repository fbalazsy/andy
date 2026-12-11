"""andy-spec: spec-first tooling for the andy Linux <-> Android contract.

The specification lives in `spec/`:

  spec/sources.yaml     pinned public upstream sources
  spec/inventory/*.tsv  audit baselines synced from those sources (facts)
  spec/bindings/**      the authoritative andy contract (hand-reviewed YAML)
  spec/schema/*.yaml    JSON Schema (draft 2020-12 subset) for every binding kind

`tools/andy-spec check` fails when any inventory row has no reviewed binding.
"""

from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
SPEC = REPO / "spec"
INVENTORY = SPEC / "inventory"
BINDINGS = SPEC / "bindings"
SCHEMA = SPEC / "schema"
