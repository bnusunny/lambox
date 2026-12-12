"""The MicroVM control plane, over boto3's `lambda-microvms` client."""

from __future__ import annotations

import time
from dataclasses import dataclass
from typing import List, Optional, Sequence

from .daemon import Daemon
from .errors import InvalidError, from_botocore

#: The platform limits `runHookPayload` to 4096 bytes (measured, PLATFORM-FINDINGS.md T2).
RUN_HOOK_PAYLOAD_MAX = 4096


@dataclass
class Info:
    microvm_id: str
    state: str
    image_arn: str
    image_version: str
    started_at: str
    endpoint: Optional[str] = None
    state_reason: Optional[str] = None


@dataclass
class Started:
    microvm_id: str
    endpoint: str
    image_arn: str


def _version_key(version: str) -> List[int]:
    """`10.0` sorts after `9.0`."""
    return [int(p) if p.isdigit() else 1 << 62 for p in version.split(".")]


def _info(item: dict) -> Info:
    return Info(
        microvm_id=item["microvmId"],
        state=str(item["state"]),
        image_arn=item.get("imageArn", ""),
        image_version=str(item.get("imageVersion", "")),
        started_at=str(item.get("startedAt", "")),
        endpoint=item.get("endpoint") or None,
        state_reason=item.get("stateReason"),
    )


class Microvms:
    """MicroVMs in one region. Pass a boto3 client, or a session, region and profile."""

    def __init__(self, client=None, *, session=None, region: Optional[str] = None, profile: Optional[str] = None):
        if client is None:
            import boto3

            session = session or boto3.Session(profile_name=profile, region_name=region)
            client = session.client("lambda-microvms")
        self.client = client
        self.region: str = client.meta.region_name

    def _call(self, operation: str, **kwargs) -> dict:
        try:
            return getattr(self.client, operation)(**kwargs)
        except Exception as e:  # botocore's ClientError, ParamValidationError, ...
            raise from_botocore(e) from e

    def image_arn(self, image: str) -> str:
        """The image's ARN: `RunMicrovm` takes the ARN, not the name (PLATFORM-FINDINGS.md)."""
        if image.startswith("arn:"):
            return image
        token = None
        while True:
            page = self._call("list_microvm_images", **({"nextToken": token} if token else {}))
            for item in page.get("items", []):
                # A deleted image stays listed for a while, and its name may already be reused.
                if item.get("name") == image and item.get("state") != "DELETED":
                    return item["imageArn"]
            token = page.get("nextToken")
            if not token:
                raise InvalidError(f"no MicroVM image named {image!r} in {self.region}")

    def image_versions(self, image: str) -> List[str]:
        """The image's version names, oldest first (`1.0`, `2.0`, ...)."""
        arn = self.image_arn(image)
        versions: List[str] = []
        token = None
        while True:
            page = self._call(
                "list_microvm_image_versions", imageIdentifier=arn, **({"nextToken": token} if token else {})
            )
            versions.extend(str(v["imageVersion"]) for v in page.get("items", []))
            token = page.get("nextToken")
            if not token:
                return sorted(versions, key=_version_key)

    def resolve_image_version(self, image: str, asked: str) -> str:
        """The image's version that `asked` names: itself, or `N` for `N.0`."""
        versions = self.image_versions(image)
        for name in (asked, f"{asked}.0"):
            if name in versions:
                return name
        raise InvalidError(f"{image} has no version {asked!r}; it has {', '.join(versions) or 'none'}")

    def run(
        self,
        image: str,
        *,
        app_payload: Optional[str] = None,
        max_idle_seconds: int = 900,
        suspended_seconds: int = 300,
        auto_resume: bool = True,
        max_duration_seconds: int = 3600,
        egress_connectors: Sequence[str] = (),
        execution_role: Optional[str] = None,
        image_version: Optional[str] = None,
        wait: bool = True,
        timeout: float = 300.0,
    ) -> Started:
        """Start a VM. `app_payload` is the run-hook payload, delivered to the app unchanged.
        `execution_role` is the ARN of the IAM role the VM runs as; its credentials reach the
        guest through the metadata service, and without one the VM has no AWS access and no
        runtime logs. The caller needs `iam:PassRole` on it. `image_version` picks a version
        (`2` means `2.0`); by default the platform starts the latest active one. With `wait`,
        return once the VM is running and its daemon is ready."""
        if app_payload is not None and len(app_payload.encode()) > RUN_HOOK_PAYLOAD_MAX:
            raise InvalidError(f"the run hook payload is {len(app_payload.encode())} bytes; the platform accepts {RUN_HOOK_PAYLOAD_MAX}")
        kwargs = {
            "imageIdentifier": self.image_arn(image),
            "ingressNetworkConnectors": [
                f"arn:aws:lambda:{self.region}:aws:network-connector:aws-network-connector:HTTP_INGRESS"
            ],
            "idlePolicy": {
                "maxIdleDurationSeconds": max_idle_seconds,
                "suspendedDurationSeconds": suspended_seconds,
                "autoResumeEnabled": auto_resume,
            },
            "maximumDurationInSeconds": max_duration_seconds,
        }
        if app_payload is not None:
            kwargs["runHookPayload"] = app_payload
        if egress_connectors:
            kwargs["egressNetworkConnectors"] = list(egress_connectors)
        if execution_role is not None:
            kwargs["executionRoleArn"] = execution_role
        if image_version is not None:
            kwargs["imageVersion"] = self.resolve_image_version(kwargs["imageIdentifier"], image_version)
        out = self._call("run_microvm", **kwargs)
        started = Started(out["microvmId"], out["endpoint"], kwargs["imageIdentifier"])
        if wait:
            self.wait(started.microvm_id, ["RUNNING"], timeout)
            Daemon.platform(self.client, started.microvm_id, started.endpoint).wait_ready(timeout)
        return started

    def get(self, microvm_id: str) -> Info:
        return _info(self._call("get_microvm", microvmIdentifier=microvm_id))

    def list(self) -> List[Info]:
        out: List[Info] = []
        token = None
        while True:
            page = self._call("list_microvms", **({"nextToken": token} if token else {}))
            out.extend(_info(item) for item in page.get("items", []))
            token = page.get("nextToken")
            if not token:
                return out

    def suspend(self, microvm_id: str) -> None:
        self._call("suspend_microvm", microvmIdentifier=microvm_id)

    def resume(self, microvm_id: str) -> None:
        self._call("resume_microvm", microvmIdentifier=microvm_id)

    def terminate(self, microvm_id: str) -> None:
        self._call("terminate_microvm", microvmIdentifier=microvm_id)

    def wait(self, microvm_id: str, states: Sequence[str], timeout: float = 300.0) -> Info:
        """Poll until the VM is in one of `states`, or fail when it terminates or time runs out."""
        deadline = time.monotonic() + timeout
        while True:
            info = self.get(microvm_id)
            if info.state in states:
                return info
            if info.state == "TERMINATED":
                raise InvalidError(f"{microvm_id} terminated: {info.state_reason or 'no reason given'}")
            if time.monotonic() >= deadline:
                raise InvalidError(f"{microvm_id} is still {info.state} after {timeout:.0f}s")
            time.sleep(1)

    def daemon(self, microvm_id: str) -> Daemon:
        """The daemon of VM `microvm_id`, through its platform endpoint."""
        info = self.get(microvm_id)
        if not info.endpoint:
            raise InvalidError(f"{microvm_id} has no endpoint (state {info.state})")
        return Daemon.platform(self.client, microvm_id, info.endpoint)
