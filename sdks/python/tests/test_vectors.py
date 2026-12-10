"""The language-neutral conformance vectors (schema/vectors) against the generated types, with
the rules the Rust runner (crates/lmv-testkit) uses: a valid case parses and survives a round
trip unchanged; an invalid case is refused."""

import json
from pathlib import Path

import pytest

from lambda_microvms import types
from lambda_microvms._model import ProtocolValueError

VECTORS = Path(__file__).resolve().parents[3] / "schema" / "vectors"


def cases():
    for path in sorted(VECTORS.glob("*.json")):
        data = json.loads(path.read_text())
        for case in data["cases"]:
            yield pytest.param(data["type"], case, id=f"{data['type']}/{case['name']}")


def test_every_schema_type_has_vectors():
    covered = {json.loads(p.read_text())["type"] for p in VECTORS.glob("*.json")}
    schemas = {p.name.removesuffix(".schema.json") for p in VECTORS.parent.glob("*.schema.json")}
    assert schemas <= covered, f"no vectors for {sorted(schemas - covered)}"


@pytest.mark.parametrize("type_name,case", list(cases()))
def test_vector(type_name, case):
    cls = getattr(types, type_name)
    if case["valid"]:
        value = cls.from_dict(case["value"])
        again = cls.from_dict(json.loads(json.dumps(value.to_dict())))
        assert again == value, "a round trip changes the value"
    else:
        with pytest.raises(ProtocolValueError):
            cls.from_dict(case["value"])
