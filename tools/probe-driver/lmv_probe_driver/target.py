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

    # Ways of reaching the same probe with different credentials, for the exposure check (T23).
    def expected_exposure(self) -> Dict[str, bool]:
        """Variant name -> whether a request made that way should reach the probe. Empty when
        this target cannot vary its credentials."""
        return {}

    def variant(self, name: str) -> Optional["Target"]:
        return None


class FixedTarget(Target):
    """A base URL with exactly these headers, for one variant of a request."""

    def __init__(self, base_url: str, headers: Dict[str, str]):
        self.base_url = base_url
        self._headers = dict(headers)

    def headers(self) -> Dict[str, str]:
        return dict(self._headers)


class StaticTarget(Target):
    def __init__(self, base_url: str, extra_headers: Optional[Dict[str, str]] = None):
        self.base_url = base_url.rstrip("/")
        self._headers = dict(extra_headers or {})

    def headers(self) -> Dict[str, str]:
        return dict(self._headers)

    def expected_exposure(self) -> Dict[str, bool]:
        # Locally there is no authentication layer, so every way of asking reaches the probe.
        return {"hook": True, "all": True, "none": True}

    def variant(self, name: str) -> Optional[Target]:
        if name in ("hook", "all"):
            return self
        if name == "none":
            return FixedTarget(self.base_url, {})
        return None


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

    def _mint(self, allowed_ports: List[Dict]) -> str:
        response = self._client.create_microvm_auth_token(
            microvmIdentifier=self._microvm_id,
            expirationInMinutes=self._minutes,
            allowedPorts=allowed_ports,
        )
        return response["authToken"]["X-aws-proxy-auth"]

    # What the platform should do for each way of reaching the hook port. `hook` is the
    # legitimate path. The others are the question T23 asks.
    def expected_exposure(self) -> Dict[str, bool]:
        return {"hook": True, "all": True, "mismatch": False, "badtoken": False, "none": False}

    def variant(self, name: str) -> Optional[Target]:
        port = str(self._port)
        if name == "hook":
            return self
        if name == "all":
            return FixedTarget(self.base_url, {"X-aws-proxy-auth": self._mint([{"allPorts": {}}]), "X-aws-proxy-port": port})
        if name == "mismatch":
            # A token for another port, used to ask for this one.
            other = self._port + 1
            return FixedTarget(self.base_url, {"X-aws-proxy-auth": self._mint([{"port": other}]), "X-aws-proxy-port": port})
        if name == "badtoken":
            return FixedTarget(self.base_url, {"X-aws-proxy-auth": "not-a-valid-token", "X-aws-proxy-port": port})
        if name == "none":
            return FixedTarget(self.base_url, {"X-aws-proxy-port": port})
        return None

    def ws_subprotocols(self) -> List[str]:
        return [
            f"lambda-microvms.authentication.{self._fresh_token()}",
            "lambda-microvms",
            f"lambda-microvms.port.{self._port}",
        ]
