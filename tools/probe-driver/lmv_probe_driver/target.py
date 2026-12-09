"""Where the probe is, and how to authenticate to it.

A target is a base URL plus whatever headers every request needs. `StaticTarget` is a plain
URL (the probe running locally, or behind any proxy you set up yourself). `AwsTarget` reaches
a probe inside a Lambda MicroVM through the platform endpoint, minting and refreshing the
port-scoped token. `AwsTarget` has not been run against the live service: the response
shapes it relies on come from third-party notes and the CLI help (see TEST-PLAN.md).
"""

from __future__ import annotations

import time
from typing import Callable, Dict, List, Optional


class Target:
    """Base URL, per-request headers and the WebSocket subprotocols to offer."""

    base_url: str

    def headers(self) -> Dict[str, str]:
        return {}

    def ws_subprotocols(self) -> List[str]:
        return []

    def ws_url(self, path: str) -> str:
        scheme = "wss" if self.base_url.startswith("https://") else "ws"
        return f"{scheme}://{self.base_url.split('://', 1)[1].rstrip('/')}{path}"


class StaticTarget(Target):
    def __init__(self, base_url: str, extra_headers: Optional[Dict[str, str]] = None):
        self.base_url = base_url.rstrip("/")
        self._headers = dict(extra_headers or {})

    def headers(self) -> Dict[str, str]:
        return dict(self._headers)


class AwsTarget(Target):
    """A probe inside a MicroVM, reached through the platform endpoint.

    `client` is a boto3 `lambda-microvms` client (or a stand-in with the same two methods).
    `now` is injectable so token refresh can be tested without waiting.
    """

    REFRESH_MARGIN_SECONDS = 300

    def __init__(
        self,
        client,
        microvm_id: str,
        port: int,
        token_minutes: int = 30,
        now: Callable[[], float] = time.time,
    ):
        self._client = client
        self._microvm_id = microvm_id
        self._port = port
        self._minutes = token_minutes
        self._now = now
        self._token: Optional[str] = None
        self._expires_at = 0.0
        endpoint = client.get_microvm(microvmIdentifier=microvm_id)["endpoint"]
        self.base_url = f"https://{endpoint}"

    def _fresh_token(self) -> str:
        if self._token is None or self._now() >= self._expires_at - self.REFRESH_MARGIN_SECONDS:
            response = self._client.create_microvm_auth_token(
                microvmIdentifier=self._microvm_id,
                expirationInMinutes=self._minutes,
                allowedPorts=[{"port": self._port}],
            )
            self._token = response["authToken"]["X-aws-proxy-auth"]
            self._expires_at = self._now() + self._minutes * 60
        return self._token

    def headers(self) -> Dict[str, str]:
        return {"X-aws-proxy-auth": self._fresh_token(), "X-aws-proxy-port": str(self._port)}

    def ws_subprotocols(self) -> List[str]:
        return [
            f"lambda-microvms.authentication.{self._fresh_token()}",
            "lambda-microvms",
            f"lambda-microvms.port.{self._port}",
        ]
