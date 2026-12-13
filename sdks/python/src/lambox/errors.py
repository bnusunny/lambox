"""The SDK's errors. Every error is an `LamboxError`; `retryable` says whether repeating the same
request unchanged may succeed."""

from __future__ import annotations

import json
from typing import Optional

from ._model import ProtocolValueError
from ._types import ApiError as ApiErrorBody
from ._types import ErrorCode


class LamboxError(Exception):
    retryable = False


class ApiError(LamboxError):
    """The daemon answered with its error body. Branch on `code`, never on the message."""

    def __init__(self, status: int, body: ApiErrorBody):
        super().__init__(f"{body.code.value} ({status}): {body.message}")
        self.status = status
        self.body = body
        self.code: ErrorCode = body.code
        self.retryable = body.retryable


class HttpError(LamboxError):
    """Any other non-success HTTP answer, for example from the platform's proxy."""

    def __init__(self, status: int, body: str):
        super().__init__(f"HTTP {status}: {body[:300]}")
        self.status = status
        self.body = body
        # The proxy answers 502 to 504 while a VM resumes, and 429 when the VM's endpoint is
        # over its request rate.
        self.retryable = status == 429 or 502 <= status <= 504


class TransportError(LamboxError):
    """The request did not complete: connection, TLS, timeout, or a dropped stream."""

    retryable = True


class AwsError(LamboxError):
    """The AWS control plane refused or failed. `code` is the service's error code."""

    def __init__(self, code: str, message: str):
        super().__init__(f"{code}: {message}")
        self.code = code


class ProtocolMismatch(LamboxError):
    """The daemon speaks a protocol version this SDK does not."""

    def __init__(self, daemon: int, supported: range):
        older = "the lambox-init image" if daemon < supported.start else "this SDK"
        super().__init__(
            f"the daemon speaks protocol {daemon}, and this SDK speaks {supported.start}-{supported.stop - 1}. Update {older}"
        )
        self.daemon = daemon
        self.older_side = older


class InvalidError(LamboxError):
    """A VM, an argument or a response was not what the SDK needs."""


def from_http(status: int, text: str) -> LamboxError:
    """The error for a non-success answer: the daemon's body when it is one, else HTTP."""
    try:
        return ApiError(status, ApiErrorBody.from_dict(json.loads(text)))
    except (ValueError, ProtocolValueError, TypeError):
        return HttpError(status, text)


def from_botocore(error: Exception) -> LamboxError:
    response = getattr(error, "response", None) or {}
    info: Optional[dict] = response.get("Error") if isinstance(response, dict) else None
    if info:
        return AwsError(str(info.get("Code", "error")), str(info.get("Message", "no message")))
    return AwsError(type(error).__name__, str(error))
