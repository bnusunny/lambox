"""Decoding and encoding for the generated protocol types (`_types.py`).

Each generated class lists its fields in `_FIELDS` as (name, spec, required, omit_none). A
spec is a small tuple: `_STR`, `_BOOL`, ("int", minimum), ("named", "ClassName"), ("list",
spec), ("map", spec) or ("nullable", spec). Decoding is strict about types, because a value
of the wrong type is a protocol error, and ignores unknown fields, because the protocol only
adds optional fields within a major version.
"""

from __future__ import annotations

import enum
from typing import Any, ClassVar, Dict, Tuple

_STR = ("str",)
_BOOL = ("bool",)

_registry: Dict[str, Any] = {}


class ProtocolValueError(ValueError):
    """A value does not match its protocol type."""


def _fail(path: str, expected: str, value: Any) -> ProtocolValueError:
    return ProtocolValueError(f"{path}: expected {expected}, got {value!r}")


def _decode(spec: tuple, value: Any, path: str) -> Any:
    kind = spec[0]
    if kind == "str":
        if not isinstance(value, str):
            raise _fail(path, "a string", value)
        return value
    if kind == "bool":
        if not isinstance(value, bool):
            raise _fail(path, "true or false", value)
        return value
    if kind == "int":
        if isinstance(value, bool) or not isinstance(value, int):
            raise _fail(path, "an integer", value)
        if spec[1] is not None and value < spec[1]:
            raise _fail(path, f"an integer of at least {spec[1]}", value)
        return value
    if kind == "nullable":
        return None if value is None else _decode(spec[1], value, path)
    if kind == "list":
        if not isinstance(value, list):
            raise _fail(path, "a list", value)
        return [_decode(spec[1], v, f"{path}[{i}]") for i, v in enumerate(value)]
    if kind == "map":
        if not isinstance(value, dict):
            raise _fail(path, "an object", value)
        return {str(k): _decode(spec[1], v, f"{path}.{k}") for k, v in value.items()}
    if kind == "named":
        target = _registry[spec[1]]
        if isinstance(target, type) and issubclass(target, enum.Enum):
            if not isinstance(value, str):
                raise _fail(path, f"a {spec[1]}", value)
            try:
                return target(value)
            except ValueError:
                raise _fail(path, f"one of {[m.value for m in target]}", value) from None
        return target._decode(value, path)
    raise AssertionError(f"unknown spec {spec!r}")


def _encode(spec: tuple, value: Any) -> Any:
    kind = spec[0]
    if value is None:
        return None
    if kind == "nullable":
        return _encode(spec[1], value)
    if kind == "list":
        return [_encode(spec[1], v) for v in value]
    if kind == "map":
        return {k: _encode(spec[1], v) for k, v in value.items()}
    if kind == "named":
        return value.value if isinstance(value, enum.Enum) else value.to_dict()
    return value


class Model:
    """Base of the generated dataclasses."""

    _FIELDS: ClassVar[Tuple[tuple, ...]] = ()

    @staticmethod
    def _register(namespace: Dict[str, Any]) -> None:
        for name, value in namespace.items():
            if isinstance(value, type) and (issubclass(value, Model) or issubclass(value, enum.Enum)):
                _registry[name] = value

    @classmethod
    def _decode(cls, data: Any, path: str):
        if not isinstance(data, dict):
            raise _fail(path, f"a {cls.__name__} object", data)
        kwargs = {}
        for name, spec, required, _omit in cls._FIELDS:
            if name in data:
                kwargs[name] = _decode(spec, data[name], f"{path}.{name}")
            elif required:
                raise ProtocolValueError(f"{path}: missing {name}")
        return cls(**kwargs)

    @classmethod
    def from_dict(cls, data: Any):
        """Parse a decoded JSON value. Raises `ProtocolValueError` when it does not match."""
        return cls._decode(data, cls.__name__)

    def to_dict(self) -> Dict[str, Any]:
        """The JSON object for this value, leaving out optional fields that are null."""
        out: Dict[str, Any] = {}
        for name, spec, _required, omit_none in self._FIELDS:
            value = getattr(self, name)
            if value is None and omit_none:
                continue
            out[name] = _encode(spec, value)
        return out
